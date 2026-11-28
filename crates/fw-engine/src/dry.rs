//! Dry run for `Engine::test`: evaluate gates and render actions in order, run nothing.
//!
//! Every step is assumed to succeed with empty output, so gates that read `steps` are best
//! effort; their `GateResult.error` says so. Parallel children see `steps` as of the group's start,
//! as in a real run.

use crate::ctx::{self, Given, Vars};
use crate::run::{exec_defaults, step_kind};
use fw_core::action::{ActionResult, ResolvedAction};
use fw_core::compiled::{CompiledRule, CompiledStep, StepKind};
use fw_core::control::{GateResult, StepTest};
use fw_core::event::Event;
use fw_core::expr::Ctx;
use fw_core::state::StateStore;
use serde_json::{Map, Value};

const BEST_EFFORT: &str =
    "best effort: a dry run assumes earlier steps succeeded with empty output";

pub(crate) fn dry_run(
    state: &StateStore,
    rule: &CompiledRule,
    event: &Event,
    event_ctx: &Value,
) -> Vec<StepTest> {
    let mut dry = Dry { state, rule, event, event_ctx, event_json: None, out: Vec::new() };
    let mut steps = Value::Object(Map::new());
    for step in &rule.steps {
        let results = dry.step(step, &steps);
        if let Value::Object(m) = &mut steps {
            m.extend(results);
        }
    }
    dry.out
}

struct Dry<'a> {
    state: &'a StateStore,
    rule: &'a CompiledRule,
    event: &'a Event,
    event_ctx: &'a Value,
    event_json: Option<String>,
    out: Vec<StepTest>,
}

impl Dry<'_> {
    /// Run `f` on the context with the variables `vars` asks for; `steps` is an object.
    fn with_ctx<R>(&self, vars: Vars, steps: &Value, f: impl FnOnce(Ctx<'_>) -> R) -> R {
        let state = vars.state.then(|| self.state.ctx());
        let given = Given {
            event: vars.event.then_some(self.event_ctx),
            state: state.as_deref(),
            steps: vars.steps.then_some(steps),
        };
        ctx::with(self.rule.tz, given, f)
    }

    /// Report `step` (and its children); return the `steps` entries it adds.
    fn step(&mut self, step: &CompiledStep, steps: &Value) -> Vec<(String, Value)> {
        let mut gate = None;
        if let Some(program) = &step.gate {
            let result = self.with_ctx(Vars::of(program), steps, |c| program.eval_bool(c));
            let skip = matches!(result, Ok(false));
            let mut report = ctx::gate_result(program, &result);
            if program.source().contains("steps") {
                report.error = Some(match report.error {
                    Some(e) => format!("{e} ({BEST_EFFORT})"),
                    None => BEST_EFFORT.to_string(),
                });
            }
            if skip {
                let mut added = Vec::new();
                self.skip(step, Some(report), &mut added);
                return added;
            }
            gate = Some(report);
        }
        match &step.kind {
            StepKind::Action(action) => {
                let (action, error) =
                    match self.with_ctx(Vars::of_action(action), steps, |c| action.render(c)) {
                        Ok(mut resolved) => {
                            if let ResolvedAction::Exec(spec) = &mut resolved {
                                exec_defaults(
                                    spec,
                                    &self.rule.name,
                                    "dry-run",
                                    &step.id,
                                    self.event.id,
                                );
                                if spec.stdin.is_none() {
                                    let json = self
                                        .event_json
                                        .get_or_insert_with(|| self.event_ctx.to_string());
                                    spec.stdin = Some(json.clone());
                                }
                            }
                            (Some(resolved), None)
                        }
                        Err(e) => (None, Some(e.to_string())),
                    };
                self.out.push(StepTest {
                    id: step.id.clone(),
                    skipped: false,
                    gate,
                    action,
                    error,
                    result: None,
                });
                vec![(step.id.clone(), assumed_ok(step_kind(step)))]
            }
            StepKind::Parallel(children) => {
                self.out.push(StepTest {
                    id: step.id.clone(),
                    skipped: false,
                    gate,
                    action: None,
                    error: None,
                    result: None,
                });
                let mut added: Vec<(String, Value)> =
                    children.iter().flat_map(|c| self.step(c, steps)).collect();
                added.push((step.id.clone(), assumed_ok("parallel")));
                added
            }
        }
    }

    fn skip(
        &mut self,
        step: &CompiledStep,
        gate: Option<GateResult>,
        added: &mut Vec<(String, Value)>,
    ) {
        self.out.push(StepTest {
            id: step.id.clone(),
            skipped: true,
            gate,
            action: None,
            error: None,
            result: None,
        });
        added.push((step.id.clone(), ActionResult::default().to_ctx(true)));
        if let StepKind::Parallel(children) = &step.kind {
            for child in children {
                self.skip(child, None, added);
            }
        }
    }
}

/// The `steps.<id>` value a dry run assumes: success with empty output.
fn assumed_ok(kind: &str) -> Value {
    ActionResult {
        ok: true,
        exit: (kind == "exec").then_some(0),
        status: (kind == "http").then_some(200),
        ..Default::default()
    }
    .to_ctx(false)
}
