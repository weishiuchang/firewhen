//! Per-trigger state shared by triggers (writers) and rules (readers) (SPEC.md §7, §9.3).

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriggerState {
    /// Current value (None until a probe/value produced one or the trigger fired).
    pub value: Option<Value>,
    pub prev: Option<Value>,
    /// When `value` was last set (unix ms); 0 when never.
    pub at_ms: i64,
    /// When the trigger last fired (unix ms).
    pub fired_ms: Option<i64>,
}

impl TriggerState {
    pub fn to_ctx(&self) -> Value {
        json!({
            "value": self.value,
            "prev": self.prev,
            "at": self.at_ms.div_euclid(1000),
            "fired": self.fired_ms.map(|m| m.div_euclid(1000)),
        })
    }
}

/// Cheap-to-clone handle to the shared state map.
#[derive(Debug, Clone, Default)]
pub struct StateStore(Arc<RwLock<Inner>>);

#[derive(Debug, Default)]
struct Inner {
    map: HashMap<String, TriggerState>,
    /// `state` as expressions see it: built on first use after a change, then shared.
    ctx: Option<Arc<Value>>,
}

impl StateStore {
    pub fn new(initial: HashMap<String, TriggerState>) -> Self {
        StateStore(Arc::new(RwLock::new(Inner { map: initial, ctx: None })))
    }

    pub fn get(&self, trigger: &str) -> Option<TriggerState> {
        self.0.read().map.get(trigger).cloned()
    }

    /// Apply `f` to the trigger's state (created with defaults when missing).
    pub fn update<R>(&self, trigger: &str, f: impl FnOnce(&mut TriggerState) -> R) -> R {
        let mut inner = self.0.write();
        inner.ctx = None;
        f(inner.map.entry(trigger.to_string()).or_default())
    }

    /// Keep only the triggers for which `keep` returns true.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) {
        let mut inner = self.0.write();
        let before = inner.map.len();
        inner.map.retain(|name, _| keep(name));
        if inner.map.len() != before {
            inner.ctx = None;
        }
    }

    /// The value exposed to expressions as `state`: an object of every trigger's
    /// [`TriggerState::to_ctx`]. Built once per change and shared by every reader until the next.
    pub fn ctx(&self) -> Arc<Value> {
        if let Some(ctx) = &self.0.read().ctx {
            return Arc::clone(ctx);
        }
        let mut inner = self.0.write();
        let Inner { map, ctx } = &mut *inner;
        let built = ctx.get_or_insert_with(|| {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map.iter() {
                out.insert(k.clone(), v.to_ctx());
            }
            Arc::new(Value::Object(out))
        });
        Arc::clone(built)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctx_is_shared_until_a_change() {
        let s = StateStore::default();
        s.update("a", |st| st.value = Some(json!(1)));
        let first = s.ctx();
        assert_eq!(first["a"]["value"], json!(1));
        assert!(Arc::ptr_eq(&first, &s.ctx()), "unchanged: the same value");
        s.update("b", |st| st.at_ms = 5_000);
        let second = s.ctx();
        assert_eq!((&second["b"]["at"], second.as_object().unwrap().len()), (&json!(5), 2));
        s.retain(|name| name == "zzz" || name == "b");
        assert_eq!(s.ctx().as_object().unwrap().keys().collect::<Vec<_>>(), ["b"]);
        let third = s.ctx();
        s.retain(|_| true);
        assert!(Arc::ptr_eq(&third, &s.ctx()), "nothing removed: still valid");
        assert_eq!(s.get("a"), None);
    }
}
