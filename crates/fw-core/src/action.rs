//! Rendered actions, their results, and the `Runner` that executes them (SPEC.md §6).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// An action with every template rendered, ready to run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ResolvedAction {
    Exec(ExecSpec),
    Http(HttpSpec),
    Mcp(McpSpec),
    /// Turn triggers on (`enable`) or off (`disable`); run by the service, not `fw-actions`.
    Enable(SwitchSpec),
    Disable(SwitchSpec),
    /// Fire a trigger; run by the service, not `fw-actions`.
    Emit(EmitSpec),
}

impl ResolvedAction {
    pub fn kind(&self) -> &'static str {
        match self {
            ResolvedAction::Exec(_) => "exec",
            ResolvedAction::Http(_) => "http",
            ResolvedAction::Mcp(_) => "mcp",
            ResolvedAction::Enable(_) => "enable",
            ResolvedAction::Disable(_) => "disable",
            ResolvedAction::Emit(_) => "emit",
        }
    }

    pub fn timeout(&self) -> Option<Duration> {
        match self {
            ResolvedAction::Exec(s) => s.timeout,
            ResolvedAction::Http(s) => s.timeout,
            ResolvedAction::Mcp(s) => s.timeout,
            ResolvedAction::Enable(_) | ResolvedAction::Disable(_) | ResolvedAction::Emit(_) => {
                None
            }
        }
    }
}

/// The triggers an `enable` or `disable` step turns on or off.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SwitchSpec {
    pub triggers: Vec<String>,
}

/// The trigger an `emit` step fires and its wake data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmitSpec {
    pub trigger: String,
    pub data: Value,
    /// The emitted event's `Event::depth`: the run's event depth plus one (set by the engine).
    #[serde(default)]
    pub depth: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecSpec {
    /// Program and arguments; `argv[0]` is looked up on PATH with the config `bin/` dir first.
    /// Empty for `script`, which runs from a temporary file through its shebang.
    pub argv: Vec<String>,
    /// An embedded script, run by its `#!` interpreter (SPEC.md §6.1.1). Literal text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    pub stdin: Option<String>,
    /// Added to (and overriding) the service's own environment.
    pub env: Vec<(String, String)>,
    /// Default: the config directory.
    pub cwd: Option<String>,
    #[serde(with = "opt_duration_ms")]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpSpec {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// Use and remember ETags for this URL (GET only).
    pub conditional: bool,
    #[serde(with = "opt_duration_ms")]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpSpec {
    pub server: String,
    pub tool: String,
    pub args: Value,
    #[serde(with = "opt_duration_ms")]
    pub timeout: Option<Duration>,
}

/// Outcome of one action attempt (SPEC.md §6.6).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub ok: bool,
    /// Exit code (exec). `None` when killed by a signal or not started.
    pub exit: Option<i32>,
    /// HTTP status (http).
    pub status: Option<u16>,
    /// stdout / response body / MCP text, capped (first half + last half of the cap).
    pub out: String,
    pub err: String,
    /// `out` parsed as JSON (or MCP structured content) when possible and not truncated.
    pub json: Option<Value>,
    /// Spawn, timeout, connection or template failure.
    pub error: Option<String>,
    pub started_ms: i64,
    /// Time spent running, excluding `wait_ms`.
    pub duration_ms: u64,
    /// Time spent waiting for a free action slot (`max_concurrent_actions`).
    pub wait_ms: u64,
    pub out_truncated: bool,
    pub err_truncated: bool,
    /// Total bytes produced, before capping.
    pub out_bytes: u64,
    pub err_bytes: u64,
}

impl ActionResult {
    /// A failed result that never ran (template error, unknown server, …).
    pub fn failed(error: impl Into<String>) -> Self {
        ActionResult {
            ok: false,
            error: Some(error.into()),
            started_ms: crate::util::now_ms(),
            ..Default::default()
        }
    }

    /// The value exposed to expressions as `steps.<id>` / `probe`.
    pub fn to_ctx(&self, skipped: bool) -> Value {
        json!({
            "ok": self.ok && !skipped,
            "skipped": skipped,
            "exit": self.exit,
            "status": self.status,
            "out": self.out,
            "err": self.err,
            "json": self.json,
            "error": self.error,
            "duration_ms": self.duration_ms,
        })
    }
}

/// Executes resolved actions. Implemented by `fw-actions`; fakes in tests.
///
/// Dropping the returned future cancels the action; for `exec` that kills the process group.
#[async_trait]
pub trait Runner: Send + Sync + 'static {
    async fn run(&self, action: ResolvedAction) -> ActionResult;
}

/// Serialize `Option<Duration>` as integer milliseconds.
pub mod opt_duration_ms {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
        match d {
            Some(d) => s.serialize_u64(d.as_millis() as u64),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
        Ok(Option::<u64>::deserialize(d)?.map(Duration::from_millis))
    }
}
