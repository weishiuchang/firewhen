//! Trigger runtime: wake sources, probes, values, settle, emit (SPEC.md §4.2).
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.
//!
//! One tokio task per enabled trigger, plus one shared clock watcher that checks once a minute,
//! only while a time trigger waits or a file trigger's path is missing (SPEC.md §4.2.2). Each task owns its wake source (timer, file watcher, stream process) and
//! handles its wakes and emits one at a time, so a trigger's value and settle state never race.

mod clock;
mod file;
mod schedule;
mod stream;
mod task;

#[cfg(test)]
mod tests;

use clock::{Signals, SystemClock, WallClock};
use fw_core::LiveTx;
use fw_core::action::Runner;
use fw_core::compiled::CompiledTrigger;
use fw_core::control::{ControlError, EmitResult, TriggerStatus};
use fw_core::event::{Event, WakeKind};
use fw_core::history::HistorySink;
use fw_core::spec::FileWatchMode;
use fw_core::state::StateStore;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use task::{Cell, CellRef, Cmd, Shared};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct TriggerSettings {
    pub file_watch: FileWatchMode,
    pub file_poll_interval: Duration,
    /// Stream commands run as exec steps do: with this `PATH` (`bin/` first,
    /// [`fw_core::util::command_path`]) and in this directory (the config directory).
    pub command_path: std::ffi::OsString,
    pub command_cwd: std::path::PathBuf,
}

/// Emits queued per trigger before `emit` waits.
const CMD_QUEUE: usize = 32;

struct Run {
    cmds: mpsc::Sender<Cmd>,
    task: JoinHandle<()>,
}

struct Entry {
    trig: Arc<CompiledTrigger>,
    cell: CellRef,
    /// None while disabled.
    run: Option<Run>,
}

/// Runs the enabled triggers.
pub struct TriggerHost {
    shared: Arc<Shared>,
    rt: tokio::runtime::Handle,
    entries: Mutex<HashMap<String, Entry>>,
    clock_task: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    once_events: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
}

/// Wall-clock source and clock-check interval (tests shorten and shift them).
pub(crate) struct ClockConfig {
    pub clock: Arc<dyn WallClock>,
    pub check_every: Duration,
}

/// Same version: unchanged file and time zone (`tz` can change through settings alone).
/// fw-config hands out the same `Arc` for an unchanged object and a new one whenever it
/// recompiled it (file or time zone changed), so identity is the version.
fn same_version(a: &Arc<CompiledTrigger>, b: &Arc<CompiledTrigger>) -> bool {
    Arc::ptr_eq(a, b)
}

impl TriggerHost {
    /// Must be called inside a tokio runtime. Fired events are sent to `events`.
    pub fn new(
        runner: Arc<dyn Runner>,
        sink: Arc<dyn HistorySink>,
        state: StateStore,
        live: LiveTx,
        events: mpsc::Sender<Event>,
        settings: TriggerSettings,
    ) -> Arc<Self> {
        let clock =
            ClockConfig { clock: Arc::new(SystemClock), check_every: clock::CHECK_INTERVAL };
        Self::with_clock(runner, sink, state, live, events, settings, clock)
    }

    pub(crate) fn with_clock(
        runner: Arc<dyn Runner>,
        sink: Arc<dyn HistorySink>,
        state: StateStore,
        live: LiveTx,
        events: mpsc::Sender<Event>,
        settings: TriggerSettings,
        clock: ClockConfig,
    ) -> Arc<Self> {
        let rt = tokio::runtime::Handle::current();
        let signals = Signals::new();
        let clock_task = rt.spawn(clock::watch_clock(
            Arc::clone(&clock.clock),
            clock.check_every,
            Arc::clone(&signals),
        ));
        let (once, once_events) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            runner,
            sink,
            state,
            live,
            events,
            once,
            settings,
            clock: clock.clock,
            signals,
        });
        Arc::new(TriggerHost {
            shared,
            rt,
            entries: Mutex::new(HashMap::new()),
            clock_task: Mutex::new(Some(clock_task)),
            closed: AtomicBool::new(false),
            once_events: Mutex::new(Some(once_events)),
        })
    }

    /// The events of `once` triggers (SPEC.md §4.2.4), which are not sent to `events`: the
    /// receiver turns each trigger off in its file and then passes the event on, so no rule runs
    /// before the trigger is off. Returns `None` after the first call.
    pub fn take_once_events(&self) -> Option<mpsc::UnboundedReceiver<Event>> {
        self.once_events.lock().take()
    }

    /// Start a `once` trigger that fired again, when its current version is enabled (its file
    /// already said `enabled: true`, so enabling it changed no file). Returns whether it did.
    pub fn rearm(&self, name: &str) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let mut entries = self.entries.lock();
        let Some(entry) = entries.get_mut(name) else { return false };
        if !entry.trig.enabled || !entry.cell.lock().spent {
            return false;
        }
        let last_wake_ms = entry.cell.lock().last_wake_ms;
        let cell = Arc::new(Mutex::new(Cell { last_wake_ms, ..Cell::default() }));
        let previous = entry.run.take().map(|r| r.task);
        entry.run = Some(self.spawn(Arc::clone(&entry.trig), Arc::clone(&cell), previous));
        entry.cell = cell;
        true
    }

    /// Show on a spent `once` trigger that turning it off failed (it stays off until re-armed,
    /// but its file still says it is enabled).
    pub fn once_failed(&self, name: &str, error: &str) {
        let entries = self.entries.lock();
        let Some(e) = entries.get(name) else { return };
        let mut cell = e.cell.lock();
        if cell.spent {
            cell.source_error = Some(format!(
                "fired once, but writing enabled: false failed: {error}; enable it to re-arm"
            ));
        }
    }

    fn spawn(
        &self,
        trig: Arc<CompiledTrigger>,
        cell: CellRef,
        previous: Option<JoinHandle<()>>,
    ) -> Run {
        let (tx, rx) = mpsc::channel(CMD_QUEUE);
        let task = self.rt.spawn(task::run(trig, Arc::clone(&self.shared), cell, rx, previous));
        Run { cmds: tx, task }
    }

    /// Make the running set match `triggers`: start new, stop removed, restart changed (by
    /// hash); unchanged triggers keep running untouched. Disabled triggers are stopped.
    ///
    /// The state of triggers not in `triggers` is dropped; the others keep theirs.
    pub fn apply(self: &Arc<Self>, triggers: Vec<Arc<CompiledTrigger>>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut entries = self.entries.lock();
        let mut old = std::mem::take(&mut *entries);
        for trig in triggers {
            let name = trig.name.clone();
            let entry = match old.remove(&name) {
                // A spent `once` trigger stays spent until its version changes.
                Some(e)
                    if same_version(&e.trig, &trig)
                        && (e.run.as_ref().is_none_or(|r| !r.task.is_finished())
                            || e.cell.lock().spent) =>
                {
                    e
                }
                prev => {
                    let (cell, previous) = match prev {
                        Some(e) => {
                            let last_wake_ms = e.cell.lock().last_wake_ms;
                            let previous = e.run.map(|r| {
                                r.task.abort();
                                r.task
                            });
                            (Cell { last_wake_ms, ..Cell::default() }, previous)
                        }
                        None => (Cell::default(), None),
                    };
                    let cell = Arc::new(Mutex::new(cell));
                    let run = trig
                        .enabled
                        .then(|| self.spawn(Arc::clone(&trig), Arc::clone(&cell), previous));
                    Entry { trig, cell, run }
                }
            };
            entries.insert(name, entry);
        }
        for (_, e) in old {
            if let Some(r) = e.run {
                r.task.abort();
            }
        }
        self.shared.state.retain(|name| entries.contains_key(name));
    }

    /// Manual wake of `name` with `payload` as `wake.data` (SPEC.md §4.2).
    pub async fn emit(&self, name: &str, payload: Value) -> Result<EmitResult, ControlError> {
        self.emit_as(name, payload, WakeKind::Manual, 0).await
    }

    /// A wake of `name` with `payload` as `wake.data`, of `kind` (`rule` for an `emit` step or
    /// a failed run); `depth` becomes the event's `Event::depth`.
    pub async fn emit_as(
        &self,
        name: &str,
        payload: Value,
        kind: WakeKind,
        depth: u32,
    ) -> Result<EmitResult, ControlError> {
        let cmds = {
            let entries = self.entries.lock();
            let entry = entries
                .get(name)
                .ok_or_else(|| ControlError::NotFound(format!("trigger `{name}`")))?;
            if entry.cell.lock().spent {
                return Ok(EmitResult {
                    note: Some("not fired: it fired once already (once: true)".into()),
                    ..Default::default()
                });
            }
            match &entry.run {
                Some(r) => r.cmds.clone(),
                None => {
                    return Ok(EmitResult {
                        note: Some("not fired: the trigger is disabled".into()),
                        ..Default::default()
                    });
                }
            }
        };
        let stopped =
            || ControlError::Internal(format!("trigger `{name}` stopped before handling the emit"));
        let (reply, answer) = oneshot::channel();
        cmds.send(Cmd::Emit { payload, kind, depth, reply }).await.map_err(|_| stopped())?;
        answer.await.map_err(|_| stopped())
    }

    /// The key file of trigger `name`, if it takes page emits (SPEC.md §4.2.6).
    pub fn page_key_file(&self, name: &str) -> Option<PathBuf> {
        self.entries.lock().get(name).and_then(|e| e.trig.page_key_file.clone())
    }

    pub fn status(&self) -> Vec<TriggerStatus> {
        let entries = self.entries.lock();
        let mut out: Vec<TriggerStatus> = entries
            .values()
            .map(|e| {
                let cell = e.cell.lock().clone();
                let state = self.shared.state.get(&e.trig.name).unwrap_or_default();
                let running = e.run.as_ref().is_some_and(|r| !r.task.is_finished());
                let wake = e.trig.wake.describe();
                TriggerStatus {
                    name: e.trig.name.clone(),
                    wake: if e.trig.once { format!("{wake}, once") } else { wake },
                    source: e.trig.wake.source().into(),
                    next_ms: if running { cell.next_ms } else { None },
                    last_wake_ms: cell.last_wake_ms,
                    last_fired_ms: state.fired_ms,
                    value: state.value,
                    error: cell.error(),
                    running,
                    data_used: None, // filled from the rules by the caller
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Stop every trigger (stream commands are killed).
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let entries = std::mem::take(&mut *self.entries.lock());
        let mut handles: Vec<JoinHandle<()>> =
            entries.into_values().filter_map(|e| e.run).map(|r| r.task).collect();
        handles.extend(self.clock_task.lock().take());
        for h in &handles {
            h.abort();
        }
        for h in handles {
            let _ = h.await;
        }
    }
}

impl Drop for TriggerHost {
    fn drop(&mut self) {
        for e in self.entries.get_mut().values() {
            if let Some(r) = &e.run {
                r.task.abort();
            }
        }
        if let Some(c) = self.clock_task.get_mut().take() {
            c.abort();
        }
    }
}
