//! Fakes of `Control` and `HistoryQuery`, and request helpers shared by the integration tests.
#![allow(dead_code)]

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use futures::StreamExt;
use fw_api::{ApiOptions, StreamShutdown};
use fw_core::action::ActionResult;
use fw_core::control::*;
use fw_core::event::WakeKind;
use fw_core::history::*;
use fw_core::state::TriggerState;
use fw_core::util::content_hash;
use http::{Request, Response};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tower::ServiceExt;

pub const PORT: u16 = 7790;
pub const HOST: &str = "127.0.0.1:7790";

pub struct FakeControl {
    pub tx: broadcast::Sender<LiveEvent>,
    pub files: Mutex<HashMap<(Kind, String), String>>,
    pub emitted: Mutex<Vec<(String, Value, Option<Duration>)>>,
    /// Triggers that take page emits, and their key files.
    pub page_keys: Mutex<HashMap<String, std::path::PathBuf>>,
    pub tested: Mutex<Vec<(String, Option<Value>, bool)>>,
    pub web: std::sync::atomic::AtomicBool,
}

impl FakeControl {
    pub fn new(capacity: usize) -> Self {
        let mut files = HashMap::new();
        files.insert((Kind::Trigger, "tick".to_string()), "every: 1m\n".to_string());
        files.insert(
            (Kind::Rule, "notify".to_string()),
            "on: tick\ndo:\n  - exec: [true]\n".to_string(),
        );
        FakeControl {
            tx: broadcast::channel(capacity).0,
            files: Mutex::new(files),
            emitted: Mutex::default(),
            page_keys: Mutex::default(),
            tested: Mutex::default(),
            web: true.into(),
        }
    }

    pub fn hash_of(&self, kind: Kind, name: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(&(kind, name.to_string()))
            .map(|t| content_hash(t.as_bytes()))
    }
}

pub fn info(kind: Kind, name: &str, text: &str) -> ObjectInfo {
    let hash = content_hash(text.as_bytes());
    ObjectInfo {
        kind,
        name: name.to_string(),
        path: format!("{}/{name}.yaml", kind.dir()),
        hash: Some(hash.clone()),
        enabled: true,
        valid: true,
        error: None,
        running_hash: Some(hash),
        description: None,
    }
}

fn check(text: &str) -> Result<Vec<String>, ControlError> {
    if text.contains("bad") {
        return Err(ControlError::Invalid(vec!["line 1: unknown field `bad`".into()]));
    }
    Ok(if text.contains("warn") { vec!["unknown trigger `nope`".into()] } else { vec![] })
}

#[async_trait]
impl Control for FakeControl {
    fn list(&self) -> Listing {
        let files = self.files.lock().unwrap();
        let mut l = Listing::default();
        for ((kind, name), text) in files.iter() {
            match kind {
                Kind::Trigger => l.triggers.push(info(*kind, name, text)),
                Kind::Rule => l.rules.push(info(*kind, name, text)),
            }
        }
        l.trigger_status.push(TriggerStatus {
            name: "tick".into(),
            wake: "every 1m".into(),
            ..Default::default()
        });
        l
    }

    fn get(&self, kind: Kind, name: &str) -> Result<ObjectFile, ControlError> {
        let files = self.files.lock().unwrap();
        let text = files
            .get(&(kind, name.to_string()))
            .ok_or_else(|| ControlError::NotFound(name.into()))?;
        Ok(ObjectFile { info: info(kind, name, text), text: text.clone() })
    }

    async fn put(
        &self,
        kind: Kind,
        name: &str,
        text: &str,
        if_match: Option<&str>,
    ) -> Result<PutOutcome, ControlError> {
        let warnings = check(text)?;
        let mut files = self.files.lock().unwrap();
        let key = (kind, name.to_string());
        let current = files.get(&key).map(|t| content_hash(t.as_bytes()));
        if let Some(m) = if_match
            && current.as_deref() != Some(m)
        {
            return Err(ControlError::Conflict { current_hash: current });
        }
        files.insert(key, text.to_string());
        Ok(PutOutcome { info: info(kind, name, text), created: current.is_none(), warnings })
    }

    async fn delete(
        &self,
        kind: Kind,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<(), ControlError> {
        let mut files = self.files.lock().unwrap();
        let key = (kind, name.to_string());
        let current = files.get(&key).map(|t| content_hash(t.as_bytes()));
        if current.is_none() {
            return Err(ControlError::NotFound(name.into()));
        }
        if let Some(m) = if_match
            && current.as_deref() != Some(m)
        {
            return Err(ControlError::Conflict { current_hash: current });
        }
        files.remove(&key);
        Ok(())
    }

    async fn validate(&self, _kind: Kind, text: &str) -> Result<Vec<String>, ControlError> {
        check(text)
    }

    async fn set_enabled(
        &self,
        kind: Kind,
        name: &str,
        enabled: bool,
    ) -> Result<PutOutcome, ControlError> {
        let files = self.files.lock().unwrap();
        let text = files
            .get(&(kind, name.to_string()))
            .ok_or_else(|| ControlError::NotFound(name.into()))?;
        Ok(PutOutcome {
            info: ObjectInfo { enabled, ..info(kind, name, text) },
            created: false,
            warnings: vec![],
        })
    }

    async fn set_settings(&self, patch: SettingsPatch) -> Result<DaemonStatus, ControlError> {
        if patch.history_max_bytes == Some(json!("1KB")) {
            return Err(ControlError::Invalid(vec![
                "history_max_bytes: must be at least 1MB".into(),
            ]));
        }
        if let Some(w) = patch.web {
            self.web.store(w, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(DaemonStatus {
            paused: patch.paused.unwrap_or(false),
            failures: patch.failures.flatten(),
            ..self.status()
        })
    }

    async fn test(
        &self,
        rule: &str,
        event: Option<Value>,
        execute: bool,
    ) -> Result<TestReport, ControlError> {
        if !self.files.lock().unwrap().contains_key(&(Kind::Rule, rule.to_string())) {
            return Err(ControlError::NotFound(format!("rule {rule}")));
        }
        self.tested.lock().unwrap().push((rule.into(), event.clone(), execute));
        Ok(TestReport {
            rule: rule.into(),
            event: event.unwrap_or_else(|| json!({"kind": "test"})),
            gate: None,
            steps: vec![],
            executed: execute,
            run_id: execute.then_some(7),
        })
    }

    async fn emit(
        &self,
        trigger: &str,
        payload: Value,
        wait: Option<Duration>,
    ) -> Result<EmitResult, ControlError> {
        if trigger == "missing" {
            return Err(ControlError::NotFound(format!("trigger {trigger}")));
        }
        self.emitted.lock().unwrap().push((trigger.into(), payload, wait));
        Ok(EmitResult { event_id: Some(99), fired: true, ..Default::default() })
    }

    fn page_key_file(&self, trigger: &str) -> Option<std::path::PathBuf> {
        self.page_keys.lock().unwrap().get(trigger).cloned()
    }

    async fn call_mcp(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<ActionResult, ControlError> {
        Ok(ActionResult {
            ok: true,
            out: format!("{server}/{tool}"),
            json: Some(args),
            ..Default::default()
        })
    }

    fn templates(&self) -> Vec<Template> {
        vec![Template {
            kind: Kind::Trigger,
            name: "tick".into(),
            description: Some("Every minute.".into()),
            source: Some("every".into()),
            probe: false,
            text: "description: Every minute.\nevery: 1m\n".into(),
        }]
    }

    fn status(&self) -> DaemonStatus {
        DaemonStatus {
            version: "test".into(),
            listen: "127.0.0.1:7790".into(),
            web: self.web(),
            ..Default::default()
        }
    }

    fn web(&self) -> bool {
        self.web.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn subscribe(&self) -> broadcast::Receiver<LiveEvent> {
        self.tx.subscribe()
    }
}

#[derive(Default)]
pub struct FakeHistory {
    pub runs_q: Mutex<Option<RunQuery>>,
    pub events_q: Mutex<Option<EventQuery>>,
    pub probes_q: Mutex<Option<EventQuery>>,
    pub stats_q: Mutex<Option<StatsQuery>>,
    pub samples_q: Mutex<Option<(Option<i64>, Option<u32>)>>,
}

pub fn summary(id: i64) -> RunSummary {
    RunSummary {
        id,
        rule: "notify".into(),
        rule_hash: "h".into(),
        trigger: "tick".into(),
        event_id: 5,
        queued_ms: 1000,
        started_ms: 1001,
        ended_ms: Some(1010),
        status: RunStatus::Ok,
        reason: None,
        duration_ms: Some(9),
        queue_ms: 1,
    }
}

pub fn event_record() -> EventRecord {
    EventRecord {
        id: 5,
        trigger: "tick".into(),
        at_ms: 1000,
        kind: WakeKind::Time,
        value: None,
        prev: None,
        data: json!({"scheduled_ms": 1000}),
    }
}

impl HistoryQuery for FakeHistory {
    fn runs(&self, q: &RunQuery) -> Result<Vec<RunSummary>, StoreError> {
        *self.runs_q.lock().unwrap() = Some(q.clone());
        Ok(vec![summary(1)])
    }

    fn run(&self, id: i64) -> Result<Option<RunDetail>, StoreError> {
        if id == 500 {
            return Err(StoreError("disk on fire".into()));
        }
        Ok((id == 42).then(|| RunDetail {
            run: summary(42),
            event: Some(event_record()),
            steps: vec![],
            rule_text: Some("on: tick\n".into()),
        }))
    }

    fn events(&self, q: &EventQuery) -> Result<Vec<EventRecord>, StoreError> {
        *self.events_q.lock().unwrap() = Some(q.clone());
        Ok(vec![event_record()])
    }

    fn probes(&self, q: &EventQuery) -> Result<Vec<ProbeRecord>, StoreError> {
        *self.probes_q.lock().unwrap() = Some(q.clone());
        Ok(vec![ProbeRecord {
            trigger: "web".into(),
            at_ms: 1000,
            duration_ms: 12,
            ok: true,
            value: Some(json!(3)),
            changed: true,
            error: None,
            output: Some("3".into()),
        }])
    }

    fn stats(&self, q: &StatsQuery) -> Result<Vec<Stats>, StoreError> {
        *self.stats_q.lock().unwrap() = Some(q.clone());
        Ok(vec![Stats {
            kind: StatsKind::Rule,
            key: "notify".into(),
            count: 10,
            failures: 1,
            p50_ms: 3,
            p95_ms: 7,
            max_ms: 9,
            mean_ms: 4,
            mean_queue_ms: 1,
        }])
    }

    fn samples(
        &self,
        since_ms: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<SampleRecord>, StoreError> {
        *self.samples_q.lock().unwrap() = Some((since_ms, limit));
        Ok(vec![SampleRecord {
            at_ms: 1000,
            cpu_user_ms: 1,
            cpu_sys_ms: 2,
            rss_bytes: 3,
            db_bytes: 4,
            open_fds: 5,
        }])
    }

    fn status(&self) -> Result<StoreStatus, StoreError> {
        Ok(StoreStatus::default())
    }

    fn latest_states(&self) -> Result<HashMap<String, TriggerState>, StoreError> {
        Ok(HashMap::new())
    }
}

pub struct App {
    pub router: Router,
    pub ctl: Arc<FakeControl>,
    pub hist: Arc<FakeHistory>,
    pub shutdown: StreamShutdown,
}

pub fn app_with(opts: ApiOptions, capacity: usize) -> App {
    let ctl = Arc::new(FakeControl::new(capacity));
    let hist = Arc::new(FakeHistory::default());
    let (router, shutdown) = fw_api::router_with_shutdown(ctl.clone(), hist.clone(), opts);
    App { router, ctl, hist, shutdown }
}

pub fn app() -> App {
    app_with(ApiOptions { port: PORT, allowed_hosts: vec![], token: None }, 64)
}

/// A request builder with an accepted Host header.
pub fn req(method: &str, uri: &str) -> http::request::Builder {
    Request::builder().method(method).uri(uri).header("host", HOST)
}

pub async fn send(router: &Router, req: Request<Body>) -> Response<Body> {
    router.clone().oneshot(req).await.unwrap()
}

pub async fn call(router: &Router, method: &str, uri: &str, body: &str) -> Response<Body> {
    send(router, req(method, uri).body(Body::from(body.to_string())).unwrap()).await
}

pub async fn text(resp: Response<Body>) -> String {
    let b = axum::body::to_bytes(resp.into_body(), 16 << 20).await.unwrap();
    String::from_utf8(b.to_vec()).unwrap()
}

pub async fn json_of(resp: Response<Body>) -> Value {
    let t = text(resp).await;
    serde_json::from_str(&t).unwrap_or_else(|e| panic!("not JSON ({e}): {t}"))
}

/// Incremental SSE reader over a response body.
pub struct SseReader {
    stream: axum::body::BodyDataStream,
    buf: String,
}

#[derive(Debug, Default)]
pub struct SseMsg {
    pub event: Option<String>,
    pub data: String,
}

impl SseReader {
    pub fn new(resp: Response<Body>) -> Self {
        SseReader { stream: resp.into_body().into_data_stream(), buf: String::new() }
    }

    /// Next message with data (comments and empty priming events are skipped); None at end.
    pub async fn next(&mut self) -> Option<SseMsg> {
        loop {
            while let Some(i) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..i + 2).collect();
                let mut msg = SseMsg::default();
                let mut data = Vec::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        msg.event = Some(v.trim().to_string());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                    }
                }
                msg.data = data.join("\n");
                if !msg.data.is_empty() {
                    return Some(msg);
                }
            }
            let chunk = tokio::time::timeout(Duration::from_secs(5), self.stream.next())
                .await
                .expect("timed out waiting for an SSE message")?
                .unwrap();
            self.buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
        }
    }
}
