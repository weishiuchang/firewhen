//! Rule engine: dispatch, conditions, cooldown, concurrency, steps (SPEC.md §4.3, §5, §8).
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.
//!
//! How it works:
//! - The rule set is immutable and replaced whole by `apply` (`RwLock<Arc<RuleSet>>`); dispatch
//!   clones the `Arc` and evaluates without holding a lock. Enabled rules are indexed by trigger.
//! - Per-rule runtime state (active runs, FIFO queue, last run, cooldown start) is keyed by rule
//!   name and survives `apply`, so a changed rule keeps its runs, queue and cooldown. Queued runs
//!   keep the rule version they were accepted with.
//! - Each run is a spawned task. Overlap `replace`, shutdown and the rule `timeout` drop the run's
//!   future, which cancels its actions (the runner kills exec process groups); attempts still in
//!   flight are recorded with the reason.
//! - Nothing here blocks on history: `HistorySink::record` is a bounded queue, and live events are
//!   built only while someone subscribes.
//! - Cooldowns and the last-run status live in memory; `restore_runs` seeds them from history
//!   after a restart.

mod ctx;
mod dry;
mod run;

use crate::ctx::{Given, Vars};
use crate::run::{RunCtx, RunMeta};
use fw_core::LiveTx;
use fw_core::action::Runner;
use fw_core::compiled::defaults::QUEUE_MAX;
use fw_core::compiled::{CompiledRule, CompiledStep, StepKind};
use fw_core::control::{ControlError, LiveEvent, RuleStatus, StepTest, TestReport};
use fw_core::event::{Event, WakeKind};
use fw_core::expr::Reads;
use fw_core::history::{HistoryRecord, HistorySink, RunStatus, RunSummary, StepRecord};
use fw_core::spec::Overlap;
use fw_core::state::StateStore;
use fw_core::util::now_ms;
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::{Notify, mpsc, oneshot};

pub struct Engine {
    me: Weak<Engine>,
    runner: Arc<dyn Runner>,
    sink: Arc<dyn HistorySink>,
    state: StateStore,
    live: LiveTx,
    rules: RwLock<Arc<RuleSet>>,
    runtimes: Mutex<HashMap<String, Runtime>>,
    /// Notified whenever a run ends (shutdown waits for all of them).
    run_ended: Notify,
    closed: AtomicBool,
    /// The emergency stop: events are dropped and real test runs refused.
    paused: AtomicBool,
    /// Events dispatched since start.
    fired: AtomicU64,
    /// Where failed runs go (`report_failures`).
    failures: OnceLock<mpsc::Sender<RunFailure>>,
}

/// A run that ended `failed` or `timed_out`, for the `failures` setting (SPEC.md §8.2). Test
/// runs are not reported.
#[derive(Debug, Clone)]
pub struct RunFailure {
    pub run: RunSummary,
    /// The run's event's `Event::depth`.
    pub depth: u32,
}

impl Engine {
    pub fn new(
        runner: Arc<dyn Runner>,
        sink: Arc<dyn HistorySink>,
        state: StateStore,
        live: LiveTx,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            runner,
            sink,
            state,
            live,
            rules: RwLock::new(Arc::default()),
            runtimes: Mutex::new(HashMap::new()),
            run_ended: Notify::new(),
            closed: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            fired: AtomicU64::new(0),
            failures: OnceLock::new(),
        })
    }

    /// Send every failed or timed-out run (not test runs) to `tx`; set once. When `tx` is full
    /// the failure is dropped with a warning.
    pub fn report_failures(&self, tx: mpsc::Sender<RunFailure>) {
        let _ = self.failures.set(tx);
    }

    fn report_failure(
        &self,
        meta: &RunMeta,
        ended_ms: i64,
        status: RunStatus,
        reason: &Option<String>,
    ) {
        if !matches!(status, RunStatus::Failed | RunStatus::TimedOut)
            || meta.event.kind == WakeKind::Test
        {
            return;
        }
        let Some(tx) = self.failures.get() else { return };
        let failure = RunFailure {
            run: meta.summary(Some(ended_ms), status, reason.clone()),
            depth: meta.event.depth,
        };
        if tx.try_send(failure).is_err() {
            tracing::warn!(rule = %meta.rule.name, run = meta.id, "failed run not reported: the failures queue is full");
        }
    }

    /// Replace the rule set. Runs of removed or changed rules finish; new events use the new set.
    ///
    /// Queued runs of removed or disabled rules are cancelled; a raised `concurrency` starts queued
    /// runs at once (call within the tokio runtime).
    pub fn apply(&self, rules: Vec<Arc<CompiledRule>>) {
        let set = Arc::new(RuleSet::new(rules));
        *self.rules.write() = Arc::clone(&set);
        let Some(me) = self.me.upgrade() else { return };
        let mut rts = self.runtimes.lock();
        rts.retain(|name, rt| me.settle(rt, set.by_name.get(name)));
    }

    /// Consume events until the channel closes.
    pub fn spawn(
        self: &Arc<Self>,
        mut events: mpsc::Receiver<Event>,
    ) -> tokio::task::JoinHandle<()> {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                me.dispatch(event).await;
            }
        })
    }

    /// Handle one event (what `spawn` does per event). Returns once runs are started or queued,
    /// after the live `dispatched` event naming the rules that got a run.
    pub async fn dispatch(self: &Arc<Self>, event: Event) {
        if self.closed.load(Ordering::Acquire) || self.paused.load(Ordering::Acquire) {
            return;
        }
        self.fired.fetch_add(1, Ordering::Relaxed);
        let set = self.current();
        let Some(listeners) = set.by_trigger.get(&event.trigger) else {
            self.send_live(|| LiveEvent::Dispatched { event_id: event.id, rules: Vec::new() });
            return;
        };
        let queued_ms = now_ms();
        let event = Arc::new(event);
        // Built once for all the trigger's gates (only what some gate reads).
        let vars = listeners.gate_vars;
        let event_ctx = vars.event.then(|| event.to_ctx());
        let state_ctx = vars.state.then(|| self.state.ctx());
        let given = Given { event: event_ctx.as_ref(), state: state_ctx.as_deref(), steps: None };
        let mut got_run: Vec<&str> = Vec::with_capacity(listeners.rules.len());
        for rule in &listeners.rules {
            if let Some(gate) = &rule.gate {
                match ctx::with(rule.tz, given, |c| gate.eval_bool(c)) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        self.reject(rule, &event, queued_ms, RunStatus::Failed, format!("if: {e}"));
                        got_run.push(&rule.name);
                        continue;
                    }
                }
            }
            self.admit(rule, &event, queued_ms);
            got_run.push(&rule.name);
        }
        self.send_live(|| LiveEvent::Dispatched {
            event_id: event.id,
            rules: got_run.iter().map(|r| r.to_string()).collect(),
        });
    }

    /// Dry run (`execute = false`: evaluate gates and render actions, run nothing) or a real run
    /// recorded in history (`execute = true`; ignores cooldown and the rule's `if`).
    ///
    /// The rule's `if` is evaluated and reported either way. A real test run counts as an active
    /// run of the rule (it is cancelled by `replace` and shutdown) but is not held back by
    /// `concurrency`. The test event itself is not recorded: an `EventRecord` would become its
    /// trigger's state after a restart (SPEC.md §9.3).
    pub async fn test(
        self: &Arc<Self>,
        rule: &str,
        event: Event,
        execute: bool,
    ) -> Result<TestReport, ControlError> {
        let rule = self
            .current()
            .by_name
            .get(rule)
            .cloned()
            .ok_or_else(|| ControlError::NotFound(format!("rule `{rule}`")))?;
        let event_ctx = event.to_ctx();
        let gate = rule.gate.as_ref().map(|program| {
            let vars = Vars::of(program);
            let state = vars.state.then(|| self.state.ctx());
            let given = Given {
                event: vars.event.then_some(&event_ctx),
                state: state.as_deref(),
                steps: None,
            };
            ctx::gate_result(program, &ctx::with(rule.tz, given, |c| program.eval_bool(c)))
        });
        if !execute {
            let steps = dry::dry_run(&self.state, &rule, &event, &event_ctx);
            return Ok(TestReport {
                rule: rule.name.clone(),
                event: event_ctx,
                gate,
                steps,
                executed: false,
                run_id: None,
            });
        }
        let meta = RunMeta::new(Arc::clone(&rule), Arc::new(event), now_ms());
        let run_id = meta.id;
        let task = {
            let mut rts = self.runtimes.lock();
            if self.closed.load(Ordering::Acquire) {
                return Err(ControlError::Internal("the engine is shutting down".into()));
            }
            if self.paused.load(Ordering::Acquire) {
                return Err(ControlError::BadRequest(
                    "firewhen is paused (emergency stop): resume it to run rules".into(),
                ));
            }
            self.start(runtime(&mut rts, &rule.name), meta, true)
        };
        let mut steps =
            task.await.map_err(|e| ControlError::Internal(format!("test run failed: {e}")))?;
        let order = step_order(&rule.steps);
        steps.sort_by_key(|s| order.get(s.id.as_str()).copied().unwrap_or(usize::MAX));
        Ok(TestReport {
            rule: rule.name.clone(),
            event: event_ctx,
            gate,
            steps,
            executed: true,
            run_id: Some(run_id),
        })
    }

    /// Turn the emergency stop on or off. Turning it on cancels every queued run and stops
    /// every running one (reason `paused`): no further steps start, and running commands get
    /// the terminate signal, then kill. While on, events are dropped and real test runs refused.
    pub fn set_paused(&self, paused: bool) {
        let mut rts = self.runtimes.lock();
        if self.paused.swap(paused, Ordering::AcqRel) == paused || !paused {
            return;
        }
        for rt in rts.values_mut() {
            self.cancel_queue(rt, "paused");
            for active in &mut rt.active {
                if let Some(cancel) = active.cancel.take() {
                    let _ = cancel.send("paused".into());
                }
            }
        }
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Events dispatched since the engine started (while not paused).
    pub fn fired(&self) -> u64 {
        self.fired.load(Ordering::Relaxed)
    }

    /// What the enabled rules on `trigger` read of `event.data`, as JSON (`Reads::to_json`);
    /// `None` when they read none of it.
    pub fn data_used(&self, trigger: &str) -> Option<Value> {
        let set = self.current();
        let data = &set.by_trigger.get(trigger)?.data;
        (!data.is_nothing()).then(|| data.to_json())
    }

    pub fn status(&self) -> Vec<RuleStatus> {
        let set = self.current();
        let rts = self.runtimes.lock();
        let now = now_ms();
        set.by_name
            .values()
            .map(|rule| {
                let rt = rts.get(&rule.name);
                RuleStatus {
                    name: rule.name.clone(),
                    on: rule.on.clone(),
                    active_runs: rt.map_or(0, |rt| rt.active.len()),
                    queued: rt.map_or(0, |rt| rt.queue.len()),
                    last_run_ms: rt.and_then(|rt| rt.last).map(|l| l.at_ms),
                    last_status: rt.and_then(|rt| rt.last).map(|l| l.status),
                    cooldown_until_ms: rt
                        .and_then(|rt| Some(rt.last_start_ms? + rule.cooldown?.as_millis() as i64))
                        .filter(|&until| until > now),
                }
            })
            .collect()
    }

    /// Cancel running and queued runs (recorded as `cancelled`).
    ///
    /// Returns once every run has recorded its end. Later events and real test runs are refused.
    pub async fn shutdown(&self) {
        {
            let mut rts = self.runtimes.lock();
            self.closed.store(true, Ordering::Release);
            for rt in rts.values_mut() {
                self.cancel_queue(rt, "shutdown");
                for active in &mut rt.active {
                    if let Some(cancel) = active.cancel.take() {
                        let _ = cancel.send("shutdown".into());
                    }
                }
            }
        }
        loop {
            let ended = self.run_ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if self.runtimes.lock().values().all(|rt| rt.active.is_empty()) {
                return;
            }
            ended.await;
        }
    }

    /// Seed last-run status and cooldowns from history after a restart (e.g. each rule's recent
    /// runs; any order). The newest run per rule sets the last status; the newest run that
    /// actually started (not `skipped` or `dropped`) sets the cooldown start.
    pub fn restore_runs(&self, runs: &[RunSummary]) {
        let mut rts = self.runtimes.lock();
        for run in runs {
            let rt = runtime(&mut rts, &run.rule);
            if rt.last.is_none_or(|last| run.id > last.id) {
                rt.last = Some(LastRun { id: run.id, at_ms: run.started_ms, status: run.status });
            }
            let started = !matches!(run.status, RunStatus::Skipped | RunStatus::Dropped);
            if started && rt.last_start_ms.is_none_or(|ms| run.started_ms > ms) {
                rt.last_start_ms = Some(run.started_ms);
            }
        }
    }

    fn current(&self) -> Arc<RuleSet> {
        Arc::clone(&self.rules.read())
    }

    /// Cooldown, then concurrency and overlap, for one rule whose gate passed.
    fn admit(self: &Arc<Self>, rule: &Arc<CompiledRule>, event: &Arc<Event>, queued_ms: i64) {
        let mut rts = self.runtimes.lock();
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let rt = runtime(&mut rts, &rule.name);
        let meta = || RunMeta::new(Arc::clone(rule), Arc::clone(event), queued_ms);
        if let Some(cooldown) = rule.cooldown
            && let Some(last) = rt.last_start_ms
            && now_ms() < last.saturating_add(cooldown.as_millis() as i64)
        {
            self.record_unstarted(rt, meta(), RunStatus::Skipped, "cooldown".into());
            return;
        }
        if rt.running() < rule.concurrency.max(1) {
            self.start(rt, meta(), false);
            return;
        }
        match rule.overlap {
            Overlap::Queue if rt.queue.len() < QUEUE_MAX => {
                rt.queue.push_back(Queued {
                    rule: Arc::clone(rule),
                    event: Arc::clone(event),
                    queued_ms,
                });
            }
            Overlap::Queue => {
                self.record_unstarted(rt, meta(), RunStatus::Dropped, "queue full".into())
            }
            Overlap::Drop => {
                self.record_unstarted(rt, meta(), RunStatus::Dropped, "concurrency limit".into())
            }
            Overlap::Replace => {
                let meta = meta();
                rt.cancel_oldest(format!("replaced by run {}", meta.id));
                self.start(rt, meta, false);
            }
        }
    }

    /// Record a run that never starts (gate error, cooldown, dropped).
    fn reject(
        &self,
        rule: &Arc<CompiledRule>,
        event: &Arc<Event>,
        queued_ms: i64,
        status: RunStatus,
        reason: String,
    ) {
        let mut rts = self.runtimes.lock();
        let meta = RunMeta::new(Arc::clone(rule), Arc::clone(event), queued_ms);
        self.record_unstarted(runtime(&mut rts, &rule.name), meta, status, reason);
    }

    fn record_unstarted(&self, rt: &mut Runtime, meta: RunMeta, status: RunStatus, reason: String) {
        let ended_ms = meta.started_ms;
        self.sink.record(HistoryRecord::RunStart(meta.start_record()));
        self.sink.record(HistoryRecord::RunEnd(meta.end_record(
            ended_ms,
            status,
            Some(reason.clone()),
        )));
        rt.last = Some(LastRun { id: meta.id, at_ms: ended_ms, status });
        let reason = Some(reason);
        self.report_failure(&meta, ended_ms, status, &reason);
        self.send_live(|| LiveEvent::RunFinished {
            run: meta.summary(Some(ended_ms), status, reason),
        });
    }

    fn cancel_queue(&self, rt: &mut Runtime, reason: &str) {
        let queued: Vec<Queued> = rt.queue.drain(..).collect();
        for q in queued {
            let meta = RunMeta::new(q.rule, q.event, q.queued_ms);
            self.record_unstarted(rt, meta, RunStatus::Cancelled, reason.to_string());
        }
    }

    /// Bring a rule's queue in line with its current version: start queued runs while below the
    /// limit, or cancel them when the rule is disabled or gone. Returns whether to keep `rt`.
    fn settle(self: &Arc<Self>, rt: &mut Runtime, rule: Option<&Arc<CompiledRule>>) -> bool {
        match rule {
            Some(rule) if rule.enabled => {
                if !self.closed.load(Ordering::Acquire) && !self.paused.load(Ordering::Acquire) {
                    self.pump(rt, rule.concurrency);
                }
            }
            Some(_) => self.cancel_queue(rt, "rule disabled"),
            None => self.cancel_queue(rt, "rule removed"),
        }
        rule.is_some() || !rt.is_idle()
    }

    /// Start queued runs while below `limit`.
    fn pump(self: &Arc<Self>, rt: &mut Runtime, limit: usize) {
        while rt.running() < limit.max(1)
            && let Some(q) = rt.queue.pop_front()
        {
            self.start(rt, RunMeta::new(q.rule, q.event, q.queued_ms), false);
        }
    }

    /// Register and spawn a run. The task returns the step report when `report` is set.
    fn start(
        self: &Arc<Self>,
        rt: &mut Runtime,
        meta: RunMeta,
        report: bool,
    ) -> tokio::task::JoinHandle<Vec<StepTest>> {
        let (cancel, cancelled) = oneshot::channel();
        rt.active.push(Active { id: meta.id, cancel: Some(cancel) });
        rt.last_start_ms = Some(meta.started_ms);
        rt.last = Some(LastRun { id: meta.id, at_ms: meta.started_ms, status: RunStatus::Running });
        self.sink.record(HistoryRecord::RunStart(meta.start_record()));
        self.send_live(|| LiveEvent::RunStarted {
            run: meta.summary(None, RunStatus::Running, None),
        });
        let run = Arc::new(RunCtx::new(Arc::clone(self), meta, report));
        tokio::spawn(run.drive(cancelled))
    }

    /// Called by a run task when it ends: record it, free its slot, start the next queued run.
    fn finish(
        self: &Arc<Self>,
        meta: &RunMeta,
        ended_ms: i64,
        status: RunStatus,
        reason: Option<String>,
    ) {
        self.sink.record(HistoryRecord::RunEnd(meta.end_record(ended_ms, status, reason.clone())));
        self.report_failure(meta, ended_ms, status, &reason);
        let set = self.current();
        let mut rts = self.runtimes.lock();
        let name = &meta.rule.name;
        if let Some(rt) = rts.get_mut(name) {
            rt.active.retain(|a| a.id != meta.id);
            if let Some(last) = &mut rt.last
                && last.id == meta.id
            {
                last.status = status;
            }
            self.send_live(|| LiveEvent::RunFinished {
                run: meta.summary(Some(ended_ms), status, reason),
            });
            if !self.settle(rt, set.by_name.get(name)) {
                rts.remove(name);
            }
        }
        drop(rts);
        self.run_ended.notify_waiters();
    }

    fn record_step(&self, rec: StepRecord) {
        self.send_live(|| LiveEvent::step(&rec));
        self.sink.record(HistoryRecord::Step(rec));
    }

    fn send_live(&self, event: impl FnOnce() -> LiveEvent) {
        fw_core::send_live(&self.live, event);
    }
}

/// An immutable rule set, swapped whole by `apply`.
#[derive(Default)]
struct RuleSet {
    by_trigger: HashMap<String, Listeners>,
    by_name: BTreeMap<String, Arc<CompiledRule>>,
}

/// Enabled rules listening to one trigger.
#[derive(Default)]
struct Listeners {
    rules: Vec<Arc<CompiledRule>>,
    /// What the rules' gates read (one context per event serves them all).
    gate_vars: Vars,
    /// What the rules read of `event.data` (for `TriggerStatus::data_used`).
    data: Reads,
}

impl RuleSet {
    fn new(rules: Vec<Arc<CompiledRule>>) -> Self {
        let by_name: BTreeMap<String, Arc<CompiledRule>> =
            rules.into_iter().map(|r| (r.name.clone(), r)).collect();
        let mut by_trigger: HashMap<String, Listeners> = HashMap::new();
        for rule in by_name.values().filter(|r| r.enabled) {
            for (i, trigger) in rule.on.iter().enumerate() {
                if rule.on[..i].contains(trigger) {
                    continue;
                }
                let listeners = by_trigger.entry(trigger.clone()).or_default();
                listeners.rules.push(Arc::clone(rule));
                listeners.data.merge(&rule.reads().at(&["event", "data"]));
                if let Some(gate) = &rule.gate {
                    let vars = Vars::of(gate);
                    listeners.gate_vars = listeners.gate_vars.or(Vars { steps: false, ..vars });
                }
            }
        }
        RuleSet { by_trigger, by_name }
    }
}

/// Per-rule state that outlives rule versions.
#[derive(Default)]
struct Runtime {
    /// Runs in start order. A run being cancelled has no `cancel` sender left.
    active: Vec<Active>,
    queue: VecDeque<Queued>,
    last: Option<LastRun>,
    /// Start of the newest run that actually started (cooldown).
    last_start_ms: Option<i64>,
}

impl Runtime {
    /// Active runs not already being cancelled.
    fn running(&self) -> usize {
        self.active.iter().filter(|a| a.cancel.is_some()).count()
    }

    fn cancel_oldest(&mut self, reason: String) {
        if let Some(cancel) = self.active.iter_mut().find_map(|a| a.cancel.take()) {
            let _ = cancel.send(reason);
        }
    }

    fn is_idle(&self) -> bool {
        self.active.is_empty() && self.queue.is_empty()
    }
}

struct Active {
    id: i64,
    cancel: Option<oneshot::Sender<String>>,
}

struct Queued {
    rule: Arc<CompiledRule>,
    event: Arc<Event>,
    queued_ms: i64,
}

#[derive(Clone, Copy)]
struct LastRun {
    id: i64,
    at_ms: i64,
    status: RunStatus,
}

fn runtime<'a>(rts: &'a mut HashMap<String, Runtime>, name: &str) -> &'a mut Runtime {
    if !rts.contains_key(name) {
        rts.insert(name.to_string(), Runtime::default());
    }
    rts.get_mut(name).expect("inserted above")
}

/// Step ids in definition order (groups before their children).
fn step_order(steps: &[CompiledStep]) -> HashMap<&str, usize> {
    fn walk<'a>(steps: &'a [CompiledStep], order: &mut HashMap<&'a str, usize>) {
        for step in steps {
            let n = order.len();
            order.entry(step.id.as_str()).or_insert(n);
            if let StepKind::Parallel(children) = &step.kind {
                walk(children, order);
            }
        }
    }
    let mut order = HashMap::new();
    walk(steps, &mut order);
    order
}
