//! Config file shapes as written by the user (SPEC.md §4–§6). Unknown fields are errors.

use crate::util::{ByteSize, Dur};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// A single value or a list of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: Clone> OneOrMany<T> {
    pub fn to_vec(&self) -> Vec<T> {
        match self {
            OneOrMany::One(v) => vec![v.clone()],
            OneOrMany::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileWatchMode {
    #[default]
    Native,
    Poll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Missed {
    #[default]
    Once,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Overlap {
    #[default]
    Queue,
    Drop,
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnError {
    #[default]
    Stop,
    Continue,
}

/// `firewhen.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub listen: Option<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    pub history_max_bytes: Option<ByteSize>,
    pub output_max_bytes: Option<ByteSize>,
    pub tz: Option<String>,
    pub max_concurrent_actions: Option<usize>,
    pub file_watch: Option<FileWatchMode>,
    pub file_poll_interval: Option<Dur>,
    pub sample_interval: Option<Dur>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerSpec>,
    /// Emergency stop: while true no trigger wakes, and runs are stopped (SPEC.md §8).
    pub paused: Option<bool>,
    /// Serve the web page (default true); the API and MCP are served either way (SPEC.md §10.4).
    pub web: Option<bool>,
    /// A trigger firewhen emits when a run fails or times out (SPEC.md §8.2).
    pub failures: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerSpec {
    pub url: String,
    /// Header values may contain `${ENV_VAR}`, expanded from the service's environment.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Dur>,
}

/// `stdin:` is text (a template) or `{template: <name>}`, one of the rule's own `templates`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StdinSpec {
    Text(String),
    Template(StdinTemplate),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StdinTemplate {
    pub template: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpActionSpec {
    /// Default `GET`.
    pub method: Option<String>,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    /// JSON body (string leaves are templates); sets `Content-Type: application/json`.
    pub json: Option<Value>,
    /// Default true for probes, false for steps.
    pub conditional: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpActionSpec {
    pub server: String,
    pub tool: String,
    /// Tool arguments (string leaves are templates). Default `{}`.
    pub args: Option<Value>,
}

/// An action: exactly one of `exec`, `script`, `http`, `mcp`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionSpec {
    pub exec: Option<Vec<String>>,
    /// A script run by its `#!` interpreter; literal, not a template (SPEC.md §6.1.1).
    pub script: Option<String>,
    pub stdin: Option<StdinSpec>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub http: Option<HttpActionSpec>,
    pub mcp: Option<McpActionSpec>,
    pub timeout: Option<Dur>,
}

/// `triggers/<name>.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerSpec {
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub every: Option<Dur>,
    pub cron: Option<String>,
    pub at: Option<String>,
    pub file: Option<OneOrMany<String>>,
    pub stream: Option<Vec<String>>,
    #[serde(rename = "if")]
    pub if_: Option<String>,
    pub probe: Option<ActionSpec>,
    pub value: Option<String>,
    pub settle: Option<Dur>,
    pub missed: Option<Missed>,
    pub tz: Option<String>,
    pub poll: Option<Dur>,
    pub restart: Option<Dur>,
    /// Fire once, then turn off (`enabled: false` is written to the file) (SPEC.md §4.2.4).
    pub once: Option<bool>,
    /// Let pages opened from a file emit this trigger with the key in this file (SPEC.md §4.2.6).
    pub page_key_file: Option<String>,
}

impl TriggerSpec {
    /// The trigger's type, from its wake source: `every`, `cron`, `at`, `file`, `stream`, or
    /// `event` when it has none (event-only).
    pub fn source(&self) -> &'static str {
        if self.every.is_some() {
            "every"
        } else if self.cron.is_some() {
            "cron"
        } else if self.at.is_some() {
            "at"
        } else if self.file.is_some() {
            "file"
        } else if self.stream.is_some() {
            "stream"
        } else {
            "event"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RetrySpec {
    Attempts(u32),
    Full(RetryFull),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryFull {
    pub attempts: u32,
    pub backoff: Option<Dur>,
}

/// One entry of a rule's `do:` list: one action or a `parallel:` group.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSpec {
    pub id: Option<String>,
    #[serde(rename = "if")]
    pub if_: Option<String>,
    pub parallel: Option<Vec<StepSpec>>,
    pub exec: Option<Vec<String>>,
    pub script: Option<String>,
    pub stdin: Option<StdinSpec>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub http: Option<HttpActionSpec>,
    pub mcp: Option<McpActionSpec>,
    /// Turn these triggers on or off (their `enabled:` line) (SPEC.md §6.4).
    pub enable: Option<OneOrMany<String>>,
    pub disable: Option<OneOrMany<String>>,
    /// Fire this trigger, with `data` as its wake data (SPEC.md §6.5).
    pub emit: Option<String>,
    pub data: Option<serde_json::Value>,
    pub timeout: Option<Dur>,
    pub retry: Option<RetrySpec>,
    pub on_error: Option<OnError>,
}

impl StepSpec {
    /// The step's action fields as an `ActionSpec` (validation decides if it is well-formed).
    pub fn action(&self) -> ActionSpec {
        ActionSpec {
            exec: self.exec.clone(),
            script: self.script.clone(),
            stdin: self.stdin.clone(),
            env: self.env.clone(),
            cwd: self.cwd.clone(),
            http: self.http.clone(),
            mcp: self.mcp.clone(),
            timeout: self.timeout,
        }
    }
}

/// `rules/<name>.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSpec {
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub on: OneOrMany<String>,
    #[serde(rename = "if")]
    pub if_: Option<String>,
    pub cooldown: Option<Dur>,
    pub concurrency: Option<usize>,
    pub overlap: Option<Overlap>,
    pub timeout: Option<Dur>,
    #[serde(rename = "do")]
    pub steps: Vec<StepSpec>,
    /// Named texts (templates) that steps use with `stdin: {template: <name>}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, String>,
}
