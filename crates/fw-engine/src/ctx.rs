//! Expression contexts (SPEC.md §7).
//!
//! A context borrows `event`, `state` and `steps` from their owners instead of copying them.
//! Building `event` or `state` still costs time in proportion to its size (once per run, once
//! per state change), so callers make only the variables an expression can read, as found by
//! fw-expr's scan of the compiled expression (which errs towards including).

use fw_core::compiled::CompiledAction;
use fw_core::control::GateResult;
use fw_core::expr::{Ctx, ExprError, Program};
use fw_core::util::now_ms;
use serde_json::Value;

/// Which of the large variables an expression (or a group of them) may read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Vars {
    pub event: bool,
    pub state: bool,
    pub steps: bool,
}

impl Vars {
    fn from(uses: impl Fn(&str) -> bool) -> Self {
        Vars { event: uses("event"), state: uses("state"), steps: uses("steps") }
    }

    pub fn of(program: &Program) -> Self {
        Vars::from(|v| program.uses(v))
    }

    pub fn or(self, other: Self) -> Self {
        Vars {
            event: self.event || other.event,
            state: self.state || other.state,
            steps: self.steps || other.steps,
        }
    }

    /// Every template of an action.
    pub fn of_action(action: &CompiledAction) -> Self {
        Vars::from(|v| action.uses(v))
    }
}

/// The large variables of a context, each present when given.
#[derive(Clone, Copy)]
pub(crate) struct Given<'a> {
    pub event: Option<&'a Value>,
    pub state: Option<&'a Value>,
    pub steps: Option<&'a Value>,
}

/// Run `f` on a context of `now`, `now_ms`, `tz` (the rule's time zone) and the variables in
/// `given`.
pub(crate) fn with<R>(tz: chrono_tz::Tz, given: Given<'_>, f: impl FnOnce(Ctx<'_>) -> R) -> R {
    let now = now_ms();
    let (secs, millis, zone) =
        (Value::from(now.div_euclid(1000)), Value::from(now), Value::from(tz.name()));
    let mut vars = vec![("now", &secs), ("now_ms", &millis), ("tz", &zone)];
    vars.extend(given.event.map(|v| ("event", v)));
    vars.extend(given.state.map(|v| ("state", v)));
    vars.extend(given.steps.map(|v| ("steps", v)));
    f(Ctx::Vars(&vars))
}

/// The report form of a gate evaluation.
pub(crate) fn gate_result(program: &Program, result: &Result<bool, ExprError>) -> GateResult {
    GateResult {
        expr: program.source().to_string(),
        result: result.as_ref().ok().copied(),
        error: result.as_ref().err().map(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fw_core::expr::{JsonTemplate, Template};
    use serde_json::json;
    use std::time::Duration;

    fn t(s: &str) -> Template {
        Template::parse(s).unwrap()
    }

    fn p(s: &str) -> Program {
        Program::compile(s).unwrap()
    }

    #[test]
    fn vars_from_programs() {
        assert_eq!(Vars::of(&p("now > 1")), Vars::default());
        assert_eq!(
            Vars::of(&p("state.x.value && event.id > 0")),
            Vars { event: true, state: true, steps: false }
        );
        assert!(Vars::of(&p("has(steps.a)")).steps);
        // Names inside strings or longer identifiers are not reads.
        assert_eq!(Vars::of(&p("'event' == 'prevent'")), Vars::default());
    }

    #[test]
    fn vars_from_actions() {
        let exec = CompiledAction::Exec {
            argv: vec![t("echo"), t("{{ event.id }}")],
            script: None,
            stdin: Some(t("{{ steps['1'].out }}")),
            env: vec![],
            cwd: None,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(Vars::of_action(&exec), Vars { event: true, state: false, steps: true });
        let mcp = CompiledAction::Mcp {
            server: "s".into(),
            tool: "t".into(),
            args: JsonTemplate::parse(&json!({"a": ["x", {"b": "{{ state.k.value }}"}]})).unwrap(),
            timeout: Duration::from_secs(1),
        };
        assert_eq!(Vars::of_action(&mcp), Vars { event: false, state: true, steps: false });
        let http = CompiledAction::Http {
            method: "GET".into(),
            url: t("https://x/"),
            headers: vec![("A".into(), t("static"))],
            body: None,
            json: None,
            conditional: false,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(Vars::of_action(&http), Vars::default());
    }
}
