//! Validated, compiled config objects (produced by `fw-config`, used by triggers and engine).

use crate::action::{EmitSpec, ExecSpec, HttpSpec, McpSpec, ResolvedAction, SwitchSpec};
use crate::spec::{Missed, OnError, Overlap, RuleSpec, TriggerSpec};
use fw_expr::{Ctx, ExprError, JsonTemplate, Program, Reads, Template};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

/// What wakes a trigger.
#[derive(Debug, Clone)]
pub enum Wake {
    Every(Duration),
    /// Cron expression (validated at compile time; 5 or 6 fields).
    Cron(String),
    /// One-shot, unix ms.
    At(i64),
    File {
        paths: Vec<PathBuf>,
        poll: Option<Duration>,
    },
    Stream {
        argv: Vec<String>,
        restart: Duration,
    },
    /// Event-only: woken by emit.
    Manual,
}

impl Wake {
    /// The trigger's type (`TriggerStatus.source`): see [`crate::spec::TriggerSpec::source`].
    pub fn source(&self) -> &'static str {
        match self {
            Wake::Every(_) => "every",
            Wake::Cron(_) => "cron",
            Wake::At(_) => "at",
            Wake::File { .. } => "file",
            Wake::Stream { .. } => "stream",
            Wake::Manual => "event",
        }
    }

    /// Short human description used in `TriggerStatus.wake`.
    pub fn describe(&self) -> String {
        match self {
            Wake::Every(d) => format!("every {}", crate::util::format_duration(*d)),
            Wake::Cron(c) => format!("cron {c}"),
            Wake::At(ms) => match chrono::DateTime::from_timestamp_millis(*ms) {
                Some(t) => format!("at {}", t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                None => format!("at {ms}"),
            },
            Wake::File { paths, .. } => format!(
                "file {}",
                paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
            ),
            Wake::Stream { argv, .. } => format!("stream {}", argv.join(" ")),
            Wake::Manual => "event".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledTrigger {
    pub name: String,
    /// Content hash of the file this was compiled from.
    pub hash: String,
    pub spec: TriggerSpec,
    pub enabled: bool,
    pub wake: Wake,
    pub gate: Option<Program>,
    pub probe: Option<CompiledAction>,
    pub value: Option<Program>,
    pub settle: Option<Duration>,
    pub missed: Missed,
    pub tz: chrono_tz::Tz,
    /// Fire once, then turn off (SPEC.md §4.2.4).
    pub once: bool,
    /// The page key file, resolved against the config directory (SPEC.md §4.2.6).
    pub page_key_file: Option<PathBuf>,
}

impl CompiledTrigger {
    /// Whether the trigger computes values (fires on change) rather than firing on every wake.
    pub fn has_value(&self) -> bool {
        self.probe.is_some() || self.value.is_some()
    }
}

#[derive(Debug, Clone)]
pub enum CompiledAction {
    Exec {
        argv: Vec<Template>,
        /// An embedded script run by its `#!` interpreter; literal, not a template.
        script: Option<String>,
        stdin: Option<Template>,
        env: Vec<(String, Template)>,
        cwd: Option<Template>,
        timeout: Duration,
    },
    Http {
        method: String,
        url: Template,
        headers: Vec<(String, Template)>,
        body: Option<Template>,
        json: Option<JsonTemplate>,
        conditional: bool,
        timeout: Duration,
    },
    Mcp {
        server: String,
        tool: String,
        args: JsonTemplate,
        timeout: Duration,
    },
    /// `enable:` (true) or `disable:` (false) these triggers; names are literal (no templates).
    Switch {
        enable: bool,
        triggers: Vec<String>,
    },
    /// `emit:` this trigger (a literal name) with `data` (templated; none = `{}`).
    Emit {
        trigger: String,
        data: Option<JsonTemplate>,
    },
}

impl CompiledAction {
    pub fn kind(&self) -> &'static str {
        match self {
            CompiledAction::Exec { .. } => "exec",
            CompiledAction::Http { .. } => "http",
            CompiledAction::Mcp { .. } => "mcp",
            CompiledAction::Switch { enable: true, .. } => "enable",
            CompiledAction::Switch { enable: false, .. } => "disable",
            CompiledAction::Emit { .. } => "emit",
        }
    }

    pub fn timeout(&self) -> Duration {
        match self {
            CompiledAction::Exec { timeout, .. }
            | CompiledAction::Http { timeout, .. }
            | CompiledAction::Mcp { timeout, .. } => *timeout,
            CompiledAction::Switch { .. } | CompiledAction::Emit { .. } => defaults::STEP_TIMEOUT,
        }
    }

    /// The action's string templates (`json`/`args` templates are separate: `json_template`).
    fn templates(&self) -> Box<dyn Iterator<Item = &Template> + '_> {
        match self {
            CompiledAction::Exec { argv, stdin, env, cwd, .. } => {
                Box::new(argv.iter().chain(stdin).chain(env.iter().map(|(_, t)| t)).chain(cwd))
            }
            CompiledAction::Http { url, headers, body, .. } => {
                Box::new(std::iter::once(url).chain(headers.iter().map(|(_, t)| t)).chain(body))
            }
            CompiledAction::Mcp { .. }
            | CompiledAction::Switch { .. }
            | CompiledAction::Emit { .. } => Box::new(std::iter::empty()),
        }
    }

    fn json_template(&self) -> Option<&JsonTemplate> {
        match self {
            CompiledAction::Http { json, .. } => json.as_ref(),
            CompiledAction::Mcp { args, .. } => Some(args),
            CompiledAction::Emit { data, .. } => data.as_ref(),
            CompiledAction::Exec { .. } | CompiledAction::Switch { .. } => None,
        }
    }

    /// What the action's templates read of the context. An exec step without `stdin` also gets
    /// the whole event on stdin; that is not an expression, so it is not counted here.
    pub fn reads(&self) -> Reads {
        let mut r = Reads::Nothing;
        self.templates().for_each(|t| r.merge(&t.reads()));
        if let Some(j) = self.json_template() {
            r.merge(&j.reads());
        }
        r
    }

    /// Whether any template reads the context variable `var` (cheaper than `reads`).
    pub fn uses(&self, var: &str) -> bool {
        self.templates().any(|t| t.uses(var)) || self.json_template().is_some_and(|j| j.uses(var))
    }

    /// Render every template against `ctx`.
    pub fn render<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<ResolvedAction, ExprError> {
        let ctx = ctx.into();
        Ok(match self {
            CompiledAction::Exec { argv, script, stdin, env, cwd, timeout } => {
                ResolvedAction::Exec(ExecSpec {
                    argv: argv.iter().map(|t| t.render(ctx)).collect::<Result<_, _>>()?,
                    script: script.clone(),
                    stdin: stdin.as_ref().map(|t| t.render(ctx)).transpose()?,
                    env: env
                        .iter()
                        .map(|(k, t)| Ok((k.clone(), t.render(ctx)?)))
                        .collect::<Result<_, ExprError>>()?,
                    cwd: cwd.as_ref().map(|t| t.render(ctx)).transpose()?,
                    timeout: Some(*timeout),
                })
            }
            CompiledAction::Http { method, url, headers, body, json, conditional, timeout } => {
                let mut headers: Vec<(String, String)> = headers
                    .iter()
                    .map(|(k, t)| Ok((k.clone(), t.render(ctx)?)))
                    .collect::<Result<_, ExprError>>()?;
                let body = match (json, body) {
                    (Some(j), _) => {
                        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                            headers.push(("Content-Type".into(), "application/json".into()));
                        }
                        Some(j.render(ctx)?.to_string())
                    }
                    (None, Some(b)) => Some(b.render(ctx)?),
                    (None, None) => None,
                };
                ResolvedAction::Http(HttpSpec {
                    method: method.clone(),
                    url: url.render(ctx)?,
                    headers,
                    body,
                    conditional: *conditional,
                    timeout: Some(*timeout),
                })
            }
            CompiledAction::Mcp { server, tool, args, timeout } => ResolvedAction::Mcp(McpSpec {
                server: server.clone(),
                tool: tool.clone(),
                args: args.render(ctx)?,
                timeout: Some(*timeout),
            }),
            CompiledAction::Switch { enable, triggers } => {
                let spec = SwitchSpec { triggers: triggers.clone() };
                if *enable { ResolvedAction::Enable(spec) } else { ResolvedAction::Disable(spec) }
            }
            CompiledAction::Emit { trigger, data } => ResolvedAction::Emit(EmitSpec {
                trigger: trigger.clone(),
                data: match data {
                    Some(d) => d.render(ctx)?,
                    None => Value::Object(Default::default()),
                },
                depth: 0,
            }),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    pub attempts: u32,
    pub backoff: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry { attempts: 1, backoff: Duration::from_secs(1) }
    }
}

#[derive(Debug, Clone)]
pub enum StepKind {
    Action(CompiledAction),
    Parallel(Vec<CompiledStep>),
}

#[derive(Debug, Clone)]
pub struct CompiledStep {
    /// Explicit `id`, or the 1-based position (`"2"`, nested `"2.1"`).
    pub id: String,
    pub gate: Option<Program>,
    pub kind: StepKind,
    pub retry: Retry,
    pub on_error: OnError,
}

impl CompiledStep {
    /// What the step's condition and actions (nested steps included) read of the context.
    pub fn reads(&self) -> Reads {
        let mut r = self.gate.as_ref().map_or(Reads::Nothing, Program::reads);
        match &self.kind {
            StepKind::Action(a) => r.merge(&a.reads()),
            StepKind::Parallel(steps) => steps.iter().for_each(|s| r.merge(&s.reads())),
        }
        r
    }
}

#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub name: String,
    pub hash: String,
    pub spec: RuleSpec,
    pub enabled: bool,
    pub on: Vec<String>,
    pub gate: Option<Program>,
    pub cooldown: Option<Duration>,
    pub concurrency: usize,
    pub overlap: Overlap,
    pub timeout: Option<Duration>,
    pub steps: Vec<CompiledStep>,
    /// The default time zone it was compiled with: `tz` in its expressions (SPEC.md §7).
    pub tz: chrono_tz::Tz,
}

impl CompiledRule {
    /// What the rule's condition and steps read of the context.
    pub fn reads(&self) -> Reads {
        let mut r = self.gate.as_ref().map_or(Reads::Nothing, Program::reads);
        self.steps.iter().for_each(|s| r.merge(&s.reads()));
        r
    }
}

/// Defaults applied while compiling (SPEC.md §5, §6).
pub mod defaults {
    use std::time::Duration;
    pub const STEP_TIMEOUT: Duration = Duration::from_secs(600);
    pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
    pub const STREAM_RESTART: Duration = Duration::from_secs(1);
    pub const QUEUE_MAX: usize = 100;
    /// Rule emits in a row (`emit` steps, `failures`) before the chain is stopped as a loop.
    pub const EMIT_DEPTH_MAX: u32 = 8;
}
