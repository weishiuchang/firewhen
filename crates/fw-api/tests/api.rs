//! REST, SSE, static and security tests against fakes, through `tower::ServiceExt::oneshot`.

mod common;

use axum::body::Body;
use common::*;
use fw_api::ApiOptions;
use fw_core::control::{Kind, LiveEvent};
use fw_core::history::{EventQuery, RunQuery, RunStatus, StatsQuery};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn healthz_status_list() {
    let a = app();
    let r = call(&a.router, "GET", "/healthz", "").await;
    assert_eq!(r.status(), 200);
    assert_eq!(text(r).await, "ok");

    let r = call(&a.router, "GET", "/api/status", "").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/json");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    let v = json_of(r).await;
    assert_eq!(v["version"], "test");
    assert!(v["store"].is_null());

    let v = json_of(call(&a.router, "GET", "/api/templates", "").await).await;
    assert_eq!((&v[0]["kind"], &v[0]["name"]), (&json!("trigger"), &json!("tick")));

    let v = json_of(call(&a.router, "GET", "/api/list", "").await).await;
    assert_eq!(v["triggers"][0]["name"], "tick");
    assert_eq!(v["rules"][0]["name"], "notify");
    assert_eq!(v["trigger_status"][0]["wake"], "every 1m");
    assert!(v["rule_status"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn enabled_and_settings_routes() {
    let a = app();
    let r = call(&a.router, "POST", "/api/rules/notify/enabled", r#"{"enabled": false}"#).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers().contains_key("etag"));
    assert_eq!(json_of(r).await["info"]["enabled"], false);
    for (body, code) in [(r#"{"enabled": "no"}"#, 400), (r#"{"on": true}"#, 400), ("", 400)] {
        assert_eq!(
            call(&a.router, "POST", "/api/rules/notify/enabled", body).await.status(),
            code,
            "{body}"
        );
    }
    assert_eq!(
        call(&a.router, "POST", "/api/rules/nope/enabled", r#"{"enabled": true}"#).await.status(),
        404
    );

    let r = call(&a.router, "PATCH", "/api/settings", r#"{"paused": true}"#).await;
    assert_eq!(r.status(), 200);
    assert_eq!(json_of(r).await["paused"], true);
    let r = call(&a.router, "PATCH", "/api/settings", r#"{"history_max_bytes": "1KB"}"#).await;
    assert_eq!(r.status(), 422);
    assert!(json_of(r).await["errors"][0].as_str().unwrap().contains("1MB"));
    for body in ["{}", r#"{"tz": "UTC"}"#, "[1]"] {
        assert_eq!(call(&a.router, "PATCH", "/api/settings", body).await.status(), 400, "{body}");
    }
}

#[tokio::test]
async fn the_web_page_can_be_turned_off_and_on() {
    let a = app();
    let r = call(&a.router, "PATCH", "/api/settings", r#"{"web": false}"#).await;
    assert_eq!((r.status().as_u16(), json_of(r).await["web"].clone()), (200, json!(false)));
    for path in ["/", "/app.js", "/runs"] {
        let r = call(&a.router, "GET", path, "").await;
        assert_eq!(r.status(), 404, "{path}");
        assert_eq!(r.headers()["cache-control"], "no-store");
        let t = text(r).await;
        assert!(t.contains("turned off") && t.contains(r#"{"web": true}"#), "{t}");
    }
    // The API and the health check still answer.
    assert_eq!(call(&a.router, "GET", "/api/list", "").await.status(), 200);
    assert_eq!(call(&a.router, "GET", "/healthz", "").await.status(), 200);
    assert_eq!(call(&a.router, "GET", "/api/nope", "").await.status(), 404);
    let r = call(&a.router, "PATCH", "/api/settings", r#"{"web": true}"#).await;
    assert_eq!(json_of(r).await["web"], true);
    let page = text(call(&a.router, "GET", "/runs", "").await).await;
    assert!(!page.contains("turned off"), "{page}");
}

#[tokio::test]
async fn object_etag_and_if_match_flows() {
    let a = app();
    let r = call(&a.router, "GET", "/api/triggers/tick", "").await;
    assert_eq!(r.status(), 200);
    let hash = a.ctl.hash_of(Kind::Trigger, "tick").unwrap();
    assert_eq!(r.headers()["etag"], format!("\"{hash}\"").as_str());
    let v = json_of(r).await;
    assert_eq!(v["text"], "every: 1m\n");
    assert_eq!(v["info"]["kind"], "trigger");

    // Unknown, invalid name.
    let r = call(&a.router, "GET", "/api/rules/nope", "").await;
    assert_eq!(r.status(), 404);
    assert!(json_of(r).await["error"].as_str().unwrap().contains("not found"));
    let r = call(&a.router, "GET", "/api/rules/Bad.Name", "").await;
    assert_eq!(r.status(), 400);
    assert!(json_of(r).await["error"].as_str().unwrap().contains("invalid name"));

    // Create: 201 with the new ETag; text stored as sent.
    let yaml = "on: tick\n# keep me\ndo:\n  - exec: [echo, hi]\n";
    let r = call(&a.router, "PUT", "/api/rules/hello", yaml).await;
    assert_eq!(r.status(), 201);
    let etag = r.headers()["etag"].to_str().unwrap().to_string();
    let v = json_of(r).await;
    assert_eq!(v["created"], true);
    assert_eq!(format!("\"{}\"", v["info"]["hash"].as_str().unwrap()), etag);
    assert_eq!(a.ctl.files.lock().unwrap()[&(Kind::Rule, "hello".to_string())], yaml);

    // Update with the matching If-Match: 200, warnings passed through.
    let r = send(
        &a.router,
        req("PUT", "/api/rules/hello")
            .header("if-match", &etag)
            .body(Body::from("on: warn\ndo: []\n"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
    let new_etag = r.headers()["etag"].to_str().unwrap().to_string();
    let v = json_of(r).await;
    assert_eq!(v["created"], false);
    assert_eq!(v["warnings"][0], "unknown trigger `nope`");

    // Stale If-Match: 409 with the current hash.
    let r = send(
        &a.router,
        req("PUT", "/api/rules/hello")
            .header("if-match", &etag)
            .body(Body::from("on: tick\ndo: []\n"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 409);
    let v = json_of(r).await;
    assert!(v["error"].as_str().unwrap().starts_with("conflict"));
    assert_eq!(format!("\"{}\"", v["current_hash"].as_str().unwrap()), new_etag);

    // Invalid: 422 with errors; nothing changes.
    let r = call(&a.router, "PUT", "/api/rules/hello", "bad: 1\n").await;
    assert_eq!(r.status(), 422);
    let v = json_of(r).await;
    assert_eq!(v["errors"][0], "line 1: unknown field `bad`");
    assert_eq!(
        a.ctl.files.lock().unwrap()[&(Kind::Rule, "hello".to_string())],
        "on: warn\ndo: []\n"
    );

    // Non-UTF-8 body: 400.
    let r =
        send(&a.router, req("PUT", "/api/rules/hello").body(Body::from(vec![0xff, 0xfe])).unwrap())
            .await;
    assert_eq!(r.status(), 400);

    // Delete: stale If-Match 409, matching 204, then gone.
    let r = send(
        &a.router,
        req("DELETE", "/api/rules/hello").header("if-match", &etag).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 409);
    let r = send(
        &a.router,
        req("DELETE", "/api/rules/hello")
            .header("if-match", &new_etag)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 204);
    assert!(text(r).await.is_empty());
    assert_eq!(call(&a.router, "GET", "/api/rules/hello", "").await.status(), 404);
    assert_eq!(call(&a.router, "DELETE", "/api/rules/hello", "").await.status(), 404);
}

#[tokio::test]
async fn validate_endpoint() {
    let a = app();
    let v = json_of(call(&a.router, "POST", "/api/validate/trigger", "every: 1m\n").await).await;
    assert_eq!(v, json!({"ok": true, "errors": [], "warnings": []}));
    let v = json_of(call(&a.router, "POST", "/api/validate/rule", "on: warn\n").await).await;
    assert_eq!(v, json!({"ok": true, "errors": [], "warnings": ["unknown trigger `nope`"]}));
    let r = call(&a.router, "POST", "/api/validate/rule", "bad: 1\n").await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        json_of(r).await,
        json!({"ok": false, "errors": ["line 1: unknown field `bad`"], "warnings": []})
    );
    assert_eq!(call(&a.router, "POST", "/api/validate/thing", "").await.status(), 404);
}

#[tokio::test]
async fn test_emit_and_mcp_calls() {
    let a = app();
    let v = json_of(call(&a.router, "POST", "/api/rules/notify/test", "").await).await;
    assert_eq!(v["executed"], false);
    assert!(v["run_id"].is_null());
    let ev = json!({"trigger": "tick", "data": {"x": 1}});
    let body = json!({"event": ev, "execute": true}).to_string();
    let v = json_of(call(&a.router, "POST", "/api/rules/notify/test", &body).await).await;
    assert_eq!(v["executed"], true);
    assert_eq!(v["run_id"], 7);
    assert_eq!(a.ctl.tested.lock().unwrap()[1], ("notify".to_string(), Some(ev), true));
    assert_eq!(call(&a.router, "POST", "/api/rules/ghost/test", "").await.status(), 404);
    assert_eq!(call(&a.router, "POST", "/api/rules/notify/test", "{").await.status(), 400);

    let v = json_of(call(&a.router, "POST", "/api/events/tick", "").await).await;
    assert_eq!(v, json!({"event_id": 99, "fired": true, "note": null}));
    call(&a.router, "POST", "/api/events/tick", r#"{"line": "sev1"}"#).await;
    call(&a.router, "POST", "/api/events/tick", "[1,2]").await;
    call(&a.router, "POST", "/api/events/tick?wait=30s", "").await;
    let emitted = a.ctl.emitted.lock().unwrap().clone();
    assert_eq!(emitted[0], ("tick".to_string(), json!({}), None));
    assert_eq!(emitted[1].1, json!({"line": "sev1"}));
    assert_eq!(emitted[2].1, json!([1, 2]));
    assert_eq!(emitted[3].2, Some(std::time::Duration::from_secs(30)));
    for bad in ["6m", "0s", "soon"] {
        let r = call(&a.router, "POST", &format!("/api/events/tick?wait={bad}"), "").await;
        assert_eq!(r.status(), 400, "wait={bad}");
    }
    assert_eq!(a.ctl.emitted.lock().unwrap().len(), 4);
    assert_eq!(call(&a.router, "POST", "/api/events/tick", "nope").await.status(), 400);
    assert_eq!(call(&a.router, "POST", "/api/events/missing", "").await.status(), 404);
    assert_eq!(call(&a.router, "GET", "/api/events/tick", "").await.status(), 405);

    let v =
        json_of(call(&a.router, "POST", "/api/mcp/local-tools/query", r#"{"q": "x"}"#).await).await;
    assert_eq!(v["ok"], true);
    assert_eq!(v["out"], "local-tools/query");
    assert_eq!(v["json"], json!({"q": "x"}));
}

#[tokio::test]
async fn history_queries() {
    let a = app();
    let r = call(
        &a.router,
        "GET",
        "/api/runs?rule=notify&status=timed_out&since=10&until=20&before=99&limit=1000",
        "",
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(json_of(r).await[0]["id"], 1);
    assert_eq!(
        a.hist.runs_q.lock().unwrap().clone().unwrap(),
        RunQuery {
            rule: Some("notify".into()),
            status: Some(RunStatus::TimedOut),
            since_ms: Some(10),
            until_ms: Some(20),
            before_id: Some(99),
            limit: Some(500),
        }
    );
    // Defaults; empty values count as absent.
    call(&a.router, "GET", "/api/runs?rule=&status=&limit=", "").await;
    assert_eq!(
        a.hist.runs_q.lock().unwrap().clone().unwrap(),
        RunQuery { limit: Some(50), ..Default::default() }
    );
    for bad in ["/api/runs?status=weird", "/api/runs?since=abc", "/api/runs?limit=-1"] {
        let r = call(&a.router, "GET", bad, "").await;
        assert_eq!(r.status(), 400, "{bad}");
        assert!(json_of(r).await["error"].is_string());
    }

    let v = json_of(call(&a.router, "GET", "/api/runs/42", "").await).await;
    assert_eq!(v["run"]["id"], 42);
    assert_eq!(v["rule_text"], "on: tick\n");
    assert_eq!(call(&a.router, "GET", "/api/runs/43", "").await.status(), 404);
    assert_eq!(call(&a.router, "GET", "/api/runs/x", "").await.status(), 400);
    let r = call(&a.router, "GET", "/api/runs/500", "").await;
    assert_eq!(r.status(), 500);
    assert_eq!(json_of(r).await["error"], "store: disk on fire");

    let v =
        json_of(call(&a.router, "GET", "/api/events?trigger=tick&since=5&limit=3", "").await).await;
    assert_eq!(v[0]["kind"], "time");
    let want = EventQuery { trigger: Some("tick".into()), since_ms: Some(5), limit: Some(3) };
    assert_eq!(a.hist.events_q.lock().unwrap().clone().unwrap(), want);

    let v = json_of(call(&a.router, "GET", "/api/probes?trigger=web", "").await).await;
    assert_eq!(v[0]["value"], 3);
    let want = EventQuery { trigger: Some("web".into()), ..Default::default() };
    assert_eq!(a.hist.probes_q.lock().unwrap().clone().unwrap(), want);

    let v = json_of(
        call(&a.router, "GET", "/api/stats?rule=notify&trigger=tick&since=1&until=2", "").await,
    )
    .await;
    assert_eq!(v[0]["p95_ms"], 7);
    let want = StatsQuery {
        rule: Some("notify".into()),
        trigger: Some("tick".into()),
        since_ms: Some(1),
        until_ms: Some(2),
    };
    assert_eq!(a.hist.stats_q.lock().unwrap().clone().unwrap(), want);
    call(&a.router, "GET", "/api/stats", "").await;
    assert_eq!(a.hist.stats_q.lock().unwrap().clone().unwrap(), StatsQuery::default());

    let v = json_of(call(&a.router, "GET", "/api/samples?since=100&limit=10", "").await).await;
    assert_eq!(v[0]["open_fds"], 5);
    assert_eq!(a.hist.samples_q.lock().unwrap().unwrap(), (Some(100), Some(10)));
}

fn fired(id: i64) -> LiveEvent {
    let mut event = event_record();
    event.id = id;
    LiveEvent::Fired { event }
}

#[tokio::test]
async fn sse_first_event_and_lag_skip() {
    let a = app();
    let r = call(&a.router, "GET", "/api/stream", "").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    let mut sse = SseReader::new(r);
    a.ctl.tx.send(fired(1)).unwrap();
    a.ctl.tx.send(LiveEvent::ConfigReloaded { errors: 2 }).unwrap();
    let m = sse.next().await.unwrap();
    assert_eq!(m.event.as_deref(), Some("fired"));
    let v: serde_json::Value = serde_json::from_str(&m.data).unwrap();
    assert_eq!(v["type"], "fired");
    assert_eq!(v["event"]["id"], 1);
    let m = sse.next().await.unwrap();
    assert_eq!(m.event.as_deref(), Some("config_reloaded"));
    assert_eq!(m.data, r#"{"type":"config_reloaded","errors":2}"#);

    // A lagging subscriber skips what it missed and carries on.
    let a = app_with(ApiOptions { port: PORT, allowed_hosts: vec![], token: None }, 2);
    let mut sse = SseReader::new(call(&a.router, "GET", "/api/stream", "").await);
    for id in 1..=5 {
        a.ctl.tx.send(fired(id)).unwrap();
    }
    let v: serde_json::Value = serde_json::from_str(&sse.next().await.unwrap().data).unwrap();
    assert_eq!(v["event"]["id"], 4);
    let v: serde_json::Value = serde_json::from_str(&sse.next().await.unwrap().data).unwrap();
    assert_eq!(v["event"]["id"], 5);

    // The stream ends when the sender closes.
    drop(a.router);
    let ctl = std::sync::Arc::into_inner(a.ctl).expect("router released its Control");
    drop(ctl);
    assert!(sse.next().await.is_none());
}

#[tokio::test]
async fn sse_ends_on_shutdown() {
    let a = app();
    let mut sse = SseReader::new(call(&a.router, "GET", "/api/stream", "").await);
    a.ctl.tx.send(fired(1)).unwrap();
    assert!(sse.next().await.is_some());
    a.shutdown.shutdown();
    assert!(sse.next().await.is_none());
    // New streams end at once.
    let mut sse = SseReader::new(call(&a.router, "GET", "/api/stream", "").await);
    assert!(tokio::time::timeout(Duration::from_secs(2), sse.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn host_check() {
    let a = app_with(
        ApiOptions {
            port: PORT,
            allowed_hosts: vec!["firewhen.local".into(), "box:8080".into()],
            token: None,
        },
        8,
    );
    for host in [
        "127.0.0.1:7790",
        "localhost:7790",
        "[::1]:7790",
        "LOCALHOST:7790",
        "firewhen.local",
        "firewhen.local:9",
        "box:8080",
    ] {
        let r = send(
            &a.router,
            http::Request::get("/healthz").header("host", host).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(r.status(), 200, "{host}");
    }
    for host in
        ["evil.com:7790", "127.0.0.1:7791", "localhost", "box:8081", "127.0.0.1.nip.io:7790"]
    {
        let r = send(
            &a.router,
            http::Request::get("/api/list").header("host", host).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(r.status(), 403, "{host}");
        assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        assert!(json_of(r).await["error"].as_str().unwrap().contains("Host"));
    }
    let r = send(&a.router, http::Request::get("/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 403, "no Host");
    let r = send(
        &a.router,
        http::Request::get("/mcp").header("host", "evil.com:7790").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 403, "MCP is guarded too");
}

#[tokio::test]
async fn origin_check() {
    let a = app();
    let post = |origin: &str| {
        req("POST", "/api/events/tick").header("origin", origin).body(Body::from("{}")).unwrap()
    };
    assert_eq!(send(&a.router, post("http://127.0.0.1:7790")).await.status(), 200);
    assert_eq!(send(&a.router, post("http://localhost:7790")).await.status(), 200);
    for bad in ["https://evil.com", "http://localhost:7791", "http://localhost"] {
        let r = send(&a.router, post(bad)).await;
        assert_eq!(r.status(), 403, "{bad}");
        assert!(json_of(r).await["error"].as_str().unwrap().contains("cross-origin"));
    }
    // `Origin: null` passes only for page emits (`page_emits`): elsewhere it is cross-origin.
    for origin in ["https://evil.com", "null"] {
        let r = send(
            &a.router,
            req("DELETE", "/api/rules/notify")
                .header("origin", origin)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status(), 403, "{origin}");
        assert!(json_of(r).await["error"].as_str().unwrap().contains("cross-origin"));
    }
    for (m, path) in [("PUT", "/api/rules/x"), ("POST", "/api/rules/notify/test"), ("POST", "/mcp")]
    {
        let r = send(&a.router, req(m, path).header("origin", "null").body(Body::empty()).unwrap());
        assert_eq!(r.await.status(), 403, "{m} {path}");
    }
    assert!(a.ctl.hash_of(Kind::Rule, "notify").is_some());
    // No Origin (CLI, MCP clients) passes; GET with a foreign Origin passes.
    assert_eq!(
        send(&a.router, req("POST", "/api/events/tick").body(Body::empty()).unwrap())
            .await
            .status(),
        200
    );
    let r = send(
        &a.router,
        req("GET", "/api/list").header("origin", "https://evil.com").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn token_and_login() {
    let token = "s3cr3t; with=odd chars";
    let a =
        app_with(ApiOptions { port: PORT, allowed_hosts: vec![], token: Some(token.into()) }, 8);
    assert_eq!(call(&a.router, "GET", "/healthz", "").await.status(), 200);
    for (m, path) in [("GET", "/api/list"), ("GET", "/"), ("POST", "/mcp"), ("GET", "/api/stream")]
    {
        let r = call(&a.router, m, path, "").await;
        assert_eq!(r.status(), 401, "{m} {path}");
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
        assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        assert!(json_of(r).await["error"].as_str().unwrap().contains("/login?token="));
    }
    let bearer = |t: &str| {
        req("GET", "/api/list")
            .header("authorization", format!("Bearer {t}"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(send(&a.router, bearer(token)).await.status(), 200);
    assert_eq!(send(&a.router, bearer("wrong")).await.status(), 401);

    let r = call(&a.router, "GET", "/login?token=wrong", "").await;
    assert_eq!(r.status(), 401);
    assert!(r.headers().get("set-cookie").is_none());
    let r = call(&a.router, "GET", "/login?token=s3cr3t%3B%20with%3Dodd%20chars", "").await;
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/");
    let cookie = r.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(cookie.ends_with("; HttpOnly; SameSite=Strict; Path=/"), "{cookie}");
    let pair = cookie.split(';').next().unwrap().to_string();
    assert!(pair.starts_with("firewhen_token="));
    let r = send(
        &a.router,
        req("GET", "/api/list")
            .header("cookie", format!("theme=dark; {pair}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
    let r = send(
        &a.router,
        req("GET", "/api/list")
            .header("cookie", "firewhen_token=s3cr3t")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 401);

    // Without a token, /login just goes home.
    let a = app();
    let r = call(&a.router, "GET", "/login?token=x", "").await;
    assert_eq!(r.status(), 303);
    assert!(r.headers().get("set-cookie").is_none());
}

#[tokio::test]
async fn static_and_not_found() {
    let a = app();
    // The real web/ directory is being written elsewhere: only check the shape.
    let r = call(&a.router, "GET", "/", "").await;
    match r.status().as_u16() {
        200 => {
            assert_eq!(r.headers()["content-type"], "text/html; charset=utf-8");
            assert_eq!(r.headers()["cache-control"], "no-cache");
            assert!(r.headers().contains_key("etag"));
            let csp = r.headers()["content-security-policy"].to_str().unwrap();
            assert!(csp.starts_with("default-src 'self'"), "{csp}");
        }
        404 => {}
        s => panic!("unexpected status {s}"),
    }
    let r = call(&a.router, "GET", "/definitely-not-a-file.txt", "").await;
    assert_eq!(r.status(), 404);
    let r = call(&a.router, "GET", "/api/nope", "").await;
    assert_eq!(r.status(), 404);
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    assert!(r.headers().get("content-security-policy").is_none(), "the page's only");
    assert!(json_of(r).await["error"].as_str().unwrap().contains("/api/nope"));
    assert_eq!(call(&a.router, "POST", "/index.html", "").await.status(), 404);
    assert_eq!(call(&a.router, "PATCH", "/api/list", "").await.status(), 405);
}

/// A page emit: `Origin: null` on `POST /api/events/<name>` with header `X-Firewhen-Key`.
fn page_post(path: &str, key: Option<&str>) -> http::Request<Body> {
    let mut b =
        req("POST", path).header("origin", "null").header("content-type", "application/json");
    if let Some(k) = key {
        b = b.header("x-firewhen-key", k);
    }
    b.body(Body::from(r#"{"start": "17:00"}"#)).unwrap()
}

/// A key file only its owner can read, holding `key`.
fn key_file(dir: &std::path::Path, key: &str, mode: u32) -> std::path::PathBuf {
    let path = dir.join("page.key");
    std::fs::write(&path, format!("{key}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = mode;
    path
}

#[tokio::test]
async fn page_emits() {
    let key = "k3y-0123456789abcdef";
    let dir = tempfile::tempdir().unwrap();
    // With a token set: a page emit needs the trigger's key instead.
    let a =
        app_with(ApiOptions { port: PORT, allowed_hosts: vec![], token: Some("tok".into()) }, 8);
    a.ctl.page_keys.lock().unwrap().insert("tick".into(), key_file(dir.path(), key, 0o600));

    let r = send(&a.router, page_post("/api/events/tick?wait=10s", Some(key))).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["access-control-allow-origin"], "null");
    assert_eq!(r.headers()["vary"], "Origin");
    assert_eq!(json_of(r).await["fired"], true);
    let emitted = a.ctl.emitted.lock().unwrap().clone();
    assert_eq!(
        emitted,
        vec![("tick".into(), json!({"start": "17:00"}), Some(std::time::Duration::from_secs(10)))]
    );

    // One refusal for every reason, readable by the page; nothing emitted.
    let refusals = [
        ("/api/events/tick", Some("wrong-0123456789abcdef")),
        ("/api/events/tick", None),
        ("/api/events/notify", Some(key)),
        ("/api/events/missing", Some(key)),
    ];
    for (path, k) in refusals {
        let r = send(&a.router, page_post(path, k)).await;
        assert_eq!(r.status(), 403, "{path} {k:?}");
        assert_eq!(r.headers()["access-control-allow-origin"], "null");
        assert_eq!(json_of(r).await["error"], "forbidden: page emit refused");
    }
    #[cfg(unix)]
    {
        key_file(dir.path(), key, 0o644);
        let r = send(&a.router, page_post("/api/events/tick", Some(key))).await;
        assert_eq!(r.status(), 403, "a key file others can read");
        key_file(dir.path(), key, 0o600);
    }
    assert_eq!(a.ctl.emitted.lock().unwrap().len(), 1);
    // A bad `wait` is a 400 the page can read.
    let r = send(&a.router, page_post("/api/events/tick?wait=1h", Some(key))).await;
    assert_eq!(r.status(), 400);
    assert_eq!(r.headers()["access-control-allow-origin"], "null");

    // The preflight: the same for any name; without `Origin: null`, 405.
    for name in ["tick", "missing"] {
        let r = send(
            &a.router,
            req("OPTIONS", &format!("/api/events/{name}"))
                .header("origin", "null")
                .header("access-control-request-method", "POST")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status(), 204, "{name}");
        assert_eq!(r.headers()["access-control-allow-origin"], "null");
        assert_eq!(r.headers()["access-control-allow-methods"], "POST");
        assert_eq!(r.headers()["access-control-allow-headers"], "content-type, x-firewhen-key");
    }
    let r = send(
        &a.router,
        req("OPTIONS", "/api/events/tick")
            .header("authorization", "Bearer tok")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), 405);
    // Other routes still need the token, whatever the Origin.
    let r = send(
        &a.router,
        req("GET", "/api/list").header("origin", "null").body(Body::empty()).unwrap(),
    );
    assert_eq!(r.await.status(), 401);
    // The Host check still comes first.
    let r = page_post("/api/events/tick", Some(key));
    let (mut parts, body) = r.into_parts();
    parts.headers.insert("host", http::HeaderValue::from_static("evil.com:7790"));
    let r = send(&a.router, http::Request::from_parts(parts, body)).await;
    assert_eq!(r.status(), 403);
}
