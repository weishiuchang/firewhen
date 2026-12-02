//! The operations behind REST, MCP, the web page and the CLI (SPEC.md §10).
//! Implemented by the `firewhen` crate; the API crate only translates HTTP/MCP to these calls.

use crate::action::{ActionResult, ResolvedAction};
use crate::history::{EventRecord, ProbeRecord, RunStatus, RunSummary, StepRecord, StoreStatus};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Trigger,
    Rule,
}

impl Kind {
    /// Config sub-directory and REST path segment.
    pub fn dir(&self) -> &'static str {
        match self {
            Kind::Trigger => "triggers",
            Kind::Rule => "rules",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Trigger => "trigger",
            Kind::Rule => "rule",
        }
    }

    /// Accepts `trigger`, `triggers`, `rule`, `rules`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "trigger" | "triggers" => Some(Kind::Trigger),
            "rule" | "rules" => Some(Kind::Rule),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectInfo {
    pub kind: Kind,
    pub name: String,
    pub path: String,
    /// Hash of the file on disk now (None when the file is gone).
    pub hash: Option<String>,
    pub enabled: bool,
    /// The file on disk parses and validates.
    pub valid: bool,
    pub error: Option<String>,
    /// Hash of the version in effect (the last valid one); None when nothing runs.
    pub running_hash: Option<String>,
    pub description: Option<String>,
}

/// An example object to start a new one from (`GET /api/templates`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Template {
    pub kind: Kind,
    pub name: String,
    pub description: Option<String>,
    /// Triggers: the type, as in `TriggerStatus.source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Triggers: it has a probe (fires when a value changes).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe: bool,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectFile {
    pub info: ObjectInfo,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriggerStatus {
    pub name: String,
    /// e.g. `every 2m`, `cron 0 9 * * 1-5`, `file /data/x`, `stream notifyutil …`, `event`.
    pub wake: String,
    /// Its type: `every`, `cron`, `at`, `file`, `stream` or `event` (event-only).
    pub source: String,
    pub next_ms: Option<i64>,
    pub last_wake_ms: Option<i64>,
    pub last_fired_ms: Option<i64>,
    pub value: Option<Value>,
    pub error: Option<String>,
    pub running: bool,
    /// What the enabled rules on this trigger read of `event.data` in their conditions and
    /// templates: `true` = all of it, an object = these fields (a field's value is `true`, or an
    /// object of its own fields read); absent = nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_used: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleStatus {
    pub name: String,
    pub on: Vec<String>,
    pub active_runs: usize,
    pub queued: usize,
    pub last_run_ms: Option<i64>,
    pub last_status: Option<RunStatus>,
    pub cooldown_until_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub triggers: Vec<ObjectInfo>,
    pub rules: Vec<ObjectInfo>,
    pub trigger_status: Vec<TriggerStatus>,
    pub rule_status: Vec<RuleStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PutOutcome {
    pub info: ObjectInfo,
    pub created: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateResult {
    pub expr: String,
    pub result: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepTest {
    pub id: String,
    pub skipped: bool,
    pub gate: Option<GateResult>,
    /// The rendered action (None for parallel groups or when rendering failed).
    pub action: Option<ResolvedAction>,
    pub error: Option<String>,
    /// Present when the test executed the step.
    pub result: Option<ActionResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestReport {
    pub rule: String,
    pub event: Value,
    pub gate: Option<GateResult>,
    pub steps: Vec<StepTest>,
    pub executed: bool,
    pub run_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmitResult {
    pub event_id: Option<i64>,
    pub fired: bool,
    pub note: Option<String>,
    /// With `wait` and a fired event: the runs that ended within the wait, in end order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<Vec<EmitRun>>,
}

/// A run an emit waited for (SPEC.md §10.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmitRun {
    pub id: i64,
    pub rule: String,
    pub status: RunStatus,
    pub reason: Option<String>,
    /// Stdout of the run's last step, as its live event carries it (cut to `LIVE_TEXT_MAX`).
    pub out: String,
    pub out_truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub url: String,
    pub connected: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    /// Hash of the running executable ([`content_hash`](crate::util::content_hash)): differs
    /// for every different build. `None` when the executable couldn't be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    pub started_ms: i64,
    pub config_dir: String,
    pub data_dir: String,
    pub listen: String,
    pub file_watch: String,
    pub rss_bytes: u64,
    pub cpu_ms: u64,
    pub config_errors: usize,
    pub store: Option<StoreStatus>,
    pub mcp_servers: Vec<McpServerStatus>,
    /// The emergency stop (`paused` in `firewhen.yaml`) is on.
    pub paused: bool,
    /// The web page is served (`web` in `firewhen.yaml`).
    pub web: bool,
    /// The trigger firewhen emits when a run fails (`failures` in `firewhen.yaml`).
    pub failures: Option<String>,
    /// Events fired since the service started.
    pub fired: u64,
}

/// Settings changed through the API (`PATCH /api/settings`); each is written to
/// `firewhen.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    /// A size string (`10GB`) or an integer of bytes.
    pub history_max_bytes: Option<Value>,
    pub paused: Option<bool>,
    pub web: Option<bool>,
    /// A trigger name to set `failures`, or null to remove it.
    #[serde(default, deserialize_with = "some", skip_serializing_if = "Option::is_none")]
    pub failures: Option<Option<String>>,
}

/// A present key, null included, deserializes as `Some` (absent stays `None`).
fn some<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// Most bytes of step output (`out`, `err`) or event `data` a live event carries; the whole
/// record is in history.
pub const LIVE_TEXT_MAX: usize = 1024;

/// Live updates (`/api/stream`). Serialized with a `type` tag.
///
/// They signal that something happened; details come from history. Build them with
/// [`LiveEvent::fired`], [`LiveEvent::probe`] and [`LiveEvent::step`], which leave out bulk:
/// every subscriber gets its own copy, and one that stops reading pins up to
/// [`crate::LIVE_CAPACITY`] of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveEvent {
    Fired {
        event: EventRecord,
    },
    Probe {
        probe: ProbeRecord,
    },
    RunStarted {
        run: RunSummary,
    },
    RunFinished {
        run: RunSummary,
    },
    Step {
        step: StepRecord,
    },
    ConfigReloaded {
        errors: usize,
    },
    /// The engine has handled an event: the rules that got a run for it (started, queued or
    /// refused), so each ends one run for it. Rules whose `if` was false are not listed.
    Dispatched {
        event_id: i64,
        rules: Vec<String>,
    },
}

impl LiveEvent {
    /// `fired`; `data` over [`LIVE_TEXT_MAX`] becomes `{truncated, bytes, head}`, as stored data
    /// over 64 KB does.
    pub fn fired(e: &EventRecord) -> Self {
        let data = if crate::util::json_len(&e.data) <= LIVE_TEXT_MAX {
            e.data.clone()
        } else {
            crate::util::truncated_json(&e.data.to_string(), LIVE_TEXT_MAX)
        };
        LiveEvent::Fired {
            event: EventRecord {
                id: e.id,
                trigger: e.trigger.clone(),
                at_ms: e.at_ms,
                kind: e.kind,
                value: e.value.clone(),
                prev: e.prev.clone(),
                data,
            },
        }
    }

    /// `probe` without its `output`.
    pub fn probe(p: &ProbeRecord) -> Self {
        LiveEvent::Probe {
            probe: ProbeRecord {
                trigger: p.trigger.clone(),
                at_ms: p.at_ms,
                duration_ms: p.duration_ms,
                ok: p.ok,
                value: p.value.clone(),
                changed: p.changed,
                error: p.error.clone(),
                output: None,
            },
        }
    }

    /// `step` with `out` and `err` cut to their first [`LIVE_TEXT_MAX`] bytes;
    /// `out_truncated`/`err_truncated` are set when cut.
    pub fn step(s: &StepRecord) -> Self {
        let cut = |text: &str| text[..text.floor_char_boundary(LIVE_TEXT_MAX)].to_string();
        LiveEvent::Step {
            step: StepRecord {
                run_id: s.run_id,
                step: s.step.clone(),
                attempt: s.attempt,
                kind: s.kind.clone(),
                started_ms: s.started_ms,
                duration_ms: s.duration_ms,
                wait_ms: s.wait_ms,
                ok: s.ok,
                skipped: s.skipped,
                exit: s.exit,
                status: s.status,
                error: s.error.clone(),
                out: cut(&s.out),
                err: cut(&s.err),
                out_truncated: s.out_truncated || s.out.len() > LIVE_TEXT_MAX,
                err_truncated: s.err_truncated || s.err.len() > LIVE_TEXT_MAX,
            },
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            LiveEvent::Fired { .. } => "fired",
            LiveEvent::Probe { .. } => "probe",
            LiveEvent::RunStarted { .. } => "run_started",
            LiveEvent::RunFinished { .. } => "run_finished",
            LiveEvent::Step { .. } => "step",
            LiveEvent::ConfigReloaded { .. } => "config_reloaded",
            LiveEvent::Dispatched { .. } => "dispatched",
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ControlError {
    #[error("not found: {0}")]
    NotFound(String),
    /// `If-Match` did not match the file on disk.
    #[error("conflict: the file changed (current hash {current_hash:?})")]
    Conflict { current_hash: Option<String> },
    #[error("invalid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("internal: {0}")]
    Internal(String),
}

#[async_trait]
pub trait Control: Send + Sync + 'static {
    fn list(&self) -> Listing;
    fn get(&self, kind: Kind, name: &str) -> Result<ObjectFile, ControlError>;
    async fn put(
        &self,
        kind: Kind,
        name: &str,
        text: &str,
        if_match: Option<&str>,
    ) -> Result<PutOutcome, ControlError>;
    async fn delete(
        &self,
        kind: Kind,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<(), ControlError>;
    /// Ok(warnings) or Err(ControlError::Invalid(errors)).
    async fn validate(&self, kind: Kind, text: &str) -> Result<Vec<String>, ControlError>;
    /// Set an object's top-level `enabled:` in its file, then reload.
    async fn set_enabled(
        &self,
        kind: Kind,
        name: &str,
        enabled: bool,
    ) -> Result<PutOutcome, ControlError>;
    /// Change settings in `firewhen.yaml`, reload, and return the status after the reload.
    async fn set_settings(&self, patch: SettingsPatch) -> Result<DaemonStatus, ControlError>;
    async fn test(
        &self,
        rule: &str,
        event: Option<Value>,
        execute: bool,
    ) -> Result<TestReport, ControlError>;
    /// Wake a trigger by hand. With `wait`, answer once the runs its event started have ended
    /// (or `wait` passed), listing them in `runs`.
    async fn emit(
        &self,
        trigger: &str,
        payload: Value,
        wait: Option<Duration>,
    ) -> Result<EmitResult, ControlError>;
    /// The key file of a trigger that takes page emits (SPEC.md §4.2.6); `None` for a trigger
    /// that doesn't, or doesn't exist.
    fn page_key_file(&self, trigger: &str) -> Option<PathBuf>;
    async fn call_mcp(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<ActionResult, ControlError>;
    fn status(&self) -> DaemonStatus;
    /// Whether the web page is served (`DaemonStatus.web`); cheap, asked on every page request.
    fn web(&self) -> bool {
        true
    }
    /// The example triggers and rules, triggers first, each kind by name.
    fn templates(&self) -> Vec<Template>;
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<LiveEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::WakeKind;
    use serde_json::json;

    #[test]
    fn live_events_leave_out_bulk() {
        let step = StepRecord {
            run_id: 1,
            step: "1".into(),
            attempt: 1,
            kind: "exec".into(),
            started_ms: 0,
            duration_ms: 0,
            wait_ms: 0,
            ok: true,
            skipped: false,
            exit: Some(0),
            status: None,
            error: None,
            out: "é".repeat(LIVE_TEXT_MAX),
            err: "short".into(),
            out_truncated: false,
            err_truncated: false,
        };
        let LiveEvent::Step { step: s } = LiveEvent::step(&step) else { panic!() };
        assert!(s.out.len() <= LIVE_TEXT_MAX && s.out.starts_with('é'));
        assert!(s.out_truncated);
        assert_eq!((s.err.as_str(), s.err_truncated), ("short", false));

        let probe = ProbeRecord {
            trigger: "t".into(),
            at_ms: 1,
            duration_ms: 2,
            ok: true,
            value: Some(json!(1)),
            changed: true,
            error: None,
            output: Some("x".repeat(10_000)),
        };
        let LiveEvent::Probe { probe: p } = LiveEvent::probe(&probe) else { panic!() };
        assert_eq!(p, ProbeRecord { output: None, ..probe });

        let mut event = EventRecord {
            id: 5,
            trigger: "t".into(),
            at_ms: 1,
            kind: WakeKind::Stream,
            value: None,
            prev: None,
            data: json!({"line": "small"}),
        };
        assert_eq!(LiveEvent::fired(&event), LiveEvent::Fired { event: event.clone() });
        event.data = json!({"line": "x".repeat(5000)});
        let LiveEvent::Fired { event: e } = LiveEvent::fired(&event) else { panic!() };
        assert_eq!((e.id, &e.data["truncated"], &e.data["bytes"]), (5, &json!(true), &json!(5011)));
        assert!(e.data.to_string().len() <= LIVE_TEXT_MAX);
    }
}
