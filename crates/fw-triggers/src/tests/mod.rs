//! Tests with a fake `Runner`, a fake `HistorySink` and a shiftable wall clock.
//!
//! The workspace's tokio has no `test-util` feature (no paused time), so these run in real time
//! with short intervals; clock jumps are simulated by shifting the wall clock.

mod apply;
mod emit;
mod file;
mod logic;
mod once;
mod stream;
mod time;
mod units;

use crate::clock::WallClock;
use crate::{ClockConfig, TriggerHost, TriggerSettings};
use async_trait::async_trait;
use fw_core::action::{ActionResult, ResolvedAction, Runner};
use fw_core::compiled::{CompiledAction, CompiledTrigger, Wake as WakeSource};
use fw_core::control::{ControlError, LiveEvent};
use fw_core::event::{Event, WakeKind};
use fw_core::history::{EventRecord, HistoryRecord, HistorySink, ProbeRecord};
use fw_core::spec::{FileWatchMode, Missed, TriggerSpec};
use fw_core::state::StateStore;
use fw_expr::{Program, Template};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

pub(crate) fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A temp folder for a file test, and the folder in it to watch (resolved, as watches report
/// paths), made so that no watch reports its creation. FSEvents numbers a change a moment after
/// it is made, so a watch started right after a folder was made usually reports the folder's
/// creation. So this returns once FSEvents has numbered it: it watches the temp folder, writes
/// a file there (beside the folder to watch, so watches of that folder never see it) and waits
/// for the file's report, as FSEvents numbers changes in the order they are made. inotify and
/// polling never report changes made before a watch started.
pub(crate) fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let root = parent.join("root");
    std::fs::create_dir(&root).unwrap();
    #[cfg(target_os = "macos")]
    {
        use fw_watch::{RecursiveMode, Report};
        let (tx, rx) = std::sync::mpsc::channel();
        let _watch = fw_watch::watch(&parent, RecursiveMode::NonRecursive, move |r| {
            let _ = tx.send(r);
        })
        .unwrap();
        let marker = parent.join("numbered");
        std::fs::write(&marker, "").unwrap();
        loop {
            let report = rx.recv_timeout(Duration::from_secs(5)).expect("the marker's report");
            if let Report::Event(e) = report
                && e.paths.contains(&marker)
            {
                break;
            }
        }
    }
    (dir, root)
}

/// Real time plus a test-controlled offset, or a time it stands still at.
#[derive(Default)]
pub(crate) struct TestClock {
    offset: AtomicI64,
    frozen: Mutex<Option<i64>>,
}

impl TestClock {
    pub fn shift(&self, ms: i64) {
        self.offset.fetch_add(ms, Ordering::SeqCst);
    }

    /// Stops the clock at its current time, so separate readings agree; returns that time.
    pub fn freeze(&self) -> i64 {
        let now = self.now_ms();
        *self.frozen.lock() = Some(now);
        now
    }
}

impl WallClock for TestClock {
    fn now_ms(&self) -> i64 {
        match *self.frozen.lock() {
            Some(at) => at,
            None => fw_core::util::now_ms() + self.offset.load(Ordering::SeqCst),
        }
    }
}

#[derive(Default)]
pub(crate) struct MemSink(Mutex<Vec<HistoryRecord>>);

impl HistorySink for MemSink {
    fn record(&self, rec: HistoryRecord) {
        self.0.lock().push(rec);
    }
}

impl MemSink {
    pub fn probes(&self) -> Vec<ProbeRecord> {
        self.0
            .lock()
            .iter()
            .filter_map(|r| match r {
                HistoryRecord::Probe(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn events(&self) -> Vec<EventRecord> {
        self.0
            .lock()
            .iter()
            .filter_map(|r| match r {
                HistoryRecord::Event(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }
}

/// Exec probes answer with their second argument: `fail` fails, anything else is the output
/// (parsed as JSON when it is JSON).
#[derive(Default)]
pub(crate) struct FakeRunner {
    pub calls: Mutex<Vec<ResolvedAction>>,
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, action: ResolvedAction) -> ActionResult {
        self.calls.lock().push(action.clone());
        let arg = match &action {
            ResolvedAction::Exec(e) => e.argv.get(1).cloned().unwrap_or_default(),
            _ => String::new(),
        };
        if arg == "fail" {
            return ActionResult {
                ok: false,
                exit: Some(1),
                out: "partial".into(),
                err: "boom".into(),
                duration_ms: 3,
                ..Default::default()
            };
        }
        ActionResult {
            ok: true,
            exit: Some(0),
            json: serde_json::from_str(&arg).ok(),
            out: format!("{arg}\n"),
            duration_ms: 2,
            ..Default::default()
        }
    }
}

pub(crate) struct H {
    pub host: Arc<TriggerHost>,
    pub events: mpsc::Receiver<Event>,
    pub sink: Arc<MemSink>,
    pub state: StateStore,
    pub runner: Arc<FakeRunner>,
    pub clock: Arc<TestClock>,
    pub live: broadcast::Receiver<LiveEvent>,
}

pub(crate) fn native() -> TriggerSettings {
    TriggerSettings {
        file_watch: FileWatchMode::Native,
        file_poll_interval: ms(100),
        command_path: std::env::var_os("PATH").unwrap_or_default(),
        command_cwd: std::env::temp_dir(),
    }
}

/// Clock checks every 50 ms instead of every minute.
pub(crate) fn harness_with(settings: TriggerSettings, state: StateStore) -> H {
    let (live_tx, live) = broadcast::channel(fw_core::LIVE_CAPACITY);
    let (tx, events) = mpsc::channel(100);
    let sink = Arc::new(MemSink::default());
    let runner = Arc::new(FakeRunner::default());
    let clock = Arc::new(TestClock::default());
    let host = TriggerHost::with_clock(
        Arc::clone(&runner) as Arc<dyn Runner>,
        Arc::clone(&sink) as Arc<dyn HistorySink>,
        state.clone(),
        live_tx,
        tx,
        settings,
        ClockConfig { clock: Arc::clone(&clock) as Arc<dyn WallClock>, check_every: ms(50) },
    );
    H { host, events, sink, state, runner, clock, live }
}

pub(crate) fn harness() -> H {
    harness_with(native(), StateStore::default())
}

impl H {
    pub async fn event(&mut self, within: Duration) -> Option<Event> {
        tokio::time::timeout(within, self.events.recv()).await.ok().flatten()
    }

    /// All events arriving within `window`.
    pub async fn events_for(&mut self, window: Duration) -> Vec<Event> {
        let end = tokio::time::Instant::now() + window;
        let mut out = Vec::new();
        while let Ok(Some(e)) = tokio::time::timeout_at(end, self.events.recv()).await {
            out.push(e);
        }
        out
    }

    pub fn status_of(&self, name: &str) -> fw_core::control::TriggerStatus {
        self.host.status().into_iter().find(|s| s.name == name).expect("trigger in status")
    }
}

pub(crate) fn trig(name: &str, wake: WakeSource) -> CompiledTrigger {
    CompiledTrigger {
        name: name.into(),
        hash: "h1".into(),
        spec: TriggerSpec::default(),
        enabled: true,
        wake,
        gate: None,
        probe: None,
        value: None,
        settle: None,
        once: false,
        missed: Missed::Once,
        tz: chrono_tz::UTC,
        page_key_file: None,
    }
}

pub(crate) fn tpl(s: &str) -> Template {
    Template::parse(s).expect("template")
}

pub(crate) fn prog(s: &str) -> Program {
    Program::compile(s).expect("program")
}

/// An exec probe whose fake result is the rendered `arg`.
pub(crate) fn probe(arg: &str) -> CompiledAction {
    CompiledAction::Exec {
        argv: vec![tpl("probe"), tpl(arg)],
        script: None,
        stdin: None,
        env: vec![],
        cwd: None,
        timeout: ms(5000),
    }
}

pub(crate) fn stream(script: &str) -> WakeSource {
    WakeSource::Stream { argv: vec!["sh".into(), "-c".into(), script.into()], restart: ms(100) }
}

pub(crate) fn alive(pid: i32) -> bool {
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

pub(crate) async fn wait_dead(pid: i32) -> bool {
    for _ in 0..100 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(ms(30)).await;
    }
    false
}
