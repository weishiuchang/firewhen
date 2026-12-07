//! Validation and compilation of parsed specs into `fw_core::compiled` objects (SPEC.md §4–§7).

use crate::parse::Parsed;
use crate::settings::{is_http_url, is_token};
use chrono::{DateTime, LocalResult, NaiveDateTime, TimeZone};
use fw_core::compiled::{
    CompiledAction, CompiledRule, CompiledStep, CompiledTrigger, Retry, StepKind, Wake, defaults,
};
use fw_core::expr::{JsonTemplate, Program, Template};
use fw_core::spec::{ActionSpec, RetrySpec, RuleSpec, StdinSpec, StepSpec, TriggerSpec};
use fw_core::util::{content_hash, valid_name};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The variables in scope in expressions (SPEC.md §7).
const CONTEXT_VARS: [&str; 8] = ["event", "state", "steps", "wake", "probe", "now", "now_ms", "tz"];

/// What compilation depends on besides the file itself.
pub(crate) struct Env<'a> {
    /// Canonical config directory.
    pub root: &'a Path,
    /// Default time zone (`effective_tz`).
    pub tz: chrono_tz::Tz,
    /// Configured MCP server names (unknown ones are warnings).
    pub mcp_servers: &'a BTreeSet<String>,
    /// Known trigger names (unknown `on:` names are warnings).
    pub triggers: &'a BTreeSet<String>,
}

pub(crate) fn hash_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| content_hash(&b))
}

#[derive(Debug, Clone)]
pub(crate) enum Compiled {
    Trigger(Arc<CompiledTrigger>),
    Rule(Arc<CompiledRule>),
}

impl Compiled {
    pub(crate) fn hash(&self) -> &str {
        match self {
            Compiled::Trigger(t) => &t.hash,
            Compiled::Rule(r) => &r.hash,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        match self {
            Compiled::Trigger(t) => t.enabled,
            Compiled::Rule(r) => r.enabled,
        }
    }

    pub(crate) fn description(&self) -> Option<&str> {
        match self {
            Compiled::Trigger(t) => t.spec.description.as_deref(),
            Compiled::Rule(r) => r.spec.description.as_deref(),
        }
    }
}

/// Result of compiling one object.
pub(crate) struct Outcome {
    pub result: Result<Compiled, Vec<String>>,
    pub warnings: Vec<String>,
    /// Compiled against the default time zone: a trigger without a `tz` of its own, or a rule.
    pub uses_default_tz: bool,
}

pub(crate) fn compile(name: &str, hash: &str, parsed: &Parsed, env: &Env<'_>) -> Outcome {
    let mut cx = Cx {
        env,
        errors: Vec::new(),
        warnings: Vec::new(),
        templates: None,
        used: BTreeSet::new(),
    };
    let (compiled, uses_default_tz) = match parsed {
        Parsed::Trigger(spec) => {
            let t = cx.trigger(name, hash, spec);
            (t.map(|t| Compiled::Trigger(Arc::new(t))), spec.tz.is_none())
        }
        Parsed::Rule(spec) => {
            (cx.rule(name, hash, spec).map(|r| Compiled::Rule(Arc::new(r))), true)
        }
    };
    let result = match compiled {
        Some(c) if cx.errors.is_empty() => Ok(c),
        _ => Err(cx.errors),
    };
    Outcome { result, warnings: cx.warnings, uses_default_tz }
}

#[derive(Clone, Copy)]
enum Use {
    Probe,
    Step,
}

struct Cx<'e, 'a> {
    env: &'e Env<'a>,
    errors: Vec<String>,
    warnings: Vec<String>,
    /// The rule's `templates` (None while compiling a trigger); a template that failed to
    /// compile maps to None, its error already reported.
    templates: Option<BTreeMap<String, Option<Template>>>,
    /// Names in `templates` that a step uses.
    used: BTreeSet<String>,
}

impl Cx<'_, '_> {
    fn err(&mut self, at: &str, msg: impl AsRef<str>) {
        self.errors.push(format!("{at}: {}", msg.as_ref()));
    }

    fn program(&mut self, at: &str, src: Option<&String>) -> Option<Program> {
        let src = src?;
        Program::compile(src).map_err(|e| self.err(at, e.to_string())).ok()
    }

    fn template(&mut self, at: &str, src: &str) -> Option<Template> {
        Template::parse(src).map_err(|e| self.err(at, e.to_string())).ok()
    }

    fn json_template(&mut self, at: &str, v: &Value) -> Option<JsonTemplate> {
        JsonTemplate::parse(v).map_err(|e| self.err(at, e.to_string())).ok()
    }

    /// A duration that must be > 0 when given.
    fn positive(&mut self, at: &str, d: Option<Duration>) -> Option<Duration> {
        match d {
            Some(d) if d.is_zero() => {
                self.err(at, "must be greater than 0");
                None
            }
            d => d,
        }
    }

    fn tz(&mut self, s: Option<&String>) -> chrono_tz::Tz {
        match s {
            None => self.env.tz,
            Some(s) => s.trim().parse().unwrap_or_else(|_| {
                self.err("tz", format!("unknown time zone `{s}` (example: Europe/London)"));
                self.env.tz
            }),
        }
    }

    fn trigger(&mut self, name: &str, hash: &str, s: &TriggerSpec) -> Option<CompiledTrigger> {
        let tz = self.tz(s.tz.as_ref());
        let sources: Vec<&str> = [
            ("every", s.every.is_some()),
            ("cron", s.cron.is_some()),
            ("at", s.at.is_some()),
            ("file", s.file.is_some()),
            ("stream", s.stream.is_some()),
        ]
        .into_iter()
        .filter_map(|(n, set)| set.then_some(n))
        .collect();
        if sources.len() > 1 {
            self.err("trigger", format!("at most one wake source, found {}", sources.join(", ")));
        }
        let wake = if let Some(d) = s.every {
            self.positive("every", Some(d.0)).map(Wake::Every)
        } else if let Some(c) = &s.cron {
            self.cron(c).map(Wake::Cron)
        } else if let Some(a) = &s.at {
            self.at(a, tz).map(Wake::At)
        } else if let Some(f) = &s.file {
            let paths = self.file_paths(&f.to_vec());
            let poll = self.positive("poll", s.poll.map(|d| d.0));
            Some(Wake::File { paths, poll })
        } else if let Some(argv) = &s.stream {
            if argv.first().is_none_or(|a| a.trim().is_empty()) {
                self.err("stream", "needs a command: [program, args…]");
            }
            let restart = self.positive("restart", s.restart.map(|d| d.0));
            Some(Wake::Stream {
                argv: argv.clone(),
                restart: restart.unwrap_or(defaults::STREAM_RESTART),
            })
        } else {
            Some(Wake::Manual)
        };
        let is_time = s.every.is_some() || s.cron.is_some() || s.at.is_some();
        if s.poll.is_some() && s.file.is_none() {
            self.err("poll", "only for file triggers");
        }
        if s.restart.is_some() && s.stream.is_none() {
            self.err("restart", "only for stream triggers");
        }
        if s.missed.is_some() && !is_time {
            self.err("missed", "only for time triggers (every, cron, at)");
        }
        let gate = self.program("if", s.if_.as_ref());
        let value = self.program("value", s.value.as_ref());
        let probe = s.probe.as_ref().and_then(|p| self.action("probe", p, Use::Probe));
        let settle = self.positive("settle", s.settle.map(|d| d.0));
        let page_key_file = s.page_key_file.as_deref().and_then(|p| {
            if p.trim().is_empty() {
                self.err("page_key_file", "empty path");
                return None;
            }
            Some(self.config_path(p))
        });
        Some(CompiledTrigger {
            name: name.to_string(),
            hash: hash.to_string(),
            spec: s.clone(),
            enabled: s.enabled.unwrap_or(true),
            wake: wake?,
            gate,
            probe,
            value,
            settle,
            missed: s.missed.unwrap_or_default(),
            tz,
            once: s.once.unwrap_or(false),
            page_key_file,
        })
    }

    /// A path from the config file: relative ones are from the config directory.
    fn config_path(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() { path.to_path_buf() } else { self.env.root.join(path) }
    }

    /// 5 fields, or 6 with seconds first.
    fn cron(&mut self, c: &str) -> Option<String> {
        let c = c.trim();
        let fields = c.split_whitespace().count();
        if !(5..=6).contains(&fields) {
            self.err(
                "cron",
                format!("`{c}` has {fields} fields; expected 5, or 6 with seconds first"),
            );
            return None;
        }
        let parser = croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Optional)
            .build();
        match parser.parse(c) {
            Ok(_) => Some(c.to_string()),
            Err(e) => {
                self.err("cron", format!("`{c}`: {e}"));
                None
            }
        }
    }

    /// RFC 3339, or `YYYY-MM-DD HH:MM[:SS]` (a `T` separator works too) in `tz`.
    fn at(&mut self, a: &str, tz: chrono_tz::Tz) -> Option<i64> {
        let a = a.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(a) {
            return Some(dt.timestamp_millis());
        }
        let local = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
            .iter()
            .find_map(|f| NaiveDateTime::parse_from_str(a, f).ok());
        let Some(naive) = local else {
            self.err("at", format!("`{a}` is not RFC 3339 or `YYYY-MM-DD HH:MM[:SS]`"));
            return None;
        };
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => Some(dt.timestamp_millis()),
            LocalResult::None => {
                self.err("at", format!("`{a}` does not exist in {tz} (clock change)"));
                None
            }
        }
    }

    fn file_paths(&mut self, paths: &[String]) -> Vec<PathBuf> {
        if paths.is_empty() {
            self.err("file", "needs at least one path");
        }
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            if p.trim().is_empty() {
                self.err("file", "empty path");
                continue;
            }
            out.push(self.config_path(p));
        }
        out
    }

    fn action(&mut self, at: &str, a: &ActionSpec, use_: Use) -> Option<CompiledAction> {
        let kinds: Vec<&str> = [
            ("exec", a.exec.is_some()),
            ("script", a.script.is_some()),
            ("http", a.http.is_some()),
            ("mcp", a.mcp.is_some()),
        ]
        .into_iter()
        .filter_map(|(n, set)| set.then_some(n))
        .collect();
        match kinds.len() {
            0 => self.err(
                at,
                match use_ {
                    Use::Probe => "needs one of exec, script, http or mcp",
                    Use::Step => "needs one of exec, script, http, mcp, enable, disable or emit",
                },
            ),
            1 => {}
            _ => self.err(
                at,
                format!("exactly one of exec, script, http, mcp (found {})", kinds.join(", ")),
            ),
        }
        if a.exec.is_none()
            && a.script.is_none()
            && (a.stdin.is_some() || !a.env.is_empty() || a.cwd.is_some())
        {
            self.err(at, "stdin, env and cwd are only for exec and script");
        }
        let default_timeout = match use_ {
            Use::Probe => defaults::PROBE_TIMEOUT,
            Use::Step => defaults::STEP_TIMEOUT,
        };
        let timeout = self
            .positive(&format!("{at}: timeout"), a.timeout.map(|d| d.0))
            .unwrap_or(default_timeout);
        if kinds.len() != 1 {
            return None;
        }
        if let Some(argv) = &a.exec {
            return self.exec(at, argv, a, timeout);
        }
        if let Some(script) = &a.script {
            return self.script(at, script, a, timeout);
        }
        if let Some(h) = &a.http {
            let at = format!("{at}: http");
            let method = h.method.as_deref().unwrap_or("GET").trim().to_ascii_uppercase();
            if !is_token(&method) {
                self.err(&at, format!("invalid method `{method}`"));
            }
            let url = self.template(&format!("{at}.url"), &h.url);
            if let Some(text) = url.as_ref().and_then(|u| u.static_text())
                && !is_http_url(text)
            {
                self.err(
                    &format!("{at}.url"),
                    format!("`{text}` is not an http:// or https:// URL"),
                );
            }
            let mut headers = Vec::with_capacity(h.headers.len());
            for (k, v) in &h.headers {
                if !is_token(k) {
                    self.err(&format!("{at}.headers"), format!("invalid header name `{k}`"));
                }
                if let Some(t) = self.template(&format!("{at}.headers.{k}"), v) {
                    headers.push((k.clone(), t));
                }
            }
            if h.body.is_some() && h.json.is_some() {
                self.err(&at, "body and json are exclusive");
            }
            let body = h.body.as_ref().and_then(|b| self.template(&format!("{at}.body"), b));
            let json = h.json.as_ref().and_then(|j| self.json_template(&format!("{at}.json"), j));
            let conditional = h.conditional.unwrap_or(matches!(use_, Use::Probe));
            return Some(CompiledAction::Http {
                method,
                url: url?,
                headers,
                body,
                json,
                conditional,
                timeout,
            });
        }
        let m = a.mcp.as_ref()?;
        let at = format!("{at}: mcp");
        if m.server.trim().is_empty() {
            self.err(&format!("{at}.server"), "empty");
        } else if !self.env.mcp_servers.contains(&m.server) {
            self.warnings.push(format!("{at}.server: `{}` is not in mcp_servers", m.server));
        }
        if m.tool.trim().is_empty() {
            self.err(&format!("{at}.tool"), "empty");
        }
        let args = m.args.clone().unwrap_or_else(|| Value::Object(Default::default()));
        if !args.is_object() {
            self.err(&format!("{at}.args"), "must be a mapping");
            return None;
        }
        let args = self.json_template(&format!("{at}.args"), &args)?;
        Some(CompiledAction::Mcp { server: m.server.clone(), tool: m.tool.clone(), args, timeout })
    }

    fn exec(
        &mut self,
        at: &str,
        argv: &[String],
        a: &ActionSpec,
        timeout: Duration,
    ) -> Option<CompiledAction> {
        let at = format!("{at}: exec");
        if argv.first().is_none_or(|p| p.trim().is_empty()) {
            self.err(&at, "needs a command: [program, args…]");
        }
        let argv: Vec<Option<Template>> =
            argv.iter().enumerate().map(|(i, s)| self.template(&format!("{at}[{i}]"), s)).collect();
        let argv = argv.into_iter().collect::<Option<Vec<_>>>();
        self.process(&at, argv, None, a, timeout)
    }

    /// `script:` is run as a file by its `#!` interpreter, as is: it is not a template, so event
    /// data can't become code in it. Values come in through `env` (whose values are templates) or
    /// the event on stdin (SPEC.md §6.1.1).
    fn script(
        &mut self,
        at: &str,
        script: &str,
        a: &ActionSpec,
        timeout: Duration,
    ) -> Option<CompiledAction> {
        let at = format!("{at}: script");
        if script.trim().is_empty() {
            self.err(&at, "needs a script");
        } else if !script.starts_with("#!") {
            self.err(
                &at,
                "needs a shebang on its first line, e.g. `#!/bin/sh` or `#!/usr/bin/env python3`",
            );
        } else if Template::parse(script).is_ok_and(|t| CONTEXT_VARS.iter().any(|v| t.uses(v))) {
            // `{{ … }}` reading firewhen's variables was meant as a template; other `{{ }}`
            // (Go templates for docker or kubectl, a Python dict) is the script's own.
            self.warnings.push(format!(
                "{at}: {{{{ … }}}} is not expanded in scripts; pass the value through env: \
                 {{NAME: \"{{{{ … }}}}\"}} and use it in the script"
            ));
        }
        self.process(&at, None, Some(script.to_string()), a, timeout)
    }

    /// The parts `exec` and `script` share: `stdin`, `env` and `cwd`.
    fn process(
        &mut self,
        at: &str,
        argv: Option<Vec<Template>>,
        script: Option<String>,
        a: &ActionSpec,
        timeout: Duration,
    ) -> Option<CompiledAction> {
        let stdin = match &a.stdin {
            None => None,
            Some(StdinSpec::Text(t)) => self.template(&format!("{at}: stdin"), t),
            Some(StdinSpec::Template(t)) => {
                self.inline_template(&format!("{at}: stdin.template"), t.template.trim())
            }
        };
        let mut env = Vec::with_capacity(a.env.len());
        for (k, v) in &a.env {
            if k.is_empty() || k.contains(['=', '\0']) {
                self.err(&format!("{at}: env"), format!("invalid variable name `{k}`"));
            }
            if let Some(t) = self.template(&format!("{at}: env.{k}"), v) {
                env.push((k.clone(), t));
            }
        }
        let cwd = a.cwd.as_ref().and_then(|c| self.template(&format!("{at}: cwd"), c));
        Some(CompiledAction::Exec {
            argv: argv.unwrap_or_default(),
            script,
            stdin,
            env,
            cwd,
            timeout,
        })
    }

    /// A rule's `templates`, each compiled once, so a broken one shows even when no step uses it.
    fn inline_templates(&mut self, specs: &BTreeMap<String, String>) {
        let mut out = BTreeMap::new();
        for (name, text) in specs {
            if !valid_step_id(name) {
                self.err(
                    "templates",
                    format!("invalid name `{name}` (letters, digits, _ . -; at most 64)"),
                );
                continue;
            }
            out.insert(name.clone(), self.template(&format!("templates.{name}"), text));
        }
        self.templates = Some(out);
    }

    /// `{template: <name>}`: one of the rule's own `templates`.
    fn inline_template(&mut self, at: &str, name: &str) -> Option<Template> {
        if name.is_empty() {
            self.err(at, "needs a template name");
            return None;
        }
        match self.templates.as_ref().map(|t| t.get(name).cloned()) {
            None => {
                self.err(at, format!("`{name}`: only rules have templates; give stdin as text"));
                None
            }
            Some(None) => {
                self.err(at, format!("no template `{name}` in this rule's templates"));
                None
            }
            Some(Some(t)) => {
                self.used.insert(name.to_string());
                t
            }
        }
    }

    fn rule(&mut self, name: &str, hash: &str, s: &RuleSpec) -> Option<CompiledRule> {
        let mut on: Vec<String> = Vec::new();
        for t in s.on.to_vec() {
            if !valid_name(&t) {
                self.err("on", format!("invalid trigger name `{t}`"));
            } else if !on.contains(&t) {
                if !self.env.triggers.contains(&t) {
                    self.warnings.push(format!("on: unknown trigger `{t}`"));
                }
                on.push(t);
            }
        }
        if on.is_empty() && !self.errors.iter().any(|e| e.starts_with("on:")) {
            self.err("on", "needs at least one trigger");
        }
        let gate = self.program("if", s.if_.as_ref());
        let cooldown = self.positive("cooldown", s.cooldown.map(|d| d.0));
        let timeout = self.positive("timeout", s.timeout.map(|d| d.0));
        let concurrency = s.concurrency.unwrap_or(1);
        if concurrency == 0 {
            self.err("concurrency", "must be at least 1");
        }
        if s.steps.is_empty() {
            self.err("do", "needs at least one step");
        }
        self.inline_templates(&s.templates);
        let mut ids = HashSet::new();
        let steps = self.steps(&s.steps, "", &mut ids);
        for name in s.templates.keys() {
            if valid_step_id(name) && !self.used.contains(name) {
                self.warnings.push(format!("templates.{name}: not used by any step"));
            }
        }
        Some(CompiledRule {
            name: name.to_string(),
            hash: hash.to_string(),
            spec: s.clone(),
            enabled: s.enabled.unwrap_or(true),
            on,
            gate,
            cooldown,
            concurrency,
            overlap: s.overlap.unwrap_or_default(),
            timeout,
            steps: steps?,
            tz: self.env.tz,
        })
    }

    fn steps(
        &mut self,
        specs: &[StepSpec],
        prefix: &str,
        ids: &mut HashSet<String>,
    ) -> Option<Vec<CompiledStep>> {
        let mut out = Vec::with_capacity(specs.len());
        let mut ok = true;
        for (i, s) in specs.iter().enumerate() {
            let pos =
                if prefix.is_empty() { (i + 1).to_string() } else { format!("{prefix}.{}", i + 1) };
            match self.step(s, &pos, ids) {
                Some(step) => out.push(step),
                None => ok = false,
            }
        }
        ok.then_some(out)
    }

    fn step(&mut self, s: &StepSpec, pos: &str, ids: &mut HashSet<String>) -> Option<CompiledStep> {
        let at = format!("step {pos}");
        let id = match &s.id {
            Some(id) => {
                if !valid_step_id(id) {
                    self.err(
                        &at,
                        format!("invalid id `{id}` (letters, digits, _ . -; at most 64)"),
                    );
                }
                id.clone()
            }
            None => pos.to_string(),
        };
        if !ids.insert(id.clone()) {
            self.err(&at, format!("duplicate step id `{id}`"));
        }
        let gate = self.program(&format!("{at}: if"), s.if_.as_ref());
        let switch = s.enable.is_some() || s.disable.is_some();
        let emit = s.emit.is_some();
        let has_action = s.exec.is_some()
            || s.script.is_some()
            || s.http.is_some()
            || s.mcp.is_some()
            || switch
            || emit;
        if s.data.is_some() && !emit {
            self.err(&at, "data belongs to an emit step");
        }
        let kind = match &s.parallel {
            Some(_) if has_action => {
                self.err(&at, "a step is either an action or a parallel group, not both");
                None
            }
            Some(children) => {
                if children.is_empty() {
                    self.err(&format!("{at}: parallel"), "needs at least one step");
                }
                if s.stdin.is_some() || !s.env.is_empty() || s.cwd.is_some() || s.timeout.is_some()
                {
                    self.err(
                        &at,
                        "stdin, env, cwd and timeout belong on the steps inside parallel",
                    );
                }
                self.steps(children, pos, ids).map(StepKind::Parallel)
            }
            None if switch => self.switch(&at, s).map(StepKind::Action),
            None if emit => self.emit(&at, s).map(StepKind::Action),
            None => self.action(&at, &s.action(), Use::Step).map(StepKind::Action),
        };
        let retry = match &s.retry {
            None => Retry::default(),
            Some(RetrySpec::Attempts(n)) => Retry { attempts: *n, ..Retry::default() },
            Some(RetrySpec::Full(f)) => Retry {
                attempts: f.attempts,
                backoff: f.backoff.map_or(Retry::default().backoff, |d| d.0),
            },
        };
        if retry.attempts == 0 {
            self.err(&format!("{at}: retry"), "attempts must be at least 1");
        }
        Some(CompiledStep {
            id,
            gate,
            kind: kind?,
            retry,
            on_error: s.on_error.unwrap_or_default(),
        })
    }
}

impl Cx<'_, '_> {
    /// `enable: [triggers]` or `disable: [triggers]`: literal names; unknown ones are warnings
    /// (like `on:`), since the trigger may be created after the rule.
    fn switch(&mut self, at: &str, s: &StepSpec) -> Option<CompiledAction> {
        let (enable, names, key) = match (&s.enable, &s.disable) {
            (Some(n), None) => (true, n.to_vec(), "enable"),
            (None, Some(n)) => (false, n.to_vec(), "disable"),
            _ => {
                self.err(at, "a step has either enable or disable, not both");
                return None;
            }
        };
        if s.exec.is_some()
            || s.script.is_some()
            || s.http.is_some()
            || s.mcp.is_some()
            || s.emit.is_some()
        {
            self.err(
                at,
                format!(
                    "{key} is a step of its own, not combined with exec, script, http, mcp or emit"
                ),
            );
            return None;
        }
        if s.stdin.is_some() || !s.env.is_empty() || s.cwd.is_some() || s.timeout.is_some() {
            self.err(at, format!("stdin, env, cwd and timeout don't apply to {key}"));
        }
        let at = format!("{at}: {key}");
        if names.is_empty() {
            self.err(&at, "needs at least one trigger name");
        }
        let mut triggers: Vec<String> = Vec::with_capacity(names.len());
        for n in names {
            if !valid_name(&n) {
                self.err(
                    &at,
                    format!("invalid trigger name `{n}` (names are literal, no templates)"),
                );
            } else if !triggers.contains(&n) {
                if !self.env.triggers.contains(&n) {
                    self.warnings.push(format!("{at}: unknown trigger `{n}`"));
                }
                triggers.push(n);
            }
        }
        Some(CompiledAction::Switch { enable, triggers })
    }

    /// `emit: trigger` with optional `data:`: a literal name (unknown ones are warnings, as in
    /// `on:`); `data` is any JSON value, its strings templates.
    fn emit(&mut self, at: &str, s: &StepSpec) -> Option<CompiledAction> {
        if s.exec.is_some() || s.script.is_some() || s.http.is_some() || s.mcp.is_some() {
            self.err(at, "emit is a step of its own, not combined with exec, script, http or mcp");
            return None;
        }
        if s.stdin.is_some() || !s.env.is_empty() || s.cwd.is_some() || s.timeout.is_some() {
            self.err(at, "stdin, env, cwd and timeout don't apply to emit");
        }
        let name = s.emit.as_deref().unwrap_or_default();
        let at = format!("{at}: emit");
        if !valid_name(name) {
            self.err(
                &at,
                format!("invalid trigger name `{name}` (names are literal, no templates)"),
            );
        } else if !self.env.triggers.contains(name) {
            self.warnings.push(format!("{at}: unknown trigger `{name}`"));
        }
        let data = match &s.data {
            Some(v) => Some(self.json_template(&format!("{at}: data"), v)?),
            None => None,
        };
        Some(CompiledAction::Emit { trigger: name.to_string(), data })
    }
}

/// Explicit step ids: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}`.
fn valid_step_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(c))
}
