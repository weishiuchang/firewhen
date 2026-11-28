//! The operations behind REST, MCP, the web page and the CLI (SPEC.md §10), over the running
//! components.

use crate::sampler;
use crate::service::{Core, watch_mode};
use async_trait::async_trait;
use fw_core::action::{ActionResult, McpSpec, ResolvedAction, Runner};
use fw_core::control::{
    Control, ControlError, DaemonStatus, EmitResult, Kind, Listing, LiveEvent, ObjectFile,
    PutOutcome, SettingsPatch, Template, TestReport,
};
use fw_core::event::{Event, WakeKind};
use fw_core::history::{HistoryQuery, StoreError, StoreStatus};
use fw_core::state::StateStore;
use fw_core::util::{new_id, now_ms};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Run blocking config IO off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ControlError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ControlError::Internal(e.to_string()))
}

/// Fields of a test event that a request may set; an object with any of the first three is
/// read as fields, anything else is the event's `data`.
const EVENT_FIELDS: [&str; 3] = ["trigger", "data", "value"];
const EVENT_FIELDS_ALL: [&str; 4] = ["trigger", "data", "value", "prev"];

/// The event for a rule test (kind `test`).
///
/// - `{trigger?, data?, value?, prev?}` (at least one of the first three) sets those fields;
/// - any other JSON becomes `data`;
/// - missing fields: `trigger` = the rule's first `on:` trigger, `data` = `{}`, `value` = that
///   trigger's current value, `prev` = its previous value (or, when `value` is given, its
///   current value: the test then looks like a change from the current value).
pub(crate) fn test_event(
    given: Option<Value>,
    first_on: &str,
    state: &StateStore,
) -> Result<Event, ControlError> {
    let mut fields = match given {
        None => Map::new(),
        Some(Value::Object(m)) if EVENT_FIELDS.iter().any(|k| m.contains_key(*k)) => {
            if let Some(extra) = m.keys().find(|k| !EVENT_FIELDS_ALL.contains(&k.as_str())) {
                return Err(ControlError::BadRequest(format!(
                    "test event: unknown field `{extra}` (an event object takes trigger, data, \
                     value and prev; to test with other data, send it as `data`)"
                )));
            }
            m
        }
        Some(data) => Map::from_iter([("data".to_string(), data)]),
    };
    let trigger = match fields.remove("trigger") {
        None | Some(Value::Null) => first_on.to_string(),
        Some(Value::String(s)) => s,
        Some(other) => {
            return Err(ControlError::BadRequest(format!(
                "test event: `trigger` must be a trigger name, not {other}"
            )));
        }
    };
    let current = state.get(&trigger).unwrap_or_default();
    let not_null = |v: Value| (!v.is_null()).then_some(v);
    let (value, prev) = match fields.remove("value") {
        Some(v) => (not_null(v), current.value),
        None => (current.value, current.prev),
    };
    let prev = match fields.remove("prev") {
        Some(p) => not_null(p),
        None => prev,
    };
    Ok(Event {
        id: new_id(),
        trigger,
        at_ms: now_ms(),
        kind: WakeKind::Test,
        value,
        prev,
        data: fields.remove("data").unwrap_or_else(|| json!({})),
        depth: 0,
    })
}

#[async_trait]
impl Control for Core {
    fn list(&self) -> Listing {
        let (triggers, rules) =
            self.config.objects().into_iter().partition(|o| o.kind == Kind::Trigger);
        let mut trigger_status = self.triggers.status();
        for s in &mut trigger_status {
            s.data_used = self.engine.data_used(&s.name);
        }
        Listing { triggers, rules, trigger_status, rule_status: self.engine.status() }
    }

    fn get(&self, kind: Kind, name: &str) -> Result<ObjectFile, ControlError> {
        self.config.read(kind, name)
    }

    async fn put(
        &self,
        kind: Kind,
        name: &str,
        text: &str,
        if_match: Option<&str>,
    ) -> Result<PutOutcome, ControlError> {
        let config = self.config.clone();
        let (name, text, if_match) =
            (name.to_string(), text.to_string(), if_match.map(String::from));
        let out = blocking(move || config.write(kind, &name, &text, if_match.as_deref())).await??;
        self.reload().await;
        Ok(out)
    }

    async fn delete(
        &self,
        kind: Kind,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<(), ControlError> {
        let config = self.config.clone();
        let (name, if_match) = (name.to_string(), if_match.map(String::from));
        blocking(move || config.delete(kind, &name, if_match.as_deref())).await??;
        self.reload().await;
        Ok(())
    }

    async fn set_enabled(
        &self,
        kind: Kind,
        name: &str,
        enabled: bool,
    ) -> Result<PutOutcome, ControlError> {
        let config = self.config.clone();
        let name = name.to_string();
        let out = blocking(move || config.set_enabled(kind, &name, enabled)).await??;
        self.reload().await;
        if kind == Kind::Trigger && enabled {
            // A `once` trigger that fired but whose file still says enabled: start it again.
            self.triggers.rearm(&out.info.name);
        }
        Ok(out)
    }

    async fn set_settings(&self, patch: SettingsPatch) -> Result<DaemonStatus, ControlError> {
        let config = self.config.clone();
        blocking(move || config.set_settings(&patch)).await??;
        self.reload().await;
        // The store's part queries SQLite (it may wait for a reader): not on an async worker.
        let store = Arc::clone(&self.store);
        Ok(self.status_with(blocking(move || store.status()).await?))
    }

    async fn validate(&self, kind: Kind, text: &str) -> Result<Vec<String>, ControlError> {
        let config = self.config.clone();
        let text = text.to_string();
        blocking(move || config.validate(kind, &text)).await?.map_err(ControlError::Invalid)
    }

    async fn test(
        &self,
        rule: &str,
        event: Option<Value>,
        execute: bool,
    ) -> Result<TestReport, ControlError> {
        let status = self.engine.status().into_iter().find(|r| r.name == rule);
        let Some(status) = status else {
            return Err(ControlError::NotFound(format!("rule `{rule}`")));
        };
        let first_on = status.on.first().map_or("", String::as_str);
        let event = test_event(event, first_on, &self.state)?;
        self.engine.test(rule, event, execute).await
    }

    async fn emit(&self, trigger: &str, payload: Value) -> Result<EmitResult, ControlError> {
        if self.engine.paused() {
            return Ok(EmitResult {
                event_id: None,
                fired: false,
                note: Some("not fired: firewhen is paused".into()),
            });
        }
        self.triggers.emit(trigger, payload).await
    }

    async fn call_mcp(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<ActionResult, ControlError> {
        if !self.runner.mcp_status().iter().any(|s| s.name == server) {
            return Err(ControlError::NotFound(format!(
                "MCP server `{server}` (add it under mcp_servers in firewhen.yaml)"
            )));
        }
        let spec = McpSpec { server: server.into(), tool: tool.into(), args, timeout: None };
        Ok(self.runner.run(ResolvedAction::Mcp(spec)).await)
    }

    fn templates(&self) -> Vec<Template> {
        crate::seed::templates()
    }

    fn status(&self) -> DaemonStatus {
        self.status_with(self.store.status())
    }

    fn web(&self) -> bool {
        self.web.load(Ordering::Relaxed)
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<LiveEvent> {
        self.live.subscribe()
    }
}

impl Core {
    /// The status, given the store's.
    fn status_with(&self, store: Result<StoreStatus, StoreError>) -> DaemonStatus {
        let (user, sys) = sampler::cpu_ms();
        DaemonStatus {
            version: fw_core::VERSION.to_string(),
            build: self.build.clone(),
            started_ms: self.started_ms,
            config_dir: self.config.root().display().to_string(),
            data_dir: self.data_dir.display().to_string(),
            listen: self.listen.clone(),
            file_watch: watch_mode(self.file_watch).to_string(),
            rss_bytes: sampler::rss_bytes(),
            cpu_ms: user + sys,
            config_errors: self.config_errors.load(Ordering::Relaxed),
            store: store.inspect_err(|e| tracing::warn!("status: {e}")).ok(),
            mcp_servers: self.runner.mcp_status(),
            paused: self.engine.paused(),
            web: self.web(),
            failures: self.failures.read().clone(),
            fired: self.engine.fired(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fw_core::state::TriggerState;
    use std::collections::HashMap;

    fn state() -> StateStore {
        let st = TriggerState {
            value: Some(json!(2)),
            prev: Some(json!(1)),
            at_ms: 5,
            fired_ms: Some(5),
        };
        StateStore::new(HashMap::from([("t".to_string(), st)]))
    }

    #[test]
    fn no_event_uses_the_first_trigger_and_its_state() {
        let e = test_event(None, "t", &state()).unwrap();
        assert_eq!((e.trigger.as_str(), e.kind), ("t", WakeKind::Test));
        assert_eq!((e.value, e.prev, e.data), (Some(json!(2)), Some(json!(1)), json!({})));
        // A trigger without state: no value.
        let e = test_event(None, "other", &state()).unwrap();
        assert_eq!((e.value, e.prev), (None, None));
    }

    #[test]
    fn event_fields_fill_the_event() {
        let given = json!({"trigger": "t", "data": {"line": "x"}, "value": 3});
        let e = test_event(Some(given), "u", &state()).unwrap();
        assert_eq!(e.trigger, "t");
        assert_eq!(e.data, json!({"line": "x"}));
        assert_eq!((e.value, e.prev), (Some(json!(3)), Some(json!(2))), "a change from now");
        let e = test_event(Some(json!({"data": 1})), "t", &state()).unwrap();
        assert_eq!((e.data, e.value), (json!(1), Some(json!(2))));
        let e = test_event(Some(json!({"value": null, "prev": 7})), "t", &state()).unwrap();
        assert_eq!((e.value, e.prev), (None, Some(json!(7))));
    }

    #[test]
    fn other_json_is_data() {
        let e = test_event(Some(json!({"service": "api"})), "t", &state()).unwrap();
        assert_eq!(e.data, json!({"service": "api"}));
        assert_eq!(e.trigger, "t");
        let e = test_event(Some(json!([1, 2])), "t", &state()).unwrap();
        assert_eq!(e.data, json!([1, 2]));
    }

    #[test]
    fn bad_event_objects_are_rejected() {
        let bad = test_event(Some(json!({"trigger": 5})), "t", &state());
        assert!(matches!(bad, Err(ControlError::BadRequest(_))));
        let mixed = test_event(Some(json!({"data": {}, "service": "api"})), "t", &state());
        assert!(matches!(mixed, Err(ControlError::BadRequest(m)) if m.contains("`service`")));
    }
}
