//! MCP server at `/mcp`: streamable HTTP with stateful sessions, server name `firewhen`
//! (SPEC.md §10.3). Results are JSON text plus structured content; failures are tool errors
//! with the REST error body (`{"error", "errors"?, "current_hash"?}`).

use crate::error::control_error;
use crate::rest::{run_limit, strip_etag};
use fw_core::control::{Control, ControlError, Kind, SettingsPatch};
use fw_core::history::{HistoryQuery, RunQuery, RunStatus, StatsQuery};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const INSTRUCTIONS: &str = "\
firewhen fires actions when something happens: when a trigger fires (and a rule's condition \
holds), the rule runs its steps. Configuration is YAML files; the files are the source of truth \
and `put`/`delete` apply at once.

- triggers/<name>.yaml: at most one wake source: `every: 2m`, `cron: \"0 9 * * 1-5\"`, \
`at: <RFC 3339>`, `file: [paths]`, `stream: [argv]` (each stdout line is a wake), or none \
(event-only, fired by `emit`). Optional `if: <CEL>` (checked before the probe), \
`probe: <action>` and `value: <CEL>`: with a probe or value the trigger fires only when the \
value changes (the first value is a baseline). `settle: 6m` debounces; also `missed`, `tz`, \
`poll`, `restart`, `enabled`, `description`. `once: true`: fire once, then turn off (firewhen \
writes `enabled: false` into the file); enabling it again re-arms it.
- rules/<name>.yaml: `on: [triggers]`, `do: [steps]`, optional `if: <CEL>`, `cooldown`, \
`concurrency`, `overlap: queue|drop|replace`, `timeout`, and `templates: {name: text}` (named \
texts, such as prompts, for `stdin: {template: <name>}`; prefer them to long argv). A step is \
one action or `parallel: [steps]`, with optional `id`, `if`, `timeout`, `retry`, \
`on_error: stop|continue`.
- Actions: `exec: [argv]` (+ `stdin` text or `{template: <name>}`, `env`, `cwd`; never a \
shell; config/bin is first on PATH; steps get the event as JSON on stdin), `script: <text>` \
(an embedded script run by its `#!` interpreter, e.g. `#!/bin/sh` or `#!/usr/bin/env python3`; \
not a template: pass values with `env: {NAME: \"{{ expr }}\"}` and read them from the \
environment), `http: {method, url, headers, body, json}`, `mcp: {server, tool, args}`. Steps only: `enable: [triggers]` / `disable: [triggers]` turn \
triggers on or off (their `enabled:` line); `emit: <trigger>` with optional `data: {...}` \
fires a trigger (kind `rule`; a chain stops after 8 emits in a row); names are literal.
- Failed runs: `settings` with `failures: <trigger>` makes firewhen emit that (event-only) \
trigger whenever a run fails or times out, with data {rule, run, status, error, trigger, \
event}; one rule on it can notify the user.
- Expressions are CEL. In scope: `event`, `state.<trigger>` ({value, prev, at, fired}), \
`steps.<id>` ({ok, skipped, exit, status, out, err, json, error, duration_ms}), `wake`, \
`probe`, `now`, `now_ms` (unix seconds/ms), `tz` (the time zone name). CEL's date methods use \
UTC unless given a zone: `timestamp(now).getHours(tz)`. Extra functions: date(t, tz) \
(\"2026-11-27\" in that zone), dur(\"10m\"), json(x), parse_json(s), trim(s), lower(s), \
upper(s). Action strings are templates (`{{ expr }}`), except `script` scripts.
- Names match ^[a-z0-9][a-z0-9_-]{0,63}$. Durations: 500ms, 30s, 2m, 1h30m, 1d.

Workflow: `list`, then `get` a file and pass its `info.hash` as `if_match` to `put`; `test` a \
rule (dry run) before relying on it; `runs` shows what happened. If a rule misbehaves, \
`settings` with `paused: true` stops everything. The web page (`/` on this server, \
http://127.0.0.1:7790/ by default) shows every trigger, rule and run: when the user wants to see \
them, give them that URL. If `settings` shows `web: false`, the user turned the page off: answer \
in the conversation instead, and mention that `settings` with `web: true` turns it on only if \
they ask to see it in a browser. The `firewhen` skill documents the format in full, with \
examples.";

#[derive(Clone)]
pub(crate) struct McpServer {
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    tool_router: ToolRouter<Self>,
}

pub(crate) fn service(
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    config: StreamableHttpServerConfig,
) -> StreamableHttpService<McpServer, LocalSessionManager> {
    let server = McpServer { ctl, hist, tool_router: McpServer::tool_router() };
    StreamableHttpService::new(move || Ok(server.clone()), Default::default(), config)
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum KindArg {
    #[serde(alias = "triggers")]
    Trigger,
    #[serde(alias = "rules")]
    Rule,
}

impl From<KindArg> for Kind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Trigger => Kind::Trigger,
            KindArg::Rule => Kind::Rule,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetArgs {
    /// `trigger` or `rule`.
    kind: KindArg,
    /// Object name: the file stem, e.g. `deploy` for `rules/deploy.yaml`.
    name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PutArgs {
    /// `trigger` or `rule`.
    kind: KindArg,
    /// Object name (file stem); must match `^[a-z0-9][a-z0-9_-]{0,63}$`.
    name: String,
    /// The complete YAML text of the file; it is stored exactly as given.
    yaml: String,
    /// `info.hash` from `get`: the write fails with `current_hash` if the file changed since.
    /// Omit to create a file or overwrite unconditionally.
    if_match: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteArgs {
    /// `trigger` or `rule`.
    kind: KindArg,
    /// Object name (file stem).
    name: String,
    /// `info.hash` from `get`: the delete fails if the file changed since.
    if_match: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TestArgs {
    /// Rule name.
    rule: String,
    /// Event to test with: `{trigger?, value?, prev?, data?}`, with at least one of trigger,
    /// value or data (any other JSON becomes `data`). Omit for a synthetic test event.
    event: Option<Value>,
    /// Really run the steps (ignoring cooldown and the rule's `if`) and record the run.
    /// Default false: a dry run that only evaluates conditions and renders actions.
    execute: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EmitArgs {
    /// Trigger name.
    trigger: String,
    /// JSON that becomes the wake's `data` (default `{}`).
    payload: Option<Value>,
    /// A duration (`30s`, at most `5m`): answer once the event's runs have ended, with each
    /// run's status and last step's output in `runs`.
    wait: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StatusArg {
    Running,
    Ok,
    Failed,
    Skipped,
    Dropped,
    Cancelled,
    TimedOut,
}

impl From<StatusArg> for RunStatus {
    fn from(s: StatusArg) -> Self {
        match s {
            StatusArg::Running => RunStatus::Running,
            StatusArg::Ok => RunStatus::Ok,
            StatusArg::Failed => RunStatus::Failed,
            StatusArg::Skipped => RunStatus::Skipped,
            StatusArg::Dropped => RunStatus::Dropped,
            StatusArg::Cancelled => RunStatus::Cancelled,
            StatusArg::TimedOut => RunStatus::TimedOut,
        }
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct RunsArgs {
    /// A run id: return that run's detail (event, steps with output, the rule as it ran).
    id: Option<i64>,
    /// Only this rule.
    rule: Option<String>,
    /// Only runs with this status (run list only).
    status: Option<StatusArg>,
    /// Only runs (or stats) since this time, unix milliseconds. Stats default: the last 24 h.
    since_ms: Option<i64>,
    /// Maximum runs to return: default 50, max 500.
    limit: Option<u32>,
    /// Return per rule and per trigger stats (count, failures, p50/p95/max duration, queue time)
    /// instead of runs.
    stats: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct SettingsArgs {
    /// The emergency stop: true stops every trigger and running rule until set back to false.
    paused: Option<bool>,
    /// Serve the web page (true) or not (false); the API and MCP work either way.
    web: Option<bool>,
    /// History cap: a size such as "5GB" (at least 1MB), or a number of bytes.
    history_max_bytes: Option<Value>,
    /// A trigger firewhen emits when a run fails or times out, with {rule, run, status, error,
    /// trigger, event} as its data; "" stops it. The trigger must exist.
    failures: Option<String>,
}

fn ok_json<T: Serialize>(v: &T) -> CallToolResult {
    match serde_json::to_value(v) {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => CallToolResult::structured_error(json!({ "error": format!("internal: {e}") })),
    }
}

fn err_result(body: Value) -> CallToolResult {
    CallToolResult::structured_error(body)
}

fn control_err(e: ControlError) -> CallToolResult {
    err_result(control_error(&e).1)
}

fn result<T: Serialize>(r: Result<T, ControlError>) -> CallToolResult {
    match r {
        Ok(v) => ok_json(&v),
        Err(e) => control_err(e),
    }
}

/// Run a synchronous call off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CallToolResult> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| err_result(json!({ "error": format!("internal: {e}") })))
}

#[tool_router]
impl McpServer {
    #[tool(
        name = "list",
        description = "List every trigger and rule: file info (valid, error, running version hash, \
                       description) and live status (wake, next wake, current value, last fired; \
                       rules: active and queued runs, last run and status, cooldown)."
    )]
    async fn tool_list(&self) -> CallToolResult {
        let ctl = self.ctl.clone();
        match blocking(move || ctl.list()).await {
            Ok(listing) => ok_json(&listing),
            Err(e) => e,
        }
    }

    #[tool(
        name = "get",
        description = "Read one trigger or rule file: its YAML `text` and `info` (validity, error, \
                       running version). Pass `info.hash` as `if_match` to put/delete."
    )]
    async fn tool_get(&self, Parameters(a): Parameters<GetArgs>) -> CallToolResult {
        let ctl = self.ctl.clone();
        match blocking(move || ctl.get(a.kind.into(), &a.name)).await {
            Ok(r) => result(r),
            Err(e) => e,
        }
    }

    #[tool(
        name = "put",
        description = "Create or replace a trigger or rule file with the given YAML; it applies \
                       at once. Returns `info`, `created` and `warnings` (e.g. unknown triggers in \
                       `on:`). Invalid YAML fails with `errors` and changes nothing; a stale \
                       `if_match` fails with `current_hash`."
    )]
    async fn tool_put(&self, Parameters(a): Parameters<PutArgs>) -> CallToolResult {
        let if_match = a.if_match.as_deref().and_then(strip_etag);
        result(self.ctl.put(a.kind.into(), &a.name, &a.yaml, if_match.as_deref()).await)
    }

    #[tool(
        name = "delete",
        description = "Delete a trigger or rule file; it leaves the running config at once. \
                       Returns {deleted: true}."
    )]
    async fn tool_delete(&self, Parameters(a): Parameters<DeleteArgs>) -> CallToolResult {
        let if_match = a.if_match.as_deref().and_then(strip_etag);
        result(
            self.ctl
                .delete(a.kind.into(), &a.name, if_match.as_deref())
                .await
                .map(|()| json!({ "deleted": true })),
        )
    }

    #[tool(
        name = "test",
        description = "Test a rule. Default: a dry run that evaluates the rule's `if` and each \
                       step's `if` and renders every action without running anything (gates that \
                       depend on step results are best effort). With `execute: true` the steps \
                       really run, ignoring cooldown and the rule's `if`, and the run is recorded \
                       in history (see `run_id`)."
    )]
    async fn tool_test(&self, Parameters(a): Parameters<TestArgs>) -> CallToolResult {
        result(self.ctl.test(&a.rule, a.event, a.execute.unwrap_or(false)).await)
    }

    #[tool(
        name = "emit",
        description = "Wake a trigger by hand; `payload` (default {}) becomes `wake.data`. The \
                       wake goes through the trigger's `if`, probe and `settle` like any other: \
                       without a probe or value it fires, with one it fires only if the value \
                       changes. `fired` says whether it fired; `note` explains why not."
    )]
    async fn tool_emit(&self, Parameters(a): Parameters<EmitArgs>) -> CallToolResult {
        let wait = match a.wait.as_deref().map(crate::page::parse_wait).transpose() {
            Ok(wait) => wait,
            Err(e) => return control_err(ControlError::BadRequest(e)),
        };
        result(self.ctl.emit(&a.trigger, a.payload.unwrap_or_else(|| json!({})), wait).await)
    }

    #[tool(
        name = "settings",
        description = "The service's status and settings. With no arguments: the status (paused, \
                       web, listen address, events fired, history size and cap, MCP servers). \
                       With `paused`, `web`, `history_max_bytes` or `failures`: write them to \
                       firewhen.yaml, apply them at once, and return the new status. \
                       `paused: true` is the emergency stop; `web: false` stops serving the web \
                       page; `failures: <trigger>` emits that trigger whenever a run fails."
    )]
    async fn tool_settings(&self, Parameters(a): Parameters<SettingsArgs>) -> CallToolResult {
        let patch = SettingsPatch {
            history_max_bytes: a.history_max_bytes,
            paused: a.paused,
            web: a.web,
            failures: a.failures.map(|f| Some(f.trim().to_string()).filter(|f| !f.is_empty())),
        };
        if patch == SettingsPatch::default() {
            let ctl = self.ctl.clone();
            return match blocking(move || ctl.status()).await {
                Ok(status) => ok_json(&status),
                Err(e) => e,
            };
        }
        result(self.ctl.set_settings(patch).await)
    }

    #[tool(
        name = "runs",
        description = "Run history. With `id`: that run's detail (event, step attempts with exit \
                       codes and output, the rule text as it ran). With `stats: true`: per rule \
                       and per trigger count, failures, p50/p95/max/mean duration and mean queue \
                       time (default the last 24 h). Otherwise: recent runs, filtered by `rule`, \
                       `status` and `since_ms`; `limit` default 50, max 500."
    )]
    async fn tool_runs(&self, Parameters(a): Parameters<RunsArgs>) -> CallToolResult {
        let hist = self.hist.clone();
        let r = if let Some(id) = a.id {
            blocking(move || {
                hist.run(id).map(|d| match d {
                    Some(d) => ok_json(&d),
                    None => err_result(json!({ "error": format!("not found: run {id}") })),
                })
            })
            .await
        } else if a.stats.unwrap_or(false) {
            let q =
                StatsQuery { rule: a.rule, trigger: None, since_ms: a.since_ms, until_ms: None };
            blocking(move || hist.stats(&q).map(|s| ok_json(&s))).await
        } else {
            let q = RunQuery {
                rule: a.rule,
                status: a.status.map(Into::into),
                since_ms: a.since_ms,
                until_ms: None,
                before_id: None,
                limit: Some(run_limit(a.limit)),
            };
            blocking(move || hist.runs(&q).map(|r| ok_json(&r))).await
        };
        match r {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => err_result(json!({ "error": e.to_string() })),
            Err(e) => e,
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("firewhen", fw_core::VERSION))
            .with_instructions(INSTRUCTIONS)
    }
}
