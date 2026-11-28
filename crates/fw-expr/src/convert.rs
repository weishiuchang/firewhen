//! JSON ↔ CEL values, and the context paths an expression reads.
//!
//! Evaluation does not convert the whole JSON context: at compile time each expression's AST is
//! scanned for the variables it uses and, where it only selects fields with constant names
//! (`state.net.value`, `steps["2.1"].ok`), for those field paths. Binding then builds CEL maps
//! holding just those fields; anything used as a whole value (passed to a function, iterated,
//! compared, indexed by a computed key) is converted in full. Including more than an expression
//! reads never changes its result, so the scan errs towards including (it ignores comprehension
//! scoping, for example). Strings are borrowed from the context, not copied.

use cel::common::ast::{EntryExpr, Expr, IdedExpr, LiteralValue};
use cel::common::types::{
    CelBool, CelDouble, CelInt, CelList, CelMap, CelMapKey, CelNull, CelString, CelUInt,
};
use cel::common::value::Val;
use serde_json::{Map, Number, Value as Json};
use std::collections::{BTreeMap, HashMap, btree_map::Entry};

/// What an expression reads of one value.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Need {
    /// The whole value.
    #[default]
    Full,
    /// Only these fields of an object (each with its own need).
    Fields(BTreeMap<String, Need>),
}

/// What an expression reads of the context: top-level variable → need.
pub(crate) type Needs = BTreeMap<String, Need>;

fn merge(into: &mut Need, other: Need) {
    match (into, other) {
        (Need::Full, _) => {}
        (into @ Need::Fields(_), Need::Full) => *into = Need::Full,
        (Need::Fields(a), Need::Fields(b)) => {
            for (k, v) in b {
                match a.entry(k) {
                    Entry::Vacant(e) => {
                        e.insert(v);
                    }
                    Entry::Occupied(mut e) => merge(e.get_mut(), v),
                }
            }
        }
    }
}

/// Merge `other` into `into`.
pub(crate) fn merge_needs(into: &mut Needs, other: &Needs) {
    for (k, v) in other {
        match into.entry(k.clone()) {
            Entry::Vacant(e) => {
                e.insert(v.clone());
            }
            Entry::Occupied(mut e) => merge(e.get_mut(), v.clone()),
        }
    }
}

fn add_path(needs: &mut Needs, root: &str, path: &[&str]) {
    let mut need = Need::Full;
    for field in path.iter().rev() {
        need = Need::Fields(BTreeMap::from([((*field).to_string(), need)]));
    }
    match needs.entry(root.to_string()) {
        Entry::Vacant(e) => {
            e.insert(need);
        }
        Entry::Occupied(mut e) => merge(e.get_mut(), need),
    }
}

/// A variable followed by constant field selections: `a.b["c"]` → `("a", ["b", "c"])`.
fn path_of(e: &IdedExpr) -> Option<(&str, Vec<&str>)> {
    let mut fields = Vec::new();
    let mut cur = e;
    loop {
        match &cur.expr {
            Expr::Ident(name) => {
                fields.reverse();
                return Some((name.as_str(), fields));
            }
            // `has(a.b)` is a select with `test` set; it can only be the outermost step.
            Expr::Select(s) if !s.test || std::ptr::eq(cur, e) => {
                fields.push(s.field.as_str());
                cur = &s.operand;
            }
            Expr::Call(c) if c.target.is_none() && c.func_name == "_[_]" && c.args.len() == 2 => {
                match &c.args[1].expr {
                    Expr::Literal(LiteralValue::String(k)) => {
                        fields.push(k.inner());
                        cur = &c.args[0];
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
}

/// Collect what `e` reads of the context.
pub(crate) fn collect_needs(e: &IdedExpr, needs: &mut Needs) {
    if let Some((root, path)) = path_of(e) {
        add_path(needs, root, &path);
        return;
    }
    match &e.expr {
        Expr::Unspecified | Expr::Literal(_) | Expr::Ident(_) => {}
        Expr::Select(s) => collect_needs(&s.operand, needs),
        Expr::Call(c) => {
            if let Some(t) = &c.target {
                collect_needs(t, needs);
            }
            for a in &c.args {
                collect_needs(a, needs);
            }
        }
        Expr::Comprehension(c) => {
            for x in [&c.iter_range, &c.accu_init, &c.loop_cond, &c.loop_step, &c.result] {
                collect_needs(x, needs);
            }
        }
        Expr::List(l) => {
            for x in &l.elements {
                collect_needs(x, needs);
            }
        }
        Expr::Map(m) => {
            for entry in &m.entries {
                if let EntryExpr::MapEntry(me) = &entry.expr {
                    collect_needs(&me.key, needs);
                    collect_needs(&me.value, needs);
                }
            }
        }
        Expr::Struct(s) => {
            for entry in &s.entries {
                match &entry.expr {
                    EntryExpr::StructField(f) => collect_needs(&f.value, needs),
                    EntryExpr::MapEntry(me) => {
                        collect_needs(&me.key, needs);
                        collect_needs(&me.value, needs);
                    }
                }
            }
        }
    }
}

/// JSON → CEL, borrowing strings from `v`, keeping only what `need` asks for.
pub(crate) fn to_val<'v>(v: &'v Json, need: &Need) -> Box<dyn Val + 'v> {
    match (v, need) {
        (Json::Object(obj), Need::Fields(fields)) => {
            let mut map: HashMap<CelMapKey<'v>, Box<dyn Val + 'v>> =
                HashMap::with_capacity(fields.len());
            for (k, sub) in fields {
                if let Some((key, val)) = obj.get_key_value(k.as_str()) {
                    map.insert(CelMapKey::from(key.as_str()), to_val(val, sub));
                }
            }
            Box::new(CelMap::from(map))
        }
        _ => full_val(v),
    }
}

fn number_val(n: &Number) -> Box<dyn Val + 'static> {
    if let Some(i) = n.as_i64() {
        Box::new(CelInt::from(i))
    } else if let Some(u) = n.as_u64() {
        Box::new(CelUInt::from(u))
    } else {
        Box::new(CelDouble::from(n.as_f64().unwrap_or(f64::NAN)))
    }
}

fn full_val<'v>(v: &'v Json) -> Box<dyn Val + 'v> {
    match v {
        Json::Null => Box::new(CelNull),
        Json::Bool(b) => Box::new(CelBool::from(*b)),
        Json::Number(n) => number_val(n),
        Json::String(s) => Box::new(CelString::from(s.as_str())),
        Json::Array(a) => Box::new(CelList::from(a.iter().map(full_val).collect::<Vec<_>>())),
        Json::Object(o) => {
            let map: HashMap<CelMapKey<'v>, Box<dyn Val + 'v>> =
                o.iter().map(|(k, v)| (CelMapKey::from(k.as_str()), full_val(v))).collect();
            Box::new(CelMap::from(map))
        }
    }
}

/// JSON → CEL, taking ownership (for `parse_json`).
pub(crate) fn owned_val(v: Json) -> Box<dyn Val + 'static> {
    match v {
        Json::Null => Box::new(CelNull),
        Json::Bool(b) => Box::new(CelBool::from(b)),
        Json::Number(n) => number_val(&n),
        Json::String(s) => Box::new(CelString::from(s)),
        Json::Array(a) => Box::new(CelList::from(a.into_iter().map(owned_val).collect::<Vec<_>>())),
        Json::Object(o) => {
            let map: HashMap<CelMapKey<'static>, Box<dyn Val>> =
                o.into_iter().map(|(k, v)| (CelMapKey::from(k), owned_val(v))).collect();
            Box::new(CelMap::from(map))
        }
    }
}

fn key_text(k: &cel::objects::Key) -> String {
    match k {
        cel::objects::Key::String(s) => s.as_str().to_string(),
        cel::objects::Key::Int(i) => i.to_string(),
        cel::objects::Key::Uint(u) => u.to_string(),
        cel::objects::Key::Bool(b) => b.to_string(),
    }
}

/// CEL → JSON: timestamps as RFC 3339 strings, durations as seconds (float), bytes as base64.
/// Map keys are sorted so the text form is stable.
pub(crate) fn to_json(v: &cel::Value) -> Result<Json, String> {
    Ok(match v {
        cel::Value::Null => Json::Null,
        cel::Value::Bool(b) => Json::Bool(*b),
        cel::Value::Int(i) => Json::from(*i),
        cel::Value::UInt(u) => Json::from(*u),
        cel::Value::Float(f) => Json::from(*f),
        cel::Value::String(s) => Json::String(s.as_str().to_string()),
        cel::Value::Bytes(_) => v.json().map_err(|e| e.to_string())?,
        cel::Value::List(items) => {
            Json::Array(items.iter().map(to_json).collect::<Result<Vec<_>, _>>()?)
        }
        cel::Value::Map(m) => {
            let mut entries: Vec<(String, &cel::Value)> =
                m.map.iter().map(|(k, v)| (key_text(k), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut out = Map::new();
            for (k, v) in entries {
                out.insert(k, to_json(v)?);
            }
            Json::Object(out)
        }
        cel::Value::Timestamp(t) => {
            Json::String(t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
        }
        cel::Value::Duration(d) => {
            Json::from(d.num_seconds() as f64 + f64::from(d.subsec_nanos()) / 1e9)
        }
        cel::Value::Opaque(o) => match o.downcast_ref::<cel::objects::OptionalValue>() {
            Some(opt) => match opt.value() {
                Some(inner) => to_json(inner)?,
                None => Json::Null,
            },
            None => v.json().map_err(|e| e.to_string())?,
        },
        other => return Err(format!("a {} value has no JSON form", other.type_of())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn needs(src: &str) -> Needs {
        let p = cel::Program::compile(src).unwrap();
        let mut n = Needs::new();
        collect_needs(p.expression(), &mut n);
        n
    }

    fn fields(pairs: Vec<(&str, Need)>) -> Need {
        Need::Fields(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    #[test]
    fn paths() {
        let n = needs(r#"state.net.value == true && state["wce-5xx"].at > 0 && has(event.data)"#);
        assert_eq!(
            n["state"],
            fields(vec![
                ("net", fields(vec![("value", Need::Full)])),
                ("wce-5xx", fields(vec![("at", Need::Full)])),
            ])
        );
        assert_eq!(n["event"], fields(vec![("data", Need::Full)]));
    }

    #[test]
    fn whole_uses_win() {
        let n = needs("state.net.value == 1 || size(state) > 2");
        assert_eq!(n["state"], Need::Full);
        let n = needs("steps.a.json.items[0] == 1 && steps[k].ok");
        assert_eq!(n["steps"], Need::Full);
        assert_eq!(n["k"], Need::Full);
        let n = steps_needs("steps.a.out.startsWith('x')");
        assert_eq!(n, fields(vec![("a", fields(vec![("out", Need::Full)]))]));
    }

    fn steps_needs(src: &str) -> Need {
        needs(src).remove("steps").unwrap()
    }

    #[test]
    fn comprehensions() {
        let n = needs("event.data.paths.exists(p, p.endsWith('.md')) && now > 0");
        assert_eq!(n["event"], fields(vec![("data", fields(vec![("paths", Need::Full)]))]));
        assert_eq!(n["now"], Need::Full);
    }

    #[test]
    fn pruned_binding() {
        let ctx = serde_json::json!({"net": {"value": true, "prev": "x"}, "other": [1, 2]});
        let need = fields(vec![("net", fields(vec![("value", Need::Full)]))]);
        let v = to_val(&ctx, &need);
        let v = cel::Value::try_from(v.as_ref()).unwrap();
        assert_eq!(to_json(&v).unwrap(), serde_json::json!({"net": {"value": true}}));
    }
}
