//! One trigger's task: wakes → `if` → probe → value → change/settle → event (SPEC.md §4.2.1).

use crate::TriggerSettings;
use crate::clock::{Signals, WallClock};
use crate::file::FileSource;
use crate::schedule::{Schedule, TimeSource};
use crate::stream::StreamSource;
use fw_core::LiveTx;
use fw_core::action::{ActionResult, Runner};
use fw_core::compiled::{CompiledAction, CompiledTrigger, Wake as WakeSource};
use fw_core::control::{EmitResult, LiveEvent};
use fw_core::event::{Event, Wake, WakeKind};
use fw_core::expr::Ctx;
use fw_core::history::{EventRecord, HistoryRecord, HistorySink, ProbeRecord};
use fw_core::state::StateStore;
use fw_core::util::{format_duration, new_id};
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Everything the trigger tasks share.
pub(crate) struct Shared {
    pub runner: Arc<dyn Runner>,
    pub sink: Arc<dyn HistorySink>,
    pub state: StateStore,
    pub live: LiveTx,
    pub events: mpsc::Sender<Event>,
    /// Events of `once` triggers, which go here instead of `events` (`take_once_events`).
    pub once: mpsc::UnboundedSender<Event>,
    pub settings: TriggerSettings,
    pub clock: Arc<dyn WallClock>,
    pub signals: Arc<Signals>,
}

/// Status a task publishes for `TriggerHost::status`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Cell {
    pub next_ms: Option<i64>,
    pub last_wake_ms: Option<i64>,
    /// From the wake source (watcher, stream process, schedule); cleared when it recovers.
    pub source_error: Option<String>,
    /// From the last wake (`if`, probe, `value`); cleared by the next good wake.
    pub wake_error: Option<String>,
    /// A `once` trigger fired: its task has ended, and it stays off until this version is
    /// replaced (the service writes `enabled: false`) or it is re-armed.
    pub spent: bool,
}

impl Cell {
    pub fn error(&self) -> Option<String> {
        match (&self.source_error, &self.wake_error) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (a, b) => a.clone().or_else(|| b.clone()),
        }
    }
}

pub(crate) type CellRef = Arc<Mutex<Cell>>;

pub(crate) enum Cmd {
    /// An emit: `manual` from the API, `rule` from a rule (`depth` is `Event::depth`).
    Emit { payload: Value, kind: WakeKind, depth: u32, reply: oneshot::Sender<EmitResult> },
}

enum Source {
    Time(TimeSource),
    File(FileSource),
    Stream(StreamSource),
    Manual,
}

impl Source {
    async fn start(trig: &CompiledTrigger, shared: &Shared, cell: &CellRef) -> Source {
        let clock = Arc::clone(&shared.clock);
        let time = |sched| {
            Source::Time(TimeSource::new(
                sched,
                trig.missed,
                &shared.signals,
                Arc::clone(&clock),
                Arc::clone(cell),
            ))
        };
        match &trig.wake {
            WakeSource::Every(d) => time(Ok(Schedule::every(*d, clock.now_ms()))),
            WakeSource::Cron(c) => time(Schedule::cron(c, trig.tz)),
            WakeSource::At(ms) => time(Ok(Schedule::At(*ms))),
            WakeSource::File { paths, poll } => Source::File(
                FileSource::start(
                    paths.clone(),
                    *poll,
                    &shared.settings,
                    &shared.signals,
                    Arc::clone(&clock),
                    Arc::clone(cell),
                )
                .await,
            ),
            WakeSource::Stream { argv, restart } => Source::Stream(StreamSource::new(
                argv.clone(),
                *restart,
                &shared.settings,
                clock,
                Arc::clone(cell),
            )),
            WakeSource::Manual => Source::Manual,
        }
    }

    async fn next(&mut self) -> Wake {
        match self {
            Source::Time(s) => s.next().await,
            Source::File(s) => s.next().await,
            Source::Stream(s) => s.next().await,
            Source::Manual => std::future::pending().await,
        }
    }
}

/// A wake (or value) waiting out `settle`.
struct Pending {
    deadline: Instant,
    kind: WakeKind,
    data: Value,
    depth: u32,
    /// Wakes merged (no-value triggers).
    count: u64,
    /// The new value being held (value triggers).
    value: Option<Value>,
}

struct Task {
    trig: Arc<CompiledTrigger>,
    shared: Arc<Shared>,
    cell: CellRef,
    cmds: mpsc::Receiver<Cmd>,
    pending: Option<Pending>,
    /// Whether any expression or probe template can read `state` (building it copies every
    /// trigger's state, once per change).
    uses_state: bool,
}

fn outcome(event_id: Option<i64>, note: impl Into<String>) -> EmitResult {
    EmitResult { fired: event_id.is_some(), event_id, note: Some(note.into()), runs: None }
}

fn json_mentions(v: &Value, word: &str) -> bool {
    match v {
        Value::String(s) => s.contains(word),
        Value::Array(a) => a.iter().any(|v| json_mentions(v, word)),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains(word) || json_mentions(v, word)),
        _ => false,
    }
}

/// Conservative: false only when no source text contains `state` at all.
pub(crate) fn uses_state(t: &CompiledTrigger) -> bool {
    const W: &str = "state";
    let progs = t.gate.iter().chain(t.value.iter()).any(|p| p.source().contains(W));
    let probe = match &t.probe {
        None => false,
        Some(CompiledAction::Exec { argv, stdin, env, cwd, .. }) => argv
            .iter()
            .chain(stdin)
            .chain(env.iter().map(|(_, t)| t))
            .chain(cwd)
            .any(|t| t.source().contains(W)),
        Some(CompiledAction::Http { url, headers, body, json, .. }) => {
            std::iter::once(url)
                .chain(headers.iter().map(|(_, t)| t))
                .chain(body)
                .any(|t| t.source().contains(W))
                || json.as_ref().is_some_and(|j| json_mentions(j.source(), W))
        }
        Some(CompiledAction::Mcp { args, .. }) => json_mentions(args.source(), W),
        Some(CompiledAction::Switch { .. } | CompiledAction::Emit { .. }) => false,
    };
    progs || probe
}

/// Stored probe output: stdout, then stderr when there is any.
fn output_text(r: &ActionResult) -> String {
    match (r.out.is_empty(), r.err.is_empty()) {
        (_, true) => r.out.clone(),
        (true, false) => r.err.clone(),
        (false, false) => format!("{}\n{}", r.out, r.err),
    }
}

fn failure_text(r: &ActionResult) -> String {
    if let Some(e) = &r.error {
        return e.clone();
    }
    match (r.exit, r.status) {
        (Some(c), _) => format!("exit code {c}"),
        (None, Some(s)) => format!("HTTP status {s}"),
        _ => "failed".into(),
    }
}

pub(crate) async fn run(
    trig: Arc<CompiledTrigger>,
    shared: Arc<Shared>,
    cell: CellRef,
    cmds: mpsc::Receiver<Cmd>,
    previous: Option<JoinHandle<()>>,
) {
    // A changed trigger starts only after its old version stopped (no overlapping streams).
    if let Some(prev) = previous {
        let _ = prev.await;
    }
    let mut source = Source::start(&trig, &shared, &cell).await;
    let uses_state = uses_state(&trig);
    let mut task = Task { trig, shared, cell, cmds, pending: None, uses_state };
    loop {
        let deadline = task.pending.as_ref().map(|p| p.deadline);
        tokio::select! {
            biased;
            cmd = task.cmds.recv() => match cmd {
                Some(Cmd::Emit { payload, kind, depth, reply }) => {
                    let at_ms = task.shared.clock.now_ms();
                    let wake = Wake { kind, at_ms, data: payload, depth };
                    let res = task.process(wake).await;
                    let _ = reply.send(res);
                }
                None => return,
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                task.fire_pending().await;
            }
            wake = source.next() => {
                task.process(wake).await;
            }
        }
        if task.cell.lock().spent {
            // Fired once: stop here (dropping the source stops a stream or file watcher).
            return;
        }
    }
}

impl Task {
    fn name(&self) -> &str {
        &self.trig.name
    }

    /// Run `f` on the expression context: `wake`, `probe` (when given), `state` (when used),
    /// `now`, `now_ms`, `tz`, borrowed rather than copied.
    fn with_ctx<R>(&self, wake: &Value, probe: Option<&Value>, f: impl FnOnce(Ctx<'_>) -> R) -> R {
        let state = self.uses_state.then(|| self.shared.state.ctx());
        let now = self.shared.clock.now_ms();
        let (secs, millis, zone) =
            (Value::from(now.div_euclid(1000)), Value::from(now), Value::from(self.trig.tz.name()));
        let mut vars = vec![("wake", wake), ("now", &secs), ("now_ms", &millis), ("tz", &zone)];
        vars.extend(probe.map(|p| ("probe", p)));
        vars.extend(state.as_deref().map(|s| ("state", s)));
        f(Ctx::Vars(&vars))
    }

    fn set_wake_error(&self, e: Option<String>) {
        self.cell.lock().wake_error = e;
    }

    async fn process(&mut self, wake: Wake) -> EmitResult {
        self.cell.lock().last_wake_ms = Some(wake.at_ms);
        let wake_ctx = wake.to_ctx();
        if let Some(gate) = &self.trig.gate {
            match self.with_ctx(&wake_ctx, None, |c| gate.eval_bool(c)) {
                Ok(true) => {}
                Ok(false) => {
                    self.set_wake_error(None);
                    return outcome(None, "not fired: `if` is false");
                }
                Err(e) => {
                    let msg = format!("if: {e}");
                    tracing::warn!(trigger = self.name(), "{msg}");
                    self.set_wake_error(Some(msg.clone()));
                    return outcome(None, format!("not fired: {msg}"));
                }
            }
        }
        if self.trig.has_value() {
            self.value_wake(wake, wake_ctx).await
        } else {
            self.plain_wake(wake).await
        }
    }

    /// No probe and no value: every wake fires, debounced by `settle`.
    async fn plain_wake(&mut self, wake: Wake) -> EmitResult {
        self.set_wake_error(None);
        let Some(settle) = self.trig.settle else {
            let id = self.fire(None, wake.kind, wake.data, wake.depth).await;
            return outcome(Some(id), "fired");
        };
        let deadline = Instant::now() + settle;
        let count = match &mut self.pending {
            Some(p) => {
                (p.deadline, p.kind, p.data, p.count) =
                    (deadline, wake.kind, wake.data, p.count + 1);
                p.depth = p.depth.max(wake.depth);
                p.count
            }
            None => {
                self.pending = Some(Pending {
                    deadline,
                    kind: wake.kind,
                    data: wake.data,
                    depth: wake.depth,
                    count: 1,
                    value: None,
                });
                1
            }
        };
        outcome(
            None,
            format!(
                "settling: fires once no new wake arrives for {} ({count} merged so far)",
                format_duration(settle)
            ),
        )
    }

    fn record_probe(&self, rec: ProbeRecord) {
        fw_core::send_live(&self.shared.live, || LiveEvent::probe(&rec));
        self.shared.sink.record(HistoryRecord::Probe(rec));
    }

    fn probe_failed(
        &self,
        at_ms: i64,
        duration_ms: u64,
        error: String,
        output: Option<String>,
    ) -> EmitResult {
        self.record_probe(ProbeRecord {
            trigger: self.trig.name.clone(),
            at_ms,
            duration_ms,
            ok: false,
            value: None,
            changed: false,
            error: Some(error.clone()),
            output,
        });
        tracing::debug!(trigger = self.name(), "probe failed: {error}");
        let msg = format!("probe failed: {error}");
        self.set_wake_error(Some(msg.clone()));
        outcome(None, format!("not fired: {msg}"))
    }

    /// Probe and/or value: fire when the value changes (after `settle`).
    async fn value_wake(&mut self, wake: Wake, wake_ctx: Value) -> EmitResult {
        let at_ms = self.shared.clock.now_ms();
        let result = match &self.trig.probe {
            None => None,
            Some(probe) => Some(match self.with_ctx(&wake_ctx, None, |c| probe.render(c)) {
                Ok(action) => self.shared.runner.run(action).await,
                Err(e) => ActionResult::failed(format!("probe template: {e}")),
            }),
        };
        let duration_ms = result.as_ref().map_or(0, |r| r.duration_ms);
        if let Some(r) = &result
            && !r.ok
        {
            return self.probe_failed(at_ms, duration_ms, failure_text(r), Some(output_text(r)));
        }
        let value = match (&self.trig.value, &result) {
            (Some(prog), _) => {
                let probe = result.as_ref().map(|r| r.to_ctx(false));
                match self.with_ctx(&wake_ctx, probe.as_ref(), |c| prog.eval(c)) {
                    Ok(v) => v,
                    Err(e) => {
                        let output = result.as_ref().map(output_text);
                        return self.probe_failed(
                            at_ms,
                            duration_ms,
                            format!("value: {e}"),
                            output,
                        );
                    }
                }
            }
            (None, Some(r)) => {
                r.json.clone().unwrap_or_else(|| Value::String(r.out.trim().to_string()))
            }
            (None, None) => unreachable!("has_value() without probe or value"),
        };

        let current = self.shared.state.get(self.name()).and_then(|s| s.value);
        let changed = current.as_ref() != Some(&value);
        self.record_probe(ProbeRecord {
            trigger: self.trig.name.clone(),
            at_ms,
            duration_ms,
            ok: true,
            value: Some(value.clone()),
            changed,
            error: None,
            output: result.as_ref().filter(|_| changed).map(output_text),
        });
        self.set_wake_error(None);

        if current.is_none() {
            let now = self.shared.clock.now_ms();
            self.shared.state.update(self.name(), |s| {
                s.value = Some(value);
                s.at_ms = now;
            });
            self.pending = None;
            return outcome(None, "baseline: first value stored, not fired; fires when it changes");
        }
        if !changed {
            return match self.pending.take() {
                Some(_) => outcome(None, "not fired: the value changed back before settling"),
                None => outcome(None, "not fired: value unchanged"),
            };
        }
        let Some(settle) = self.trig.settle else {
            let id = self.fire(Some(value), wake.kind, wake.data, wake.depth).await;
            return outcome(Some(id), "fired: value changed");
        };
        match &mut self.pending {
            Some(p) if p.value.as_ref() == Some(&value) => {
                (p.kind, p.data) = (wake.kind, wake.data);
                p.depth = p.depth.max(wake.depth);
                let left = p.deadline.saturating_duration_since(Instant::now());
                outcome(
                    None,
                    format!(
                        "settling: fires in {} if the value stays unchanged",
                        format_duration(left)
                    ),
                )
            }
            _ => {
                self.pending = Some(Pending {
                    deadline: Instant::now() + settle,
                    kind: wake.kind,
                    data: wake.data,
                    depth: wake.depth,
                    count: 1,
                    value: Some(value),
                });
                outcome(
                    None,
                    format!(
                        "settling: fires if the value stays unchanged for {}",
                        format_duration(settle)
                    ),
                )
            }
        }
    }

    async fn fire_pending(&mut self) {
        let Some(p) = self.pending.take() else { return };
        let data = match (p.value.is_none(), p.data) {
            (true, Value::Object(mut m)) => {
                m.insert("count".into(), Value::from(p.count));
                Value::Object(m)
            }
            (_, d) => d,
        };
        self.fire(p.value, p.kind, data, p.depth).await;
    }

    /// Update state, record, publish, deliver. `value` is None for triggers without a value.
    async fn fire(&mut self, value: Option<Value>, kind: WakeKind, data: Value, depth: u32) -> i64 {
        let at_ms = self.shared.clock.now_ms();
        let id = new_id();
        let prev = self.shared.state.update(&self.trig.name, |s| {
            s.at_ms = at_ms;
            s.fired_ms = Some(at_ms);
            let v = value.clone()?;
            s.prev = s.value.replace(v);
            s.prev.clone()
        });
        let trigger = self.trig.name.clone();
        let event = Event { id, trigger, at_ms, kind, value, prev, data, depth };
        let rec = EventRecord::from(&event);
        fw_core::send_live(&self.shared.live, || LiveEvent::fired(&rec));
        self.shared.sink.record(HistoryRecord::Event(rec));
        tracing::debug!(trigger = self.name(), event_id = id, "fired");
        if self.trig.once {
            {
                let mut cell = self.cell.lock();
                cell.spent = true;
                cell.next_ms = None;
            }
            let _ = self.shared.once.send(event);
        } else {
            let _ = self.shared.events.send(event).await;
        }
        id
    }
}
