//! Events fired by triggers (SPEC.md §4.2.1).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WakeKind {
    Time,
    File,
    Stream,
    Manual,
    /// Fired by firewhen for a rule: an `emit` step, or a failed run (`failures`).
    Rule,
    Test,
}

impl WakeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WakeKind::Time => "time",
            WakeKind::File => "file",
            WakeKind::Stream => "stream",
            WakeKind::Manual => "manual",
            WakeKind::Rule => "rule",
            WakeKind::Test => "test",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "time" => WakeKind::Time,
            "file" => WakeKind::File,
            "stream" => WakeKind::Stream,
            "manual" => WakeKind::Manual,
            "rule" => WakeKind::Rule,
            "test" => WakeKind::Test,
            _ => return None,
        })
    }
}

/// A stream line's `json` (SPEC.md §4.2.1): the line parsed as JSON, when it is JSON. History
/// stores only the line of a stream event and rebuilds `json` from it when read.
pub fn line_json(line: &str) -> Option<Value> {
    let first = *line.trim_start().as_bytes().first()?;
    let maybe = matches!(first, b'{' | b'[' | b'"' | b'-' | b't' | b'f' | b'n' | b'0'..=b'9');
    maybe.then(|| serde_json::from_str(line).ok()).flatten()
}

/// A wake as seen by a trigger's `if`, `value` and probe templates (`wake` variable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wake {
    pub kind: WakeKind,
    pub at_ms: i64,
    pub data: Value,
    /// Rule emits in a row that led here (see [`Event::depth`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub depth: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Wake {
    pub fn to_ctx(&self) -> Value {
        json!({"kind": self.kind, "at": self.at_ms.div_euclid(1000), "at_ms": self.at_ms, "data": self.data})
    }
}

/// A fired event, delivered to the rules that listen to `trigger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub trigger: String,
    pub at_ms: i64,
    pub kind: WakeKind,
    pub value: Option<Value>,
    pub prev: Option<Value>,
    pub data: Value,
    /// Rule emits in a row that led to this event: 0 for a trigger's own wakes and manual
    /// emits; an event emitted by a run of an event of depth `d` has `d + 1`. Bounds loops
    /// (`defaults::EMIT_DEPTH_MAX`); not shown to expressions or stored.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub depth: u32,
}

impl Event {
    /// The value exposed to expressions as `event`.
    pub fn to_ctx(&self) -> Value {
        json!({
            "id": self.id,
            "trigger": self.trigger,
            "at": self.at_ms.div_euclid(1000),
            "at_ms": self.at_ms,
            "kind": self.kind,
            "value": self.value,
            "prev": self.prev,
            "data": self.data,
        })
    }
}
