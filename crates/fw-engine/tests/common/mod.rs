//! Fakes of the `fw-core` traits and builders for compiled rules.
#![allow(dead_code)] // each test crate uses a different subset

use async_trait::async_trait;
use fw_core::LIVE_CAPACITY;
use fw_core::LiveTx;
use fw_core::action::{ActionResult, ExecSpec, ResolvedAction, Runner};
use fw_core::compiled::{CompiledAction, CompiledRule, CompiledStep, Retry, StepKind};
use fw_core::control::LiveEvent;
use fw_core::event::{Event, WakeKind};
use fw_core::expr::{Program, Template};
use fw_core::history::{
    HistoryRecord, HistorySink, RunEndRecord, RunStartRecord, RunSummary, StepRecord,
};
use fw_core::spec::{OnError, OneOrMany, Overlap, RuleSpec};
use fw_core::state::StateStore;
use fw_core::util::{new_id, now_ms};
use fw_engine::Engine;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, broadcast};

/// Scripted actions. Exec `argv[0]` picks the behaviour:
/// `ok [text…]`, `fail`, `sleep <ms>`, `hold` (until `release`), `hang` (forever),
/// `flaky <key> <n>` (fails the first n calls per key), `json <text>`.
/// Http returns 200 with the URL as body; mcp echoes its args as JSON.
pub struct FakeRunner {
    pub calls: Mutex<Vec<(Instant, ResolvedAction)>>,
    active: AtomicUsize,
    pub max_active: AtomicUsize,
    /// Futures dropped before they finished (cancelled actions).
    pub cancelled: AtomicUsize,
    flaky: Mutex<HashMap<String, u32>>,
    hold: Semaphore,
}

impl Default for FakeRunner {
    fn default() -> Self {
        FakeRunner {
            calls: Mutex::default(),
            active: AtomicUsize::default(),
            max_active: AtomicUsize::default(),
            cancelled: AtomicUsize::default(),
            flaky: Mutex::default(),
            hold: Semaphore::new(0),
        }
    }
}

impl FakeRunner {
    pub fn release(&self, n: usize) {
        self.hold.add_permits(n);
    }

    pub fn exec_calls(&self) -> Vec<ExecSpec> {
        self.calls
            .lock()
            .iter()
            .filter_map(|(_, a)| match a {
                ResolvedAction::Exec(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn argv(&self) -> Vec<Vec<String>> {
        self.exec_calls().into_iter().map(|e| e.argv).collect()
    }

    async fn behave(&self, action: &ResolvedAction) -> ActionResult {
        let ok = |out: String| ActionResult { ok: true, exit: Some(0), out, ..Default::default() };
        let fail =
            || ActionResult { ok: false, exit: Some(1), err: "boom".into(), ..Default::default() };
        match action {
            ResolvedAction::Exec(spec) => {
                let args: Vec<&str> = spec.argv.iter().map(String::as_str).collect();
                match args.as_slice() {
                    ["ok", rest @ ..] => ok(rest.join(" ")),
                    ["fail", ..] => fail(),
                    ["sleep", ms, ..] => {
                        tokio::time::sleep(Duration::from_millis(ms.parse().unwrap())).await;
                        ok("slept".into())
                    }
                    ["hold", ..] => {
                        self.hold.acquire().await.unwrap().forget();
                        ok("released".into())
                    }
                    ["hang", ..] => std::future::pending().await,
                    ["flaky", key, n] => {
                        let calls = {
                            let mut flaky = self.flaky.lock();
                            let c = flaky.entry(key.to_string()).or_insert(0);
                            *c += 1;
                            *c
                        };
                        if calls <= n.parse().unwrap() {
                            fail()
                        } else {
                            ok(format!("call {calls}"))
                        }
                    }
                    ["json", text] => ActionResult {
                        json: serde_json::from_str(text).ok(),
                        ..ok(text.to_string())
                    },
                    _ => ok(String::new()),
                }
            }
            ResolvedAction::Http(spec) => ActionResult {
                ok: true,
                status: Some(200),
                out: spec.url.clone(),
                ..Default::default()
            },
            ResolvedAction::Mcp(spec) => ActionResult {
                ok: true,
                out: spec.args.to_string(),
                json: Some(spec.args.clone()),
                ..Default::default()
            },
            ResolvedAction::Enable(s) | ResolvedAction::Disable(s) => {
                ok(format!("{} {}", action.kind(), s.triggers.join(",")))
            }
            ResolvedAction::Emit(s) => ActionResult {
                json: Some(s.data.clone()),
                ..ok(format!("emit {} depth {}", s.trigger, s.depth))
            },
        }
    }
}

struct Track<'a> {
    runner: &'a FakeRunner,
    done: bool,
}

impl Drop for Track<'_> {
    fn drop(&mut self) {
        self.runner.active.fetch_sub(1, SeqCst);
        if !self.done {
            self.runner.cancelled.fetch_add(1, SeqCst);
        }
    }
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, action: ResolvedAction) -> ActionResult {
        self.calls.lock().push((Instant::now(), action.clone()));
        let n = self.active.fetch_add(1, SeqCst) + 1;
        self.max_active.fetch_max(n, SeqCst);
        let mut track = Track { runner: self, done: false };
        let (started_ms, t0) = (now_ms(), Instant::now());
        let mut result = self.behave(&action).await;
        result.started_ms = started_ms;
        result.duration_ms = t0.elapsed().as_millis() as u64;
        track.done = true;
        result
    }
}

#[derive(Default)]
pub struct FakeSink {
    pub records: Mutex<Vec<HistoryRecord>>,
}

impl HistorySink for FakeSink {
    fn record(&self, rec: HistoryRecord) {
        self.records.lock().push(rec);
    }
}

impl FakeSink {
    pub fn starts(&self) -> Vec<RunStartRecord> {
        self.records
            .lock()
            .iter()
            .filter_map(|r| match r {
                HistoryRecord::RunStart(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn ends(&self) -> Vec<RunEndRecord> {
        self.records
            .lock()
            .iter()
            .filter_map(|r| match r {
                HistoryRecord::RunEnd(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn steps(&self, run_id: i64) -> Vec<StepRecord> {
        self.records
            .lock()
            .iter()
            .filter_map(|r| match r {
                HistoryRecord::Step(s) if s.run_id == run_id => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
}

pub struct Harness {
    pub engine: Arc<Engine>,
    pub runner: Arc<FakeRunner>,
    pub sink: Arc<FakeSink>,
    pub state: StateStore,
    pub live: LiveTx,
    pub rx: broadcast::Receiver<LiveEvent>,
}

pub fn harness(rules: Vec<CompiledRule>) -> Harness {
    let runner = Arc::new(FakeRunner::default());
    let sink = Arc::new(FakeSink::default());
    let state = StateStore::default();
    let (live, rx) = broadcast::channel(LIVE_CAPACITY);
    let engine = Engine::new(runner.clone(), sink.clone(), state.clone(), live.clone());
    engine.apply(rules.into_iter().map(Arc::new).collect());
    Harness { engine, runner, sink, state, live, rx }
}

impl Harness {
    /// Dispatch an event to `trigger` with `data`; returns the event.
    pub async fn fire(&self, trigger: &str, data: Value) -> Event {
        let e = event(trigger, data);
        self.engine.dispatch(e.clone()).await;
        e
    }

    /// Wait for the next `n` finished runs (live `run_finished`), at most 5 s.
    pub async fn finished(&mut self, n: usize) -> Vec<RunSummary> {
        let mut out = Vec::new();
        let rx = &mut self.rx;
        tokio::time::timeout(Duration::from_secs(5), async {
            while out.len() < n {
                match rx.recv().await {
                    Ok(LiveEvent::RunFinished { run }) => out.push(run),
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {n} finished runs; got {out:?}"));
        out
    }

    pub fn rule_status(&self, name: &str) -> fw_core::control::RuleStatus {
        self.engine.status().into_iter().find(|s| s.name == name).expect("rule in status")
    }
}

pub fn event(trigger: &str, data: Value) -> Event {
    Event {
        id: new_id(),
        trigger: trigger.into(),
        at_ms: now_ms(),
        kind: WakeKind::Manual,
        value: None,
        prev: None,
        data,
        depth: 0,
    }
}

pub fn rule(name: &str, on: &[&str], steps: Vec<CompiledStep>) -> CompiledRule {
    let on: Vec<String> = on.iter().map(|s| s.to_string()).collect();
    CompiledRule {
        name: name.into(),
        hash: format!("hash-{name}"),
        spec: RuleSpec {
            description: None,
            enabled: None,
            on: OneOrMany::Many(on.clone()),
            if_: None,
            cooldown: None,
            concurrency: None,
            overlap: None,
            timeout: None,
            steps: Vec::new(),
            templates: Default::default(),
        },
        enabled: true,
        on,
        gate: None,
        cooldown: None,
        concurrency: 1,
        overlap: Overlap::Queue,
        timeout: None,
        steps,
        tz: chrono_tz::UTC,
    }
}

pub fn gate(src: &str) -> Option<Program> {
    Some(Program::compile(src).unwrap())
}

fn tpl(s: &str) -> Template {
    Template::parse(s).unwrap()
}

pub fn step(id: &str, action: CompiledAction) -> CompiledStep {
    CompiledStep {
        id: id.into(),
        gate: None,
        kind: StepKind::Action(action),
        retry: Retry::default(),
        on_error: OnError::Stop,
    }
}

pub fn exec_action(argv: &[&str]) -> CompiledAction {
    CompiledAction::Exec {
        argv: argv.iter().map(|a| tpl(a)).collect(),
        script: None,
        stdin: None,
        env: Vec::new(),
        cwd: None,
        timeout: Duration::from_secs(600),
    }
}

pub fn exec(id: &str, argv: &[&str]) -> CompiledStep {
    step(id, exec_action(argv))
}

pub fn http(id: &str, url: &str) -> CompiledStep {
    step(
        id,
        CompiledAction::Http {
            method: "GET".into(),
            url: tpl(url),
            headers: Vec::new(),
            body: None,
            json: None,
            conditional: false,
            timeout: Duration::from_secs(60),
        },
    )
}

pub fn group(id: &str, children: Vec<CompiledStep>) -> CompiledStep {
    CompiledStep {
        id: id.into(),
        gate: None,
        kind: StepKind::Parallel(children),
        retry: Retry::default(),
        on_error: OnError::Stop,
    }
}

pub fn gated(step: CompiledStep, src: &str) -> CompiledStep {
    CompiledStep { gate: gate(src), ..step }
}

pub fn continue_on_error(step: CompiledStep) -> CompiledStep {
    CompiledStep { on_error: OnError::Continue, ..step }
}
