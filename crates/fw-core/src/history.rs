//! History records, queries and the config cache (SPEC.md §9). Implemented by `fw-store`.

use crate::event::WakeKind;
use crate::state::TriggerState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Ok,
    Failed,
    Skipped,
    Dropped,
    Cancelled,
    TimedOut,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Ok => "ok",
            RunStatus::Failed => "failed",
            RunStatus::Skipped => "skipped",
            RunStatus::Dropped => "dropped",
            RunStatus::Cancelled => "cancelled",
            RunStatus::TimedOut => "timed_out",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => RunStatus::Running,
            "ok" => RunStatus::Ok,
            "failed" => RunStatus::Failed,
            "skipped" => RunStatus::Skipped,
            "dropped" => RunStatus::Dropped,
            "cancelled" => RunStatus::Cancelled,
            "timed_out" => RunStatus::TimedOut,
            _ => return None,
        })
    }

    /// Counted as a failure in stats.
    pub fn is_failure(&self) -> bool {
        matches!(self, RunStatus::Failed | RunStatus::TimedOut)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeRecord {
    pub trigger: String,
    pub at_ms: i64,
    pub duration_ms: u64,
    pub ok: bool,
    pub value: Option<Value>,
    pub changed: bool,
    pub error: Option<String>,
    /// Probe output; only stored when the value changed or the probe failed.
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub id: i64,
    pub trigger: String,
    pub at_ms: i64,
    pub kind: WakeKind,
    pub value: Option<Value>,
    pub prev: Option<Value>,
    pub data: Value,
}

impl From<&crate::event::Event> for EventRecord {
    fn from(e: &crate::event::Event) -> Self {
        EventRecord {
            id: e.id,
            trigger: e.trigger.clone(),
            at_ms: e.at_ms,
            kind: e.kind,
            value: e.value.clone(),
            prev: e.prev.clone(),
            data: e.data.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStartRecord {
    pub id: i64,
    pub rule: String,
    pub rule_hash: String,
    pub trigger: String,
    pub event_id: i64,
    pub queued_ms: i64,
    pub started_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEndRecord {
    pub id: i64,
    pub rule: String,
    pub ended_ms: i64,
    pub status: RunStatus,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    pub run_id: i64,
    pub step: String,
    pub attempt: u32,
    /// `exec`, `http`, `mcp` or `parallel`.
    pub kind: String,
    pub started_ms: i64,
    pub duration_ms: u64,
    pub wait_ms: u64,
    pub ok: bool,
    pub skipped: bool,
    pub exit: Option<i32>,
    pub status: Option<u16>,
    pub error: Option<String>,
    pub out: String,
    pub err: String,
    pub out_truncated: bool,
    pub err_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleRecord {
    pub at_ms: i64,
    pub cpu_user_ms: u64,
    pub cpu_sys_ms: u64,
    pub rss_bytes: u64,
    pub db_bytes: u64,
    pub open_fds: u64,
}

/// Everything the history writer accepts.
#[derive(Debug, Clone, PartialEq)]
pub enum HistoryRecord {
    Probe(ProbeRecord),
    Event(EventRecord),
    RunStart(RunStartRecord),
    RunEnd(RunEndRecord),
    Step(StepRecord),
    Sample(SampleRecord),
    /// Config file text by content hash, so a run can show its rule as it ran.
    Snapshot {
        hash: String,
        text: String,
    },
}

/// Non-blocking history writer. `record` must never block or panic; when the queue is full the
/// record is dropped and counted.
pub trait HistorySink: Send + Sync + 'static {
    fn record(&self, rec: HistoryRecord);
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunQuery {
    pub rule: Option<String>,
    pub status: Option<RunStatus>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    /// Page backwards: runs with id < before.
    pub before_id: Option<i64>,
    /// Default 50, max 500.
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: i64,
    pub rule: String,
    pub rule_hash: String,
    pub trigger: String,
    pub event_id: i64,
    pub queued_ms: i64,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub status: RunStatus,
    pub reason: Option<String>,
    pub duration_ms: Option<u64>,
    pub queue_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: RunSummary,
    pub event: Option<EventRecord>,
    pub steps: Vec<StepRecord>,
    pub rule_text: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventQuery {
    pub trigger: Option<String>,
    pub since_ms: Option<i64>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatsQuery {
    pub rule: Option<String>,
    pub trigger: Option<String>,
    /// Default: 24 h before `until_ms` (or now).
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatsKind {
    Rule,
    Trigger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub kind: StatsKind,
    pub key: String,
    pub count: u64,
    pub failures: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
    pub mean_ms: u64,
    pub mean_queue_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoreStatus {
    pub path: String,
    pub db_bytes: u64,
    pub used_bytes: u64,
    pub max_bytes: u64,
    pub dropped_records: u64,
    pub runs: u64,
    pub events: u64,
    pub probes: u64,
    pub oldest_ms: Option<i64>,
    pub last_trim_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("store: {0}")]
pub struct StoreError(pub String);

/// Read side of history. Calls are synchronous (run them off the async workers).
pub trait HistoryQuery: Send + Sync + 'static {
    fn runs(&self, q: &RunQuery) -> Result<Vec<RunSummary>, StoreError>;
    fn run(&self, id: i64) -> Result<Option<RunDetail>, StoreError>;
    fn events(&self, q: &EventQuery) -> Result<Vec<EventRecord>, StoreError>;
    fn probes(&self, q: &EventQuery) -> Result<Vec<ProbeRecord>, StoreError>;
    fn stats(&self, q: &StatsQuery) -> Result<Vec<Stats>, StoreError>;
    fn samples(
        &self,
        since_ms: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<SampleRecord>, StoreError>;
    fn status(&self) -> Result<StoreStatus, StoreError>;
    /// Newest known state per trigger, for start-up (SPEC.md §9.3).
    fn latest_states(&self) -> Result<HashMap<String, TriggerState>, StoreError>;
}

/// One cached config file (SPEC.md §4 "Config cache").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub path: String,
    pub mtime_ms: i64,
    pub size: u64,
    pub hash: String,
    /// The parsed spec as JSON (`TriggerSpec`/`RuleSpec`/`Settings` serde form).
    pub parsed: Value,
    pub valid: bool,
}

/// Config cache. Synchronous; failures are logged by the implementation, never returned.
pub trait ConfigCache: Send + Sync + 'static {
    fn get(&self, path: &str) -> Option<CacheEntry>;
    fn put(&self, entry: CacheEntry);
    /// Drop entries whose path is not in `paths`.
    fn retain(&self, paths: &[String]);
}
