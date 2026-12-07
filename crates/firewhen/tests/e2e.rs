//! End-to-end (SPEC.md §16): the real service on a temp data dir and an ephemeral port, driven
//! over HTTP. Each test starts its own service and stops it; the temp dir goes with the test.

use firewhen::{Client, ServeOptions, Service};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

/// How long a condition may take to become true.
const PATIENCE: Duration = Duration::from_secs(8);

/// How long a stopped service's data folder may still look locked. Between its fork and its
/// exec, a command another test is starting holds a copy of every file this process has open,
/// the lock included: std forks, rather than `posix_spawn`s, a command that sets `PATH` and names
/// a bare program, as exec steps do. Only tests run several services in one process.
const LOCK_GRACE: Duration = Duration::from_secs(2);

struct Fw {
    svc: Option<Service>,
    dir: TempDir,
    port: u16,
    http: reqwest::Client,
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// A service over a new temp dir whose `config/` holds `files`.
async fn start(files: &[(&str, &str)]) -> Fw {
    let dir = tempfile::tempdir().unwrap();
    write_files(&dir.path().join("config"), files);
    start_in(dir, None).await
}

async fn start_in(dir: TempDir, token: Option<&str>) -> Fw {
    let mut opts = ServeOptions::new(dir.path());
    opts.listen = Some("127.0.0.1:0".into());
    opts.token = token.map(String::from);
    let svc = unless_locked(|| Service::start(opts.clone())).await.unwrap();
    let port = svc.local_addr().port();
    fw_actions::install_crypto_provider();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    Fw { svc: Some(svc), dir, port, http }
}

/// Runs `f` again while it fails on a data folder's lock, for up to `LOCK_GRACE`: starting a
/// service, or vacuuming, on a data folder whose service just stopped.
async fn unless_locked<T, F: Future<Output = anyhow::Result<T>>>(
    mut f: impl FnMut() -> F,
) -> anyhow::Result<T> {
    let deadline = Instant::now() + LOCK_GRACE;
    loop {
        let res = f().await;
        let locked = matches!(&res, Err(e) if format!("{e:#}").contains("stop it first"));
        if !locked || Instant::now() >= deadline {
            return res;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Fw {
    /// Shut down and hand back the data dir (for restarts).
    async fn stop(mut self) -> TempDir {
        self.svc.take().unwrap().shutdown().await.unwrap();
        self.dir
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn json_of(r: reqwest::Response) -> (u16, Value) {
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        Self::json_of(self.http.get(self.url(path)).send().await.unwrap()).await
    }

    async fn get_ok(&self, path: &str) -> Value {
        let (status, v) = self.get(path).await;
        assert_eq!(status, 200, "GET {path}: {v}");
        v
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.http.post(self.url(path)).json(&body).send().await.unwrap();
        Self::json_of(r).await
    }

    async fn patch_settings(&self, body: Value) -> (u16, Value) {
        let r = self.http.patch(self.url("/api/settings")).json(&body).send().await.unwrap();
        Self::json_of(r).await
    }

    async fn emit(&self, trigger: &str, payload: Value) -> Value {
        let (status, v) = self.post(&format!("/api/events/{trigger}"), payload).await;
        assert_eq!(status, 200, "emit {trigger}: {v}");
        v
    }

    /// PUT YAML; returns (status, body, ETag).
    async fn put(
        &self,
        path: &str,
        yaml: &str,
        if_match: Option<&str>,
    ) -> (u16, Value, Option<String>) {
        let mut req = self.http.put(self.url(path)).body(yaml.to_string());
        if let Some(m) = if_match {
            req = req.header("if-match", m);
        }
        let r = req.send().await.unwrap();
        let etag = r.headers().get("etag").map(|v| v.to_str().unwrap().to_string());
        let (status, v) = Self::json_of(r).await;
        (status, v, etag)
    }

    /// Poll `GET path` until `ok` holds.
    async fn wait_for(&self, path: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let (status, v) = self.get(path).await;
            if status == 200 && ok(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}; GET {path}: {v}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The first `ok` run of `rule`, in full.
    async fn first_ok_run(&self, rule: &str) -> Value {
        let runs = self
            .wait_for(
                &format!("/api/runs?rule={rule}&status=ok"),
                &format!("a run of {rule}"),
                |v| v.as_array().is_some_and(|a| !a.is_empty()),
            )
            .await;
        let id = runs.as_array().unwrap().last().unwrap()["id"].as_i64().unwrap();
        self.wait_for(&format!("/api/runs/{id}"), "the run's steps", |v| {
            v["steps"].as_array().is_some_and(|s| !s.is_empty())
        })
        .await
    }
}

fn len(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

fn step<'a>(detail: &'a Value, id: &str) -> &'a Value {
    detail["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == id)
        .unwrap_or_else(|| panic!("no step {id} in {detail}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_trigger_fires_a_rule() {
    let fw = start(&[
        ("triggers/tick.yaml", "every: 1s\n"),
        (
            "rules/on-tick.yaml",
            "on: tick\ndo:\n  - id: hello\n    exec: [sh, -c, \"echo tick {{ event.data.scheduled_ms }}\"]\n    stdin: \"\"\n",
        ),
    ])
    .await;
    let detail = fw.first_ok_run("on-tick").await;
    assert_eq!(detail["run"]["trigger"], "tick");
    assert_eq!(detail["event"]["kind"], "time");
    let hello = step(&detail, "hello");
    assert_eq!(hello["exit"], 0);
    assert!(hello["out"].as_str().unwrap().starts_with("tick 1"), "{hello}");
    let list = fw.get_ok("/api/list").await;
    let tick = &list["trigger_status"][0];
    assert_eq!((tick["name"].as_str(), tick["wake"].as_str()), (Some("tick"), Some("every 1s")));
    assert_eq!(tick["running"], true);
    assert_eq!(tick["source"], "every");
    assert_eq!(tick["data_used"], json!({"scheduled_ms": true}));
    assert_eq!(list["rule_status"][0]["on"], json!(["tick"]));
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_fires_only_on_change() {
    let values = tempfile::tempdir().unwrap();
    let file = values.path().join("value");
    std::fs::write(&file, "1\n").unwrap();
    let trigger = format!("every: 300ms\nprobe:\n  exec: [cat, \"{}\"]\n", file.display());
    let fw = start(&[
        ("triggers/val.yaml", &trigger),
        ("rules/on-val.yaml", "on: val\ndo:\n  - exec: [\"true\"]\n    stdin: \"\"\n"),
    ])
    .await;
    // A baseline and two unchanged values: no event.
    fw.wait_for("/api/probes?trigger=val", "three probes", |v| len(v) >= 3).await;
    assert_eq!(len(&fw.get_ok("/api/events?trigger=val").await), 0, "no event before a change");
    std::fs::write(&file, "2\n").unwrap();
    let events = fw.wait_for("/api/events?trigger=val", "an event", |v| len(v) >= 1).await;
    assert_eq!((&events[0]["value"], &events[0]["prev"]), (&json!(2), &json!(1)));
    let detail = fw.first_ok_run("on-val").await;
    assert_eq!(detail["event"]["value"], 2);
    // More unchanged probes still fire nothing.
    let probes = len(&fw.get_ok("/api/probes?trigger=val&limit=100").await);
    fw.wait_for("/api/probes?trigger=val&limit=100", "two more probes", |v| len(v) >= probes + 2)
        .await;
    assert_eq!(len(&fw.get_ok("/api/events?trigger=val").await), 1);
    assert_eq!(len(&fw.get_ok("/api/runs?rule=on-val").await), 1);
    let list = fw.get_ok("/api/list").await;
    assert_eq!(list["trigger_status"][0]["value"], 2);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settle_merges_a_burst_into_one_event() {
    let fw = start(&[
        ("triggers/burst.yaml", "settle: 500ms\n"),
        ("rules/on-burst.yaml", "on: burst\ndo:\n  - exec: [\"true\"]\n    stdin: \"\"\n"),
    ])
    .await;
    for n in 1..=3 {
        let r = fw.emit("burst", json!({"n": n})).await;
        assert_eq!(r["fired"], false, "{r}");
        assert!(r["note"].as_str().unwrap().contains("settl"), "{r}");
    }
    let events =
        fw.wait_for("/api/events?trigger=burst", "the settled event", |v| len(v) >= 1).await;
    assert_eq!(events[0]["data"], json!({"n": 3, "count": 3}));
    fw.first_ok_run("on-burst").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(len(&fw.get_ok("/api/events?trigger=burst").await), 1);
    assert_eq!(len(&fw.get_ok("/api/runs?rule=on-burst").await), 1);
    fw.stop().await;
}

/// Read SSE text from `/api/stream` until every `names` event was seen.
async fn read_sse_until(r: &mut reqwest::Response, names: &[&str]) {
    let deadline = Instant::now() + PATIENCE;
    let mut text = String::new();
    while !names.iter().all(|n| text.contains(&format!("event: {n}\n"))) {
        let chunk = tokio::time::timeout_at(deadline, r.chunk())
            .await
            .unwrap_or_else(|_| panic!("SSE: timed out waiting for {names:?}; got {text}"))
            .unwrap()
            .expect("SSE stream ended");
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_runs_a_rule_and_records_history() {
    let rule = "on: deploy\nif: has(event.data.service)\ndo:\n  - id: show\n    exec: [cat]\n";
    let fw = start(&[
        ("triggers/deploy.yaml", "description: event only\n"),
        ("rules/announce.yaml", rule),
    ])
    .await;
    // The listing tells the web page which data fields the rules read (`exec: [cat]` gets the
    // event on stdin, which is not an expression and not counted).
    let list = fw.get_ok("/api/list").await;
    assert_eq!(list["trigger_status"][0]["data_used"], json!({"service": true}), "{list}");
    assert_eq!(list["trigger_status"][0]["source"], "event");

    let mut sse = fw.http.get(fw.url("/api/stream")).send().await.unwrap();
    assert_eq!(sse.status(), 200);

    let r = fw.emit("deploy", json!({"service": "api"})).await;
    assert_eq!(r["fired"], true, "{r}");
    let event_id = r["event_id"].as_i64().unwrap();
    read_sse_until(&mut sse, &["fired", "run_started", "step", "run_finished"]).await;
    drop(sse);

    let detail = fw.first_ok_run("announce").await;
    assert_eq!(detail["run"]["event_id"], event_id);
    assert_eq!(detail["event"]["data"], json!({"service": "api"}));
    assert_eq!(detail["rule_text"], rule);
    let out = step(&detail, "show")["out"].as_str().unwrap();
    let stdin: Value = serde_json::from_str(out).unwrap();
    assert_eq!(
        (stdin["id"].as_i64(), &stdin["data"]),
        (Some(event_id), &json!({"service": "api"}))
    );

    // The rule's `if` is false: an event, no run.
    assert_eq!(fw.emit("deploy", json!({"other": 1})).await["fired"], true);
    fw.wait_for("/api/events?trigger=deploy", "the second event", |v| len(v) == 2).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(len(&fw.get_ok("/api/runs?rule=announce").await), 1);

    let (status, err) = fw.post("/api/events/nope", json!({})).await;
    assert_eq!(status, 404, "{err}");

    let st = fw.get_ok("/api/status").await;
    assert_eq!(st["version"], fw_core::VERSION);
    assert_eq!(st["listen"], format!("127.0.0.1:{}", fw.port));
    assert_eq!(st["config_errors"], 0);
    assert!(st["rss_bytes"].as_u64().unwrap() > 1 << 20);
    assert!(st["store"]["events"].as_u64().unwrap() >= 2, "{st}");
    let samples = fw.wait_for("/api/samples", "the start-up sample", |v| len(v) >= 1).await;
    assert!(samples[0]["rss_bytes"].as_u64().unwrap() > 0, "{samples}");
    assert!(samples[0]["open_fds"].as_u64().unwrap() > 0, "{samples}");

    // The CLI's client against the same service.
    let client = Client::new(&fw.url(""), None).unwrap();
    assert_eq!(client.get(&["api", "status"]).await.unwrap()["version"], fw_core::VERSION);
    let err = client.post(&["api", "events", "nope"], Some(&json!({}))).await.unwrap_err();
    assert!(err.to_string().contains("404"), "{err}");
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_and_conditional_steps() {
    let rule = r#"on: go
do:
  - parallel:
      - id: a
        exec: [sh, -c, "echo A"]
      - id: b
        exec: [sh, -c, "exit 3"]
        on_error: continue
  - id: when-ok
    if: steps.b.ok
    exec: [sh, -c, "echo never"]
  - id: when-failed
    if: '!steps.b.ok && trim(steps.a.out) == "A"'
    exec: [sh, -c, "echo handled {{ steps.b.exit }}"]
    stdin: ""
"#;
    let fw =
        start(&[("triggers/go.yaml", "description: event only\n"), ("rules/steps.yaml", rule)])
            .await;

    // Dry run: nothing runs; the event is built for the rule's first trigger.
    let (status, report) = fw.post("/api/rules/steps/test", json!({})).await;
    assert_eq!(status, 200, "{report}");
    assert_eq!(
        (report["executed"].as_bool(), &report["event"]["trigger"]),
        (Some(false), &json!("go"))
    );
    assert_eq!(report["event"]["kind"], "test");
    let (_, report) = fw.post("/api/rules/steps/test", json!({"event": {"service": "x"}})).await;
    assert_eq!(report["event"]["data"], json!({"service": "x"}));

    fw.emit("go", json!({})).await;
    let detail = fw.first_ok_run("steps").await;
    assert_eq!(detail["run"]["status"], "ok");
    assert_eq!(
        (step(&detail, "a")["ok"].as_bool(), step(&detail, "a")["out"].as_str()),
        (Some(true), Some("A\n"))
    );
    assert_eq!(
        (step(&detail, "b")["ok"].as_bool(), step(&detail, "b")["exit"].as_i64()),
        (Some(false), Some(3))
    );
    assert_eq!(step(&detail, "when-ok")["skipped"], true);
    assert_eq!(step(&detail, "when-failed")["out"], "handled 3\n");

    // A real test run is recorded too.
    let (_, report) = fw.post("/api/rules/steps/test", json!({"execute": true})).await;
    assert_eq!(report["executed"], true, "{report}");
    let run_id = report["run_id"].as_i64().unwrap();
    fw.wait_for(&format!("/api/runs/{run_id}"), "the test run", |v| v["run"]["status"] == "ok")
        .await;
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn script_steps_run_through_their_shebang() {
    // Event data reaches the script through env, so `$(…)` in it stays text; the script's own
    // `{{ … }}` is not a template.
    let rule = r#"on: go
do:
  - id: env
    script: |
      #!/bin/sh
      printf '%s\n' "$WHO" | tr a-z A-Z
      echo '{{ x }}'
    env: {WHO: "{{ event.data.who }}"}
  - id: event
    script: |
      #!/bin/sh
      grep -o '"who":"[^"]*"'
  - id: literal
    script: |
      #!/bin/cat
      {{ x }}
  - id: fails
    script: |
      #!/bin/sh
      exit 4
    on_error: continue
"#;
    let fw =
        start(&[("triggers/go.yaml", "description: event only\n"), ("rules/script.yaml", rule)])
            .await;
    fw.emit("go", json!({"who": "bob $(echo pwned)"})).await;
    let detail = fw.first_ok_run("script").await;
    assert_eq!(step(&detail, "env")["out"], "BOB $(ECHO PWNED)\n{{ x }}\n");
    assert_eq!(step(&detail, "event")["out"], "\"who\":\"bob $(echo pwned)\"\n");
    assert_eq!(step(&detail, "literal")["out"], "#!/bin/cat\n{{ x }}\n");
    assert_eq!(
        (step(&detail, "fails")["ok"].as_bool(), step(&detail, "fails")["exit"].as_i64()),
        (Some(false), Some(4))
    );
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_stats_and_cap_trimming() {
    const RUNS: u64 = 60;
    let fw = start(&[
        ("firewhen.yaml", "history_max_bytes: 1MB\n"),
        ("triggers/burst.yaml", "description: event only\n"),
        (
            "rules/big.yaml",
            "on: burst\ndo:\n  - exec: [sh, -c, \"yes 0123456789abcdef | head -c 20000\"]\n    stdin: \"\"\n",
        ),
    ])
    .await;
    for i in 0..RUNS {
        assert_eq!(fw.emit("burst", json!({"i": i})).await["fired"], true);
    }
    // Rollups keep every run, whatever trimming removed.
    let stats =
        fw.wait_for("/api/stats?rule=big", "stats for every run", |v| v[0]["count"] == RUNS).await;
    assert_eq!((&stats[0]["kind"], &stats[0]["failures"]), (&json!("rule"), &json!(0)));
    assert!(stats[0]["p95_ms"].as_u64().unwrap() >= stats[0]["p50_ms"].as_u64().unwrap());
    let st = fw.wait_for("/api/status", "a trim", |v| !v["store"]["last_trim_ms"].is_null()).await;
    let store = &st["store"];
    assert_eq!(store["max_bytes"], 1 << 20);
    assert!(store["db_bytes"].as_u64() <= store["max_bytes"].as_u64(), "{store}");
    assert!(store["used_bytes"].as_u64() <= store["max_bytes"].as_u64(), "{store}");
    assert_eq!(store["dropped_records"], 0, "{store}");
    // The newest event of the trigger survives trimming.
    let events = fw.get_ok("/api/events?trigger=burst&limit=1").await;
    assert_eq!(events[0]["data"]["i"], RUNS - 1);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_with_if_match() {
    let fw = start(&[
        ("triggers/t.yaml", "description: event only\n"),
        ("rules/r.yaml", "on: t\ndo:\n  - exec: [\"true\"]\n"),
    ])
    .await;
    let (status, file) = fw.get("/api/rules/r").await;
    assert_eq!(status, 200);
    let hash = file["info"]["hash"].as_str().unwrap().to_string();
    let r = fw.http.get(fw.url("/api/rules/r")).send().await.unwrap();
    assert_eq!(r.headers()["etag"], format!("\"{hash}\"").as_str());

    let v2 = "on: t\ndo:\n  - exec: [sh, -c, \"echo v2\"]\n    stdin: \"\"\n";
    let (status, err, _) = fw.put("/api/rules/r", v2, Some("\"0000\"")).await;
    assert_eq!(status, 409, "{err}");
    assert_eq!(err["current_hash"], hash);
    let (status, out, etag) = fw.put("/api/rules/r", v2, Some(&format!("\"{hash}\""))).await;
    assert_eq!((status, out["created"].as_bool()), (200, Some(false)), "{out}");
    let new_hash = out["info"]["hash"].as_str().unwrap().to_string();
    assert_eq!(etag.as_deref(), Some(format!("\"{new_hash}\"").as_str()));
    // The old hash is now stale.
    let (status, _, _) = fw.put("/api/rules/r", v2, Some(&format!("\"{hash}\""))).await;
    assert_eq!(status, 409);
    // The new version is in effect: it runs.
    fw.emit("t", json!({})).await;
    let detail = fw.first_ok_run("r").await;
    assert_eq!(detail["steps"][0]["out"], "v2\n");
    assert_eq!(detail["run"]["rule_hash"], new_hash);
    assert_eq!(detail["rule_text"], v2);

    let (status, out, _) = fw.put("/api/triggers/t2", "every: 1h\n", None).await;
    assert_eq!((status, out["created"].as_bool()), (201, Some(true)), "{out}");
    let (status, err, _) = fw.put("/api/triggers/t3", "every: 1h\nbogus: 1\n", None).await;
    assert_eq!(status, 422, "{err}");
    let list = fw.get_ok("/api/list").await;
    let names: Vec<&str> = list["trigger_status"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["t", "t2"]);

    let r = fw
        .http
        .delete(fw.url("/api/triggers/t2"))
        .header("if-match", "\"0000\"")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    let r = fw.http.delete(fw.url("/api/triggers/t2")).send().await.unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(len(&fw.get_ok("/api/list").await["triggers"]), 1);
    fw.stop().await;
}

/// One raw HTTP/1.1 exchange (lets the test set any `Host`).
async fn raw(port: u16, request: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await.unwrap().unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_and_origin_checks() {
    let fw = start(&[("triggers/ping.yaml", "description: event only\n")]).await;
    let p = fw.port;
    let get = |host: String| {
        format!("GET /api/status HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
    };
    assert!(raw(p, &get(format!("evil.example:{p}"))).await.starts_with("HTTP/1.1 403"));
    assert!(
        raw(p, &get(format!("127.0.0.1:{}", p.wrapping_add(1)))).await.starts_with("HTTP/1.1 403")
    );
    assert!(raw(p, &get(format!("localhost:{p}"))).await.starts_with("HTTP/1.1 200"));
    let post = |origin: String| {
        format!(
            "POST /api/events/ping HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nOrigin: {origin}\r\n\
             Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )
    };
    assert!(raw(p, &post("http://evil.example".into())).await.starts_with("HTTP/1.1 403"));
    assert!(raw(p, &post(format!("http://localhost:{p}"))).await.starts_with("HTTP/1.1 200"));
    let events = fw.wait_for("/api/events?trigger=ping", "the allowed emit", |v| len(v) >= 1).await;
    assert_eq!(len(&events), 1, "the cross-site post fired nothing");
    // The web page.
    let page =
        raw(p, &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nConnection: close\r\n\r\n"))
            .await;
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.to_ascii_lowercase().contains("<html"), "{page}");
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_is_required_when_set() {
    let dir = tempfile::tempdir().unwrap();
    let fw = start_in(dir, Some("s3cret")).await;
    assert_eq!(fw.get("/healthz").await.0, 200);
    assert_eq!(fw.get("/api/status").await.0, 401);
    let r = fw.http.get(fw.url("/api/status")).bearer_auth("s3cret").send().await.unwrap();
    assert_eq!(r.status(), 200);
    let client = Client::new(&fw.url(""), Some("s3cret".into())).unwrap();
    client.get(&["api", "status"]).await.unwrap();
    fw.stop().await;
}

/// A minimal MCP client over the streamable HTTP endpoint (raw JSON-RPC).
struct Mcp<'a> {
    fw: &'a Fw,
    session: Option<String>,
    version: String,
    next_id: i64,
}

impl<'a> Mcp<'a> {
    async fn connect(fw: &'a Fw) -> Mcp<'a> {
        let mut c = Mcp { fw, session: None, version: "2025-06-18".into(), next_id: 1 };
        let params = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}});
        let init = c.request("initialize", params).await;
        assert_eq!(init["result"]["serverInfo"]["name"], "firewhen", "{init}");
        c.version = init["result"]["protocolVersion"].as_str().unwrap().to_string();
        assert!(c.session.is_some(), "stateful session");
        let r = c.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
        assert_eq!(r.status(), 202);
        c
    }

    async fn post(&self, msg: &Value) -> reqwest::Response {
        let mut b = self
            .fw
            .http
            .post(self.fw.url("/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(s) = &self.session {
            b = b.header("mcp-session-id", s).header("mcp-protocol-version", &self.version);
        }
        b.body(msg.to_string()).send().await.unwrap()
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut r = self
            .post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        assert_eq!(r.status(), 200, "{method}");
        if self.session.is_none()
            && let Some(s) = r.headers().get("mcp-session-id")
        {
            self.session = Some(s.to_str().unwrap().to_string());
        }
        let ctype = r.headers()["content-type"].to_str().unwrap().to_string();
        if ctype.starts_with("application/json") {
            return r.json().await.unwrap();
        }
        assert!(ctype.starts_with("text/event-stream"), "{ctype}");
        let deadline = Instant::now() + PATIENCE;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
                let event = String::from_utf8_lossy(&buf[..end]).replace('\r', "");
                buf.drain(..end + 2);
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if let Ok(v) = serde_json::from_str::<Value>(&data.join("\n"))
                    && v["id"] == id
                {
                    return v;
                }
            }
            let chunk = tokio::time::timeout_at(deadline, r.chunk())
                .await
                .unwrap_or_else(|_| panic!("MCP {method}: no response"))
                .unwrap()
                .unwrap_or_else(|| panic!("MCP {method}: the stream ended before the response"));
            buf.extend_from_slice(&chunk);
        }
    }

    /// Call a tool; its JSON result (structured content, else the text block).
    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let v = self.request("tools/call", json!({"name": tool, "arguments": args})).await;
        let result = &v["result"];
        assert_eq!(result["isError"], false, "{tool}: {v}");
        if !result["structuredContent"].is_null() {
            return result["structuredContent"].clone();
        }
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_list_put_emit() {
    let fw = start(&[("triggers/ping.yaml", "description: event only\n")]).await;
    let mut mcp = Mcp::connect(&fw).await;
    let listing = mcp.call("list", json!({})).await;
    assert_eq!(listing["triggers"][0]["name"], "ping");
    assert_eq!(len(&listing["rules"]), 0);

    let yaml =
        "on: ping\ndo:\n  - exec: [sh, -c, \"echo via {{ event.data.via }}\"]\n    stdin: \"\"\n";
    let put = mcp.call("put", json!({"kind": "rule", "name": "from-mcp", "yaml": yaml})).await;
    assert_eq!(put["created"], true, "{put}");
    let emitted = mcp.call("emit", json!({"trigger": "ping", "payload": {"via": "mcp"}})).await;
    assert_eq!(emitted["fired"], true, "{emitted}");
    let detail = fw.first_ok_run("from-mcp").await;
    assert_eq!(detail["steps"][0]["out"], "via mcp\n");
    let listing = mcp.call("list", json!({})).await;
    assert_eq!(listing["rules"][0]["name"], "from-mcp");
    assert_eq!(listing["rule_status"][0]["last_status"], "ok");
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_keeps_trigger_state_and_vacuum_waits_for_stop() {
    let fw = start(&[
        ("triggers/level.yaml", "value: wake.data.n\n"),
        (
            "rules/on-level.yaml",
            "on: level\ncooldown: 1h\ndo:\n  - exec: [\"true\"]\n    stdin: \"\"\n",
        ),
    ])
    .await;
    assert_eq!(fw.emit("level", json!({"n": 1})).await["fired"], false, "baseline");
    assert_eq!(fw.emit("level", json!({"n": 2})).await["fired"], true);
    fw.first_ok_run("on-level").await;

    // While it runs: no vacuum, no second service on the same data.
    let data = fw.dir.path().to_path_buf();
    let err = firewhen::vacuum(&data).unwrap_err();
    assert!(err.to_string().contains("running"), "{err}");
    let mut again = ServeOptions::new(&data);
    again.listen = Some("127.0.0.1:0".into());
    let err = Service::start(again).await.err().expect("a second service is refused");
    assert!(err.to_string().contains("already using"), "{err}");

    let dir = fw.stop().await;
    let v = unless_locked(|| async { firewhen::vacuum(dir.path()) }).await.unwrap();
    assert!(v.after_bytes > 0 && v.after_bytes <= v.before_bytes, "{v:?}");

    let fw = start_in(dir, None).await;
    let same = fw.emit("level", json!({"n": 2})).await;
    assert_eq!(same["fired"], false, "the value survived the restart: {same}");
    let changed = fw.emit("level", json!({"n": 3})).await;
    assert_eq!(changed["fired"], true, "{changed}");
    let events = fw.wait_for("/api/events?trigger=level", "the new event", |v| len(v) >= 2).await;
    assert_eq!((&events[0]["value"], &events[0]["prev"]), (&json!(3), &json!(2)));
    // The cooldown survived too: the second event is a skipped run.
    let runs = fw.wait_for("/api/runs?rule=on-level", "the skipped run", |v| len(v) >= 2).await;
    assert_eq!((&runs[0]["status"], &runs[0]["reason"]), (&json!("skipped"), &json!("cooldown")));
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_stops_everything_until_resumed_and_survives_a_restart() {
    let fw = start(&[
        ("triggers/tick.yaml", "every: 1s\n"),
        ("triggers/go.yaml", "description: event only\n"),
        (
            "rules/slow.yaml",
            "on: go\ndo:\n  - exec: [sleep, \"30\"]\n    stdin: \"\"\n  - exec: [\"true\"]\n",
        ),
    ])
    .await;
    assert_eq!(fw.emit("go", json!({})).await["fired"], true);
    fw.wait_for("/api/runs?rule=slow&status=running", "the run to start", |v| len(v) == 1).await;
    assert!(fw.get_ok("/api/status").await["fired"].as_u64().unwrap() >= 1);

    let t = Instant::now();
    let (code, st) = fw.patch_settings(json!({"paused": true})).await;
    assert_eq!((code, &st["paused"]), (200, &json!(true)), "{st}");
    let runs = fw
        .wait_for("/api/runs?rule=slow", "the run to stop", |v| v[0]["status"] != "running")
        .await;
    assert_eq!((&runs[0]["status"], &runs[0]["reason"]), (&json!("cancelled"), &json!("paused")));
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "sleep stops on the terminate signal: {:?}",
        t.elapsed()
    );
    let list = fw.get_ok("/api/list").await;
    assert!(
        list["trigger_status"].as_array().unwrap().iter().all(|s| s["running"] == false),
        "{list}"
    );
    let r = fw.emit("go", json!({})).await;
    assert_eq!((&r["fired"], &r["note"]), (&json!(false), &json!("not fired: firewhen is paused")));
    let (code, _) = fw.post("/api/rules/slow/test", json!({"execute": true})).await;
    assert_eq!(code, 400);
    let settings = std::fs::read_to_string(fw.dir.path().join("config/firewhen.yaml")).unwrap();
    assert!(settings.contains("paused: true"), "{settings}");

    // Still paused after a restart.
    let fw = start_in(fw.stop().await, None).await;
    assert_eq!(fw.get_ok("/api/status").await["paused"], true);
    assert_eq!(fw.emit("go", json!({})).await["fired"], false);

    let (code, st) = fw.patch_settings(json!({"paused": false})).await;
    assert_eq!((code, &st["paused"]), (200, &json!(false)));
    fw.wait_for("/api/list", "the triggers to start", |v| {
        v["trigger_status"].as_array().is_some_and(|a| a.iter().all(|s| s["running"] == true))
    })
    .await;
    assert_eq!(fw.emit("go", json!({})).await["fired"], true);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabled_lines_and_the_history_cap_are_set_through_the_api() {
    let rule = "# my rule\non: tick   # every second\ndo:\n  - exec: [\"true\"]\n    stdin: \"\"\n";
    let fw = start(&[("triggers/tick.yaml", "every: 1s\n"), ("rules/r.yaml", rule)]).await;
    let (code, out) = fw.post("/api/rules/r/enabled", json!({"enabled": false})).await;
    assert_eq!((code, &out["info"]["enabled"]), (200, &json!(false)), "{out}");
    let text = std::fs::read_to_string(fw.dir.path().join("config/rules/r.yaml")).unwrap();
    assert_eq!(text, rule.replacen("on: tick", "enabled: false\non: tick", 1));
    let list = fw.get_ok("/api/list").await;
    assert_eq!(list["rules"][0]["enabled"], false);
    let (code, out) = fw.post("/api/triggers/tick/enabled", json!({"enabled": false})).await;
    assert_eq!((code, &out["info"]["enabled"]), (200, &json!(false)), "{out}");
    fw.wait_for("/api/list", "the trigger to stop", |v| v["trigger_status"][0]["running"] == false)
        .await;
    assert_eq!(fw.post("/api/rules/r/enabled", json!({"enabled": true})).await.0, 200);
    assert_eq!(fw.post("/api/rules/missing/enabled", json!({"enabled": true})).await.0, 404);

    let (code, st) = fw.patch_settings(json!({"history_max_bytes": "2MB"})).await;
    assert_eq!((code, &st["store"]["max_bytes"]), (200, &json!(2 << 20)), "{st}");
    let (code, err) = fw.patch_settings(json!({"history_max_bytes": "10KB"})).await;
    assert_eq!(code, 422, "{err}");
    assert_eq!(fw.get_ok("/api/status").await["store"]["max_bytes"], 2 << 20);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn once_triggers_turn_themselves_off_and_steps_turn_them_back_on() {
    let fw = start(&[
        ("triggers/first.yaml", "# fires once\nonce: true\n"),
        ("triggers/lonely.yaml", "once: true\n"),
        ("triggers/rearm.yaml", "description: event only\n"),
        (
            "rules/on-first.yaml",
            "on: first\ndo:\n  - exec: [sh, -c, \"echo first {{ event.data.n }}\"]\n    stdin: \"\"\n",
        ),
        (
            "rules/rearm.yaml",
            "on: rearm\ndo:\n  - id: on\n    enable: [first, lonely]\n  - id: off\n    disable: rearm\n  - id: seen\n    exec: [echo, \"{{ steps.on.json.first }}\"]\n    stdin: \"\"\n",
        ),
    ])
    .await;
    let file = |name: &str| {
        std::fs::read_to_string(fw.dir.path().join(format!("config/triggers/{name}.yaml"))).unwrap()
    };

    // The rule runs on the one event, after the trigger was turned off in its file.
    assert_eq!(fw.emit("first", json!({"n": 1})).await["fired"], true);
    let detail = fw.first_ok_run("on-first").await;
    assert_eq!(detail["steps"][0]["out"], "first 1\n");
    assert_eq!(file("first"), "# fires once\nenabled: false\nonce: true\n");
    let again = fw.emit("first", json!({"n": 2})).await;
    assert_eq!(again["fired"], false, "{again}");

    // Without a rule it still fires (and counts), and still turns off.
    assert_eq!(fw.emit("lonely", json!({})).await["fired"], true);
    fw.wait_for("/api/list", "lonely to turn off", |v| {
        v["triggers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "lonely" && t["enabled"] == false)
    })
    .await;
    // The trigger turns off before its event reaches the engine, which counts it: wait for both.
    fw.wait_for("/api/status", "lonely's event to count", |v| v["fired"] == 2).await;

    // enable/disable steps: first and lonely come back, rearm turns itself off.
    assert_eq!(fw.emit("rearm", json!({})).await["fired"], true);
    let detail = fw.first_ok_run("rearm").await;
    assert_eq!(step(&detail, "on")["out"], "first: enabled\nlonely: enabled\n");
    assert_eq!(step(&detail, "seen")["out"], "enabled\n", "steps.on.json maps names to outcomes");
    assert_eq!(step(&detail, "off")["out"], "rearm: disabled\n");
    assert_eq!(file("first"), "# fires once\nenabled: true\nonce: true\n");
    assert!(file("rearm").contains("enabled: false"));
    assert_eq!(fw.emit("first", json!({"n": 3})).await["fired"], true);
    fw.wait_for("/api/runs?rule=on-first&status=ok", "a second run", |v| len(v) == 2).await;
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_web_page_is_turned_off_and_on_through_the_api() {
    let fw = start(&[]).await;
    let (code, st) = fw.patch_settings(json!({"web": false})).await;
    assert_eq!((code, &st["web"]), (200, &json!(false)), "{st}");
    let yaml = std::fs::read_to_string(fw.dir.path().join("config/firewhen.yaml")).unwrap();
    assert!(yaml.contains("web: false"), "{yaml}");
    let (code, page) = fw.get("/").await;
    assert_eq!(code, 404);
    assert!(page.as_str().is_some_and(|t| t.contains("turned off")), "{page}");
    assert_eq!(fw.get("/api/status").await.0, 200);
    let (code, st) = fw.patch_settings(json!({"web": true})).await;
    assert_eq!((code, &st["web"]), (200, &json!(true)), "{st}");
    let r = fw.http.get(fw.url("/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_data_dir_starts_with_no_triggers_or_rules() {
    let fw = start_in(tempfile::tempdir().unwrap(), None).await;
    let list = fw.get_ok("/api/list").await;
    assert_eq!((len(&list["triggers"]), len(&list["rules"])), (0, 0), "{list}");
    let config = fw.dir.path().join("config");
    assert!(config.join("firewhen.yaml").is_file() && config.join("bin/note").is_file());
    assert!(len(&fw.get_ok("/api/templates").await) >= 9);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_data_dir_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let chmod =
        |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    let serve = |data: &Path, config: Option<&Path>| {
        let mut opts = ServeOptions::new(data);
        opts.listen = Some("127.0.0.1:0".into());
        if let Some(c) = config {
            opts.config_dir = c.to_path_buf();
        }
        unless_locked(move || Service::start(opts.clone()))
    };
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("new/data");
    let (config, db) = (data.join("config"), data.join("firewhen.db"));
    let db_files = ["firewhen.db", "firewhen.db-wal", "firewhen.db-shm"].map(|f| data.join(f));

    // New: the folders 0700, the database files (while open) 0600; parents as usual.
    let svc = serve(&data, None).await.unwrap();
    assert_eq!((mode(&data), mode(&config)), (0o700, 0o700));
    for f in &db_files {
        assert_eq!(mode(f), 0o600, "{}", f.display());
    }
    assert_ne!(mode(&root.path().join("new")), 0o700);
    svc.shutdown().await.unwrap();

    // Opened up by hand (or by an older version): taken back at start-up.
    chmod(&data, 0o755);
    chmod(&config, 0o775);
    chmod(&db, 0o644);
    chmod(&config.join("firewhen.yaml"), 0o644);
    let svc = serve(&data, None).await.unwrap();
    assert_eq!((mode(&data), mode(&config), mode(&db)), (0o700, 0o700, 0o600));
    assert_eq!(mode(&config.join("firewhen.yaml")), 0o644, "files in it stay");
    svc.shutdown().await.unwrap();

    // A config folder chosen with --config is left as it is.
    let own = root.path().join("own-config");
    std::fs::create_dir(&own).unwrap();
    chmod(&own, 0o755);
    let svc = serve(&data, Some(&own)).await.unwrap();
    assert_eq!(mode(&own), 0o755);
    svc.shutdown().await.unwrap();
}

#[test]
fn validate_reports_each_file() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("triggers/ok.yaml", "every: 1m\n"),
            ("rules/broken.yaml", "on: ok\ndo:\n  - exec: [\"true\"]\n    bogus: 1\n"),
        ],
    );
    let mut out = Vec::new();
    let errors = firewhen::validate(dir.path(), &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(errors, 1, "{out}");
    assert!(out.contains("ok       trigger   ok"), "{out}");
    assert!(out.contains("error    rule      broken"), "{out}");
    assert!(out.contains("bogus"), "{out}");
    assert!(firewhen::validate(&dir.path().join("missing"), &mut Vec::new()).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_steps_chain_rules_and_a_loop_stops() {
    let fw = start(&[
        ("firewhen.yaml", "tz: Asia/Tokyo\n"),
        ("triggers/start.yaml", "description: event only\n"),
        ("triggers/next.yaml", "description: event only\n"),
        ("triggers/spin.yaml", "description: event only\n"),
        (
            "rules/chain.yaml",
            "on: start\ndo:\n  - id: go\n    emit: next\n    data: {n: \"{{ event.data.n }}\", day: \"{{ date(now, tz) }}\", zone: \"{{ tz }}\"}\n",
        ),
        (
            "rules/after.yaml",
            "on: next\ndo:\n  - exec: [echo, \"{{ event.kind }} {{ event.data.n + 1 }} {{ event.data.zone }} {{ event.data.day }}\"]\n    stdin: \"\"\n",
        ),
        ("rules/spin.yaml", "on: spin\ndo:\n  - emit: spin\n"),
    ])
    .await;

    assert_eq!(fw.emit("start", json!({"n": 2})).await["fired"], true);
    let go = fw.first_ok_run("chain").await;
    assert_eq!(step(&go, "go")["out"], "next: fired\n");
    let after = fw.first_ok_run("after").await;
    let out = after["steps"][0]["out"].as_str().unwrap().to_string();
    let words: Vec<&str> = out.split_whitespace().collect();
    assert_eq!(&words[..3], ["rule", "3", "Asia/Tokyo"], "{out}");
    assert!(
        words[3].len() == 10 && words[3].as_bytes()[4] == b'-' && words[3].as_bytes()[7] == b'-',
        "{out}"
    );

    // A rule that emits its own trigger: 8 emits in a row, then the 9th run's emit is refused.
    assert_eq!(fw.emit("spin", json!({})).await["fired"], true);
    let failed =
        fw.wait_for("/api/runs?rule=spin&status=failed", "the loop to stop", |v| len(v) == 1).await;
    assert!(
        failed[0]["reason"].as_str().is_some_and(|r| r.contains("8 rule emits in a row")),
        "{failed}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(len(&fw.get_ok("/api/runs?rule=spin&limit=100").await), 9);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_runs_emit_the_failures_trigger() {
    let fw = start(&[
        ("firewhen.yaml", "# settings\n"),
        ("triggers/job.yaml", "description: event only\n"),
        ("triggers/run_failed.yaml", "description: failed runs\n"),
        ("rules/job.yaml", "on: job\ndo:\n  - id: work\n    exec: [sh, -c, \"exit 3\"]\n    stdin: \"\"\n"),
        (
            "rules/alert.yaml",
            "on: run_failed\ndo:\n  - exec: [echo, \"{{ event.data.rule }} {{ event.data.status }} {{ event.kind }} {{ event.data.trigger }} | {{ event.data.error }}\"]\n    stdin: \"\"\n",
        ),
        ("rules/alert-broken.yaml", "on: run_failed\ndo:\n  - exec: [sh, -c, \"exit 1\"]\n    stdin: \"\"\n"),
    ])
    .await;
    let (code, st) = fw.patch_settings(json!({"failures": "nope"})).await;
    assert!(code == 422 && st.to_string().contains("no trigger named `nope`"), "{code} {st}");
    let (code, st) = fw.patch_settings(json!({"failures": "run_failed"})).await;
    assert_eq!((code, &st["failures"]), (200, &json!("run_failed")), "{st}");
    let yaml = || std::fs::read_to_string(fw.dir.path().join("config/firewhen.yaml")).unwrap();
    assert_eq!(yaml(), "# settings\nfailures: run_failed\n");

    fw.emit("job", json!({})).await;
    let alert = fw.first_ok_run("alert").await;
    let out = alert["steps"][0]["out"].as_str().unwrap();
    assert!(out.starts_with("job failed rule job | step `work` failed: "), "{out}");
    assert!(out.contains('3'), "the exit code is in the error: {out}");
    // alert-broken failed on the failures trigger itself: not emitted again.
    fw.wait_for("/api/runs?rule=alert-broken&status=failed", "alert-broken to fail", |v| {
        len(v) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(len(&fw.get_ok("/api/runs?rule=alert").await), 1);

    // A dry or real test run that fails is not reported.
    let (code, rep) = fw.post("/api/rules/job/test", json!({"execute": true})).await;
    assert_eq!((code, &rep["executed"]), (200, &json!(true)), "{rep}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(len(&fw.get_ok("/api/runs?rule=alert").await), 1);

    // Turned off: the line goes, failures stop.
    let (code, st) = fw.patch_settings(json!({"failures": null})).await;
    assert_eq!((code, &st["failures"]), (200, &Value::Null), "{st}");
    assert_eq!(yaml(), "# settings\n");
    fw.emit("job", json!({})).await;
    fw.wait_for("/api/runs?rule=job&status=failed", "a second failed job", |v| len(v) == 2).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(len(&fw.get_ok("/api/runs?rule=alert").await), 1);
    fw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_emits_and_wait() {
    let fw = start(&[
        ("triggers/button.yaml", "page_key_file: ../button.key\n"),
        ("rules/press.yaml", "on: button\ndo:\n  - exec: [echo, early]\n  - exec: [cat]\n"),
        ("triggers/lonely.yaml", "description: no rule listens\n"),
        ("triggers/gated.yaml", "description: its rule's if is false\n"),
        ("rules/never.yaml", "on: gated\nif: \"false\"\ndo: [{exec: [\"true\"]}]\n"),
        ("triggers/slow.yaml", "description: a run longer than the wait\n"),
        ("rules/slowly.yaml", "on: slow\ndo: [{exec: [sleep, \"2\"]}]\n"),
    ])
    .await;
    let key = "page-key-0123456789abcdef";
    let key_path = fw.dir.path().join("button.key");
    std::fs::write(&key_path, format!("{key}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let page_emit = |key: &str| {
        fw.http
            .post(fw.url("/api/events/button?wait=10s"))
            .header("origin", "null")
            .header("x-firewhen-key", key)
            .json(&json!({"start": "17:00"}))
            .send()
    };

    // A page emit fires, waits for the run and returns its last step's output.
    let r = page_emit(key).await.unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "null");
    let (status, v) = Fw::json_of(r).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["fired"], true, "{v}");
    let runs = v["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{v}");
    assert_eq!((runs[0]["rule"].as_str(), runs[0]["status"].as_str()), (Some("press"), Some("ok")));
    let stdin: Value = serde_json::from_str(runs[0]["out"].as_str().unwrap()).unwrap();
    assert_eq!(
        (&stdin["data"], stdin["kind"].as_str()),
        (&json!({"start": "17:00"}), Some("manual"))
    );
    assert_eq!(stdin["id"], v["event_id"]);

    // A wrong key: refused, nothing fired.
    let (status, v) = Fw::json_of(page_emit("wrong-0123456789abcdef").await.unwrap()).await;
    assert_eq!((status, v["error"].as_str()), (403, Some("forbidden: page emit refused")));
    // (History is written asynchronously: the first run's record may still be on its way.)
    let runs = fw.wait_for("/api/runs?rule=press", "the first run", |v| v[0].is_object()).await;
    assert_eq!(runs.as_array().unwrap().len(), 1, "{runs}");

    // `wait` with no listening rule, or a false `if`: no runs, at once.
    for trigger in ["lonely", "gated"] {
        let started = Instant::now();
        let (status, v) = fw.post(&format!("/api/events/{trigger}?wait=5s"), json!({})).await;
        assert_eq!((status, &v["runs"]), (200, &json!([])), "{trigger}: {v}");
        assert!(started.elapsed() < Duration::from_secs(2), "{trigger} waited");
    }
    // A run longer than the wait: the reply says so.
    let (_, v) = fw.post("/api/events/slow?wait=300ms", json!({})).await;
    assert_eq!(v["runs"], json!([]), "{v}");
    assert!(v["note"].as_str().unwrap().contains("1 run(s) still going"), "{v}");
    fw.stop().await;
}
