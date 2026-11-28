//! One run of a rule: steps in sequence and in parallel, gates, retries, `on_error`, the rule
//! timeout and cancellation (SPEC.md §5).

use crate::Engine;
use crate::ctx::{self, Given, Vars};
use futures::future::{BoxFuture, join_all};
use fw_core::action::{ActionResult, ExecSpec, ResolvedAction};
use fw_core::compiled::{CompiledAction, CompiledRule, CompiledStep, StepKind};
use fw_core::control::{GateResult, StepTest};
use fw_core::event::Event;
use fw_core::expr::Ctx;
use fw_core::history::{RunEndRecord, RunStartRecord, RunStatus, RunSummary, StepRecord};
use fw_core::spec::OnError;
use fw_core::util::{format_duration, new_id, now_ms};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Extra time given to an action past its own timeout before the engine gives up on it. The
/// runner enforces the timeout itself (exec: terminate, kill after 2 s); this only guards against
/// an action that never returns.
const ACTION_GRACE: Duration = Duration::from_secs(5);

/// Identity and timing of a run, shared by real runs and runs that never started.
pub(crate) struct RunMeta {
    pub id: i64,
    pub rule: Arc<CompiledRule>,
    pub event: Arc<Event>,
    pub queued_ms: i64,
    pub started_ms: i64,
}

impl RunMeta {
    /// A new run id, started now. The id is taken after the time, so it is at least
    /// `min_id_at(started_ms)` (history's `since` queries rely on that).
    pub fn new(rule: Arc<CompiledRule>, event: Arc<Event>, queued_ms: i64) -> Self {
        let started_ms = now_ms();
        RunMeta { id: new_id(), rule, event, queued_ms, started_ms }
    }

    pub fn start_record(&self) -> RunStartRecord {
        RunStartRecord {
            id: self.id,
            rule: self.rule.name.clone(),
            rule_hash: self.rule.hash.clone(),
            trigger: self.event.trigger.clone(),
            event_id: self.event.id,
            queued_ms: self.queued_ms,
            started_ms: self.started_ms,
        }
    }

    pub fn end_record(
        &self,
        ended_ms: i64,
        status: RunStatus,
        reason: Option<String>,
    ) -> RunEndRecord {
        RunEndRecord { id: self.id, rule: self.rule.name.clone(), ended_ms, status, reason }
    }

    pub fn summary(
        &self,
        ended_ms: Option<i64>,
        status: RunStatus,
        reason: Option<String>,
    ) -> RunSummary {
        RunSummary {
            id: self.id,
            rule: self.rule.name.clone(),
            rule_hash: self.rule.hash.clone(),
            trigger: self.event.trigger.clone(),
            event_id: self.event.id,
            queued_ms: self.queued_ms,
            started_ms: self.started_ms,
            ended_ms,
            status,
            reason,
            duration_ms: ended_ms.map(|e| e.saturating_sub(self.started_ms).max(0) as u64),
            queue_ms: self.started_ms.saturating_sub(self.queued_ms).max(0) as u64,
        }
    }
}

/// A step's effect on the run: failed steps with `on_error: stop` end it.
struct Outcome {
    ok: bool,
    why: String,
}

impl Outcome {
    fn ok() -> Self {
        Outcome { ok: true, why: String::new() }
    }
}

pub(crate) struct RunCtx {
    engine: Arc<Engine>,
    pub meta: RunMeta,
    event_ctx: OnceLock<Value>,
    event_json: OnceLock<String>,
    /// `steps` as seen by expressions (an object): results so far.
    steps: Mutex<Value>,
    /// Set before the run's future is dropped (timeout, cancel); read by in-flight guards.
    abort_reason: Mutex<Option<String>>,
    /// Per-step report, collected for `Engine::test` only.
    report: Option<Mutex<Vec<StepTest>>>,
}

impl RunCtx {
    pub fn new(engine: Arc<Engine>, meta: RunMeta, report: bool) -> Self {
        RunCtx {
            engine,
            meta,
            event_ctx: OnceLock::new(),
            event_json: OnceLock::new(),
            steps: Mutex::new(Value::Object(Map::new())),
            abort_reason: Mutex::new(None),
            report: report.then(|| Mutex::new(Vec::new())),
        }
    }

    fn event_ctx(&self) -> &Value {
        self.event_ctx.get_or_init(|| self.meta.event.to_ctx())
    }

    fn event_json(&self) -> &str {
        self.event_json.get_or_init(|| self.event_ctx().to_string())
    }

    /// Run `f` on the context with the variables `vars` asks for. `steps` stays locked
    /// meanwhile (expressions are quick and never wait).
    fn with_ctx<R>(&self, vars: Vars, f: impl FnOnce(Ctx<'_>) -> R) -> R {
        let state = vars.state.then(|| self.engine.state.ctx());
        let steps = vars.steps.then(|| self.steps.lock());
        let given = Given {
            event: vars.event.then(|| self.event_ctx()),
            state: state.as_deref(),
            steps: steps.as_deref(),
        };
        ctx::with(self.meta.rule.tz, given, f)
    }

    fn set_step(&self, id: &str, result: Value) {
        if let Value::Object(steps) = &mut *self.steps.lock() {
            steps.insert(id.to_string(), result);
        }
    }

    /// The run task: execute the steps until done, timed out or cancelled; record the end.
    /// Returns the per-step report (empty unless requested).
    pub async fn drive(self: Arc<Self>, cancel: oneshot::Receiver<String>) -> Vec<StepTest> {
        let timeout = self.meta.rule.timeout;
        let mut steps = Box::pin(Arc::clone(&self).run_steps());
        let cancelled = async move {
            match cancel.await {
                Ok(reason) => reason,
                // The engine dropped the sender without cancelling: never fires.
                Err(_) => std::future::pending().await,
            }
        };
        let deadline = async move {
            match timeout {
                Some(t) => tokio::time::sleep(t).await,
                None => std::future::pending().await,
            }
        };
        // Cancellation and the deadline are checked first, so a run cancelled before its task ran
        // starts no action.
        let outcome = tokio::select! {
            biased;
            reason = cancelled => Err((RunStatus::Cancelled, reason)),
            () = deadline => Err((
                RunStatus::TimedOut,
                format!("rule timeout {} exceeded", format_duration(timeout.unwrap_or_default())),
            )),
            done = &mut steps => Ok(done),
        };
        let (status, reason) = match outcome {
            Ok(done) => done,
            Err((status, reason)) => {
                *self.abort_reason.lock() = Some(reason.clone());
                // Cancels running actions; in-flight attempts record themselves.
                drop(steps);
                (status, Some(reason))
            }
        };
        let ended_ms = now_ms();
        self.engine.finish(&self.meta, ended_ms, status, reason);
        match &self.report {
            Some(report) => std::mem::take(&mut *report.lock()),
            None => Vec::new(),
        }
    }

    async fn run_steps(self: Arc<Self>) -> (RunStatus, Option<String>) {
        for step in &self.meta.rule.steps {
            let out = self.step(step).await;
            if !out.ok && step.on_error == OnError::Stop {
                return (
                    RunStatus::Failed,
                    Some(format!("step `{}` failed: {}", step.id, out.why)),
                );
            }
        }
        (RunStatus::Ok, None)
    }

    fn step<'a>(&'a self, step: &'a CompiledStep) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let mut gate = None;
            if let Some(program) = &step.gate {
                let result = self.with_ctx(Vars::of(program), |c| program.eval_bool(c));
                let report = self.report.is_some().then(|| ctx::gate_result(program, &result));
                match result {
                    Ok(true) => gate = report,
                    Ok(false) => {
                        self.skip(step, report);
                        return Outcome::ok();
                    }
                    Err(e) => {
                        let failed = ActionResult::failed(format!("if: {e}"));
                        self.record(&step.id, 1, step_kind(step), &failed, false);
                        return self.conclude(step, failed, report, None);
                    }
                }
            }
            match &step.kind {
                StepKind::Action(action) => self.action(step, action, gate).await,
                StepKind::Parallel(children) => self.parallel(step, children, gate).await,
            }
        })
    }

    async fn action(
        &self,
        step: &CompiledStep,
        action: &CompiledAction,
        gate: Option<GateResult>,
    ) -> Outcome {
        let kind = action.kind();
        let mut resolved = match self.with_ctx(Vars::of_action(action), |c| action.render(c)) {
            Ok(resolved) => resolved,
            Err(e) => {
                let failed = ActionResult::failed(e.to_string());
                self.record(&step.id, 1, kind, &failed, false);
                return self.conclude(step, failed, gate, None);
            }
        };
        if let ResolvedAction::Exec(spec) = &mut resolved {
            exec_defaults(
                spec,
                &self.meta.rule.name,
                &self.meta.id.to_string(),
                &step.id,
                self.meta.event.id,
            );
            if spec.stdin.is_none() {
                spec.stdin = Some(self.event_json().to_string());
            }
        }
        if let ResolvedAction::Emit(spec) = &mut resolved {
            spec.depth = self.meta.event.depth.saturating_add(1);
        }
        let attempts = step.retry.attempts.max(1);
        let mut backoff = step.retry.backoff;
        let shown = self.report.is_some().then(|| resolved.clone());
        let mut pending = Some(resolved);
        let mut attempt = 1;
        let result = loop {
            let this = if attempt < attempts { pending.clone() } else { pending.take() };
            let this = this.expect("an action is left for every attempt");
            let guard = InFlight::new(self, &step.id, attempt, kind);
            let result = self.run_action(this).await;
            guard.disarm();
            self.record(&step.id, attempt, kind, &result, false);
            if result.ok || attempt >= attempts {
                break result;
            }
            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2);
            attempt += 1;
        };
        self.conclude(step, result, gate, shown)
    }

    async fn run_action(&self, action: ResolvedAction) -> ActionResult {
        let Some(limit) = action.timeout() else {
            return self.engine.runner.run(action).await;
        };
        let (started_ms, t0) = (now_ms(), Instant::now());
        match tokio::time::timeout(limit + ACTION_GRACE, self.engine.runner.run(action)).await {
            Ok(result) => result,
            Err(_) => ActionResult {
                error: Some(format!("timed out after {}", format_duration(limit))),
                started_ms,
                duration_ms: elapsed_ms(t0),
                ..Default::default()
            },
        }
    }

    async fn parallel(
        &self,
        step: &CompiledStep,
        children: &[CompiledStep],
        gate: Option<GateResult>,
    ) -> Outcome {
        let (started_ms, t0) = (now_ms(), Instant::now());
        let guard = InFlight::new(self, &step.id, 1, "parallel");
        let outcomes = join_all(children.iter().map(|c| self.step(c))).await;
        guard.disarm();
        let failed: Vec<&str> = children
            .iter()
            .zip(&outcomes)
            .filter(|(c, o)| !o.ok && c.on_error == OnError::Stop)
            .map(|(c, _)| c.id.as_str())
            .collect();
        let result = ActionResult {
            ok: failed.is_empty(),
            error: (!failed.is_empty())
                .then(|| format!("failed child steps: {}", failed.join(", "))),
            started_ms,
            duration_ms: elapsed_ms(t0),
            ..Default::default()
        };
        self.record(&step.id, 1, "parallel", &result, false);
        self.conclude(step, result, gate, None)
    }

    /// A skipped step, and every child of a skipped group.
    fn skip(&self, step: &CompiledStep, gate: Option<GateResult>) {
        let result = ActionResult { started_ms: now_ms(), ..Default::default() };
        self.record(&step.id, 1, step_kind(step), &result, true);
        self.set_step(&step.id, result.to_ctx(true));
        if let Some(report) = &self.report {
            report.lock().push(StepTest {
                id: step.id.clone(),
                skipped: true,
                gate,
                action: None,
                error: None,
                result: None,
            });
        }
        if let StepKind::Parallel(children) = &step.kind {
            for child in children {
                self.skip(child, None);
            }
        }
    }

    /// Publish a finished step's result to `steps` (and the report).
    fn conclude(
        &self,
        step: &CompiledStep,
        result: ActionResult,
        gate: Option<GateResult>,
        action: Option<ResolvedAction>,
    ) -> Outcome {
        let outcome =
            if result.ok { Outcome::ok() } else { Outcome { ok: false, why: why(&result) } };
        self.set_step(&step.id, result.to_ctx(false));
        if let Some(report) = &self.report {
            report.lock().push(StepTest {
                id: step.id.clone(),
                skipped: false,
                gate,
                action,
                error: result.error.clone(),
                result: Some(result),
            });
        }
        outcome
    }

    fn record(&self, step: &str, attempt: u32, kind: &str, r: &ActionResult, skipped: bool) {
        self.engine.record_step(StepRecord {
            run_id: self.meta.id,
            step: step.to_string(),
            attempt,
            kind: kind.to_string(),
            started_ms: r.started_ms,
            duration_ms: r.duration_ms,
            wait_ms: r.wait_ms,
            ok: r.ok && !skipped,
            skipped,
            exit: r.exit,
            status: r.status,
            error: r.error.clone(),
            out: r.out.clone(),
            err: r.err.clone(),
            out_truncated: r.out_truncated,
            err_truncated: r.err_truncated,
        });
    }
}

/// Records an attempt (or a parallel group) that was still running when the run's future was
/// dropped, with the abort reason as its error.
struct InFlight<'a> {
    run: &'a RunCtx,
    step: &'a str,
    attempt: u32,
    kind: &'static str,
    started_ms: i64,
    t0: Instant,
    armed: bool,
}

impl<'a> InFlight<'a> {
    fn new(run: &'a RunCtx, step: &'a str, attempt: u32, kind: &'static str) -> Self {
        InFlight { run, step, attempt, kind, started_ms: now_ms(), t0: Instant::now(), armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let reason = self.run.abort_reason.lock().clone().unwrap_or_else(|| "cancelled".into());
        let result = ActionResult {
            error: Some(reason),
            started_ms: self.started_ms,
            duration_ms: elapsed_ms(self.t0),
            ..Default::default()
        };
        self.run.record(self.step, self.attempt, self.kind, &result, false);
        if let Some(report) = &self.run.report {
            report.lock().push(StepTest {
                id: self.step.to_string(),
                skipped: false,
                gate: None,
                action: None,
                error: result.error.clone(),
                result: Some(result),
            });
        }
    }
}

/// `exec`, `http`, `mcp` or `parallel`.
pub(crate) fn step_kind(step: &CompiledStep) -> &'static str {
    match &step.kind {
        StepKind::Action(a) => a.kind(),
        StepKind::Parallel(_) => "parallel",
    }
}

/// The environment every exec step gets (SPEC.md §5).
pub(crate) fn exec_defaults(spec: &mut ExecSpec, rule: &str, run: &str, step: &str, event_id: i64) {
    spec.env.extend([
        ("FIREWHEN_RULE".to_string(), rule.to_string()),
        ("FIREWHEN_RUN".to_string(), run.to_string()),
        ("FIREWHEN_STEP".to_string(), step.to_string()),
        ("FIREWHEN_EVENT_ID".to_string(), event_id.to_string()),
    ]);
}

/// Why a step failed, in a few words.
fn why(r: &ActionResult) -> String {
    match (&r.error, r.exit, r.status) {
        (Some(e), _, _) => e.clone(),
        (None, Some(code), _) => format!("exit {code}"),
        (None, None, Some(status)) => format!("status {status}"),
        (None, None, None) => "not ok".into(),
    }
}

fn elapsed_ms(t0: Instant) -> u64 {
    t0.elapsed().as_millis() as u64
}
