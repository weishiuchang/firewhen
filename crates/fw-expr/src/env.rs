//! The shared CEL environment: the standard library plus firewhen's functions (SPEC.md §7).

use crate::{convert, duration};
use cel::common::ast::{Expr, IdedExpr};
use cel::common::types::{
    CelBool, CelDouble, CelInt, CelString, CelTimestamp, DYN_TYPE, STRING_TYPE,
};
use cel::common::value::CowVal;
use cel::{Env, ExecutionError};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| Arc::new(build()));

/// The environment every program compiles and runs with.
pub(crate) fn shared() -> &'static Arc<Env> {
    &ENV
}

fn build() -> Env {
    let mut env = Env::stdlib();
    let s = || vec![STRING_TYPE];
    let declare: [(&str, &str, Vec<_>, cel::common::functions::Function); 7] = [
        ("dur", "fw_dur_string", s(), dur),
        ("date", "fw_date_dyn_string", vec![DYN_TYPE, STRING_TYPE], date),
        ("json", "fw_json_dyn", vec![DYN_TYPE], json),
        ("parse_json", "fw_parse_json_string", s(), parse_json),
        ("trim", "fw_trim_string", s(), trim),
        ("lower", "fw_lower_string", s(), lower),
        ("upper", "fw_upper_string", s(), upper),
    ];
    for (name, id, args, f) in declare {
        env.add_overload(name, id, args, f).expect("firewhen functions are unique");
    }
    // `matches` replaces cel's own (built without its `regex` feature), which compiled the
    // pattern on every call; this one caches compiled patterns.
    env.add_member_overload("matches", "fw_string_matches_string", STRING_TYPE, s(), matches)
        .expect("matches is unique");
    env.add_overload(
        "matches",
        "fw_matches_string_string",
        vec![STRING_TYPE, STRING_TYPE],
        matches,
    )
    .expect("matches is unique");
    env
}

/// Compiled regexes by pattern. Patterns come from config, so the set is small; the cap only
/// guards against patterns built from event data.
static REGEXES: LazyLock<RwLock<HashMap<String, Arc<regex::Regex>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
const REGEX_CACHE_MAX: usize = 256;

fn cached_regex(pattern: &str) -> Result<Arc<regex::Regex>, ExecutionError> {
    if let Some(re) = REGEXES.read().unwrap_or_else(|e| e.into_inner()).get(pattern) {
        return Ok(re.clone());
    }
    let re = Arc::new(regex::Regex::new(pattern).map_err(|err| {
        ExecutionError::function_error("matches", format!("'{pattern}' not a valid regex:\n{err}"))
    })?);
    let mut map = REGEXES.write().unwrap_or_else(|e| e.into_inner());
    if map.len() >= REGEX_CACHE_MAX {
        map.clear();
    }
    map.insert(pattern.to_string(), re.clone());
    Ok(re)
}

fn matches<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let [text, pattern] = args.as_slice() else {
        return Err(ExecutionError::invalid_argument_count(2, args.len()));
    };
    let get = |v: &CowVal<'b, 'v>| {
        v.downcast_ref::<CelString>()
            .map(|s| s.inner().to_string())
            .ok_or_else(|| ExecutionError::function_error("matches", "expected a string"))
    };
    let (text, pattern) = (get(text)?, get(pattern)?);
    Ok(CowVal::owned(CelBool::from(cached_regex(&pattern)?.is_match(&text))))
}

fn arg_str<'a, 'b, 'v>(args: &'a [CowVal<'b, 'v>], f: &str) -> Result<&'a str, ExecutionError> {
    match args {
        [a] => a
            .downcast_ref::<CelString>()
            .map(|s| s.inner())
            .ok_or_else(|| ExecutionError::function_error(f, "expected a string")),
        _ => Err(ExecutionError::invalid_argument_count(1, args.len())),
    }
}

fn dur<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let secs = duration::parse_whole_secs(arg_str(&args, "dur")?)
        .map_err(|e| ExecutionError::function_error("dur", e))?;
    Ok(CowVal::owned(CelInt::from(secs)))
}

/// `date(t, zone)`: the calendar date of `t` (unix seconds, int or double, or a timestamp) in
/// `zone` (an IANA name; `""` is UTC) as `YYYY-MM-DD`.
fn date<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let [t, zone] = args.as_slice() else {
        return Err(ExecutionError::invalid_argument_count(2, args.len()));
    };
    let err = |m: String| ExecutionError::function_error("date", m);
    let utc = if let Some(i) = t.downcast_ref::<CelInt>() {
        chrono::DateTime::from_timestamp(*i.inner(), 0)
    } else if let Some(d) = t.downcast_ref::<CelDouble>() {
        let ms = (*d.inner() * 1000.0).floor();
        (ms.is_finite() && ms.abs() < 9e15)
            .then(|| chrono::DateTime::from_timestamp_millis(ms as i64))
            .flatten()
    } else if let Some(ts) = t.downcast_ref::<CelTimestamp>() {
        Some(ts.inner().to_utc())
    } else {
        return Err(err("expected unix seconds (int or double) or a timestamp".into()));
    };
    let utc = utc.ok_or_else(|| err("time out of range".into()))?;
    let zone = zone
        .downcast_ref::<CelString>()
        .map(|s| s.inner().trim())
        .ok_or_else(|| err("the zone must be a string, such as tz".into()))?;
    let tz = match zone {
        "" => chrono_tz::UTC,
        z => z
            .parse::<chrono_tz::Tz>()
            .map_err(|_| err(format!("unknown time zone `{z}` (example: Europe/London)")))?,
    };
    let day = utc.with_timezone(&tz).format("%Y-%m-%d").to_string();
    Ok(CowVal::owned(CelString::from(day)))
}

fn json<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let [a] = args.as_slice() else {
        return Err(ExecutionError::invalid_argument_count(1, args.len()));
    };
    let v = cel::Value::try_from(a.as_ref())?;
    let j = convert::to_json(&v).map_err(|e| ExecutionError::function_error("json", e))?;
    Ok(CowVal::owned(CelString::from(j.to_string())))
}

fn parse_json<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let v: serde_json::Value = serde_json::from_str(arg_str(&args, "parse_json")?)
        .map_err(|e| ExecutionError::function_error("parse_json", e))?;
    Ok(CowVal::Owned(convert::owned_val(v)))
}

fn trim<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let s = arg_str(&args, "trim")?;
    Ok(CowVal::owned(CelString::from(s.trim().to_string())))
}

fn lower<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    Ok(CowVal::owned(CelString::from(arg_str(&args, "lower")?.to_lowercase())))
}

fn upper<'b, 'v>(args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    Ok(CowVal::owned(CelString::from(arg_str(&args, "upper")?.to_uppercase())))
}

/// The dotted name `e` spells (`optional` → `optional`, `a.b` → `a.b`), if any.
fn qualified_name(e: &IdedExpr) -> Option<String> {
    match &e.expr {
        Expr::Ident(n) => Some(n.clone()),
        Expr::Select(s) if !s.test => Some(format!("{}.{}", qualified_name(&s.operand)?, s.field)),
        _ => None,
    }
}

/// Whether `name` has an overload callable as a method (`x.f()`) or not (`f(x)`), taking `arity`
/// arguments (a method's receiver included).
fn callable(env: &Env, name: &str, method: bool, arity: usize) -> bool {
    env.function(name).is_some_and(|f| {
        f.overloads().any(|o| o.is_member_function() == method && o.arg_types().len() == arity)
    })
}

/// Reject calls no overload can take (unknown name, wrong argument count, `x.f()` for a
/// function only callable as `f(x)` or the reverse), so a typo fails when the config loads
/// rather than when an event arrives. Argument types are only known at evaluation. Operators
/// and macro internals (`_+_`, `!_`, `@in`, …) are handled by the interpreter and skipped.
pub(crate) fn check_functions(e: &IdedExpr, env: &Env) -> Result<(), String> {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match &e.expr {
            Expr::Call(c) => {
                let name = c.func_name.as_str();
                let plain = name.starts_with(|ch: char| ch.is_ascii_alphabetic())
                    && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.');
                let n = c.args.len();
                let ok = match c.target.as_deref() {
                    _ if !plain => true,
                    None => callable(env, name, false, n),
                    // `optional.of(x)` calls the function `optional.of`, not `of` on `optional`.
                    Some(t) => {
                        callable(env, name, true, n + 1)
                            || qualified_name(t)
                                .is_some_and(|ns| callable(env, &format!("{ns}.{name}"), false, n))
                    }
                };
                if !ok {
                    return Err(match (env.function(name), &c.target) {
                        (None, _) => format!("unknown function `{name}`"),
                        (Some(_), None) => {
                            format!("`{name}` cannot be called with {n} argument(s)")
                        }
                        (Some(_), Some(_)) => {
                            format!("`{name}` cannot be called as a method with {n} argument(s)")
                        }
                    });
                }
                stack.extend(c.target.as_deref());
                stack.extend(c.args.iter());
            }
            Expr::Select(s) => stack.push(&s.operand),
            Expr::Comprehension(c) => {
                stack.extend([&c.iter_range, &c.accu_init, &c.loop_cond, &c.loop_step, &c.result])
            }
            Expr::List(l) => stack.extend(l.elements.iter()),
            Expr::Map(m) => {
                for entry in &m.entries {
                    if let cel::common::ast::EntryExpr::MapEntry(me) = &entry.expr {
                        stack.push(&me.key);
                        stack.push(&me.value);
                    }
                }
            }
            Expr::Struct(s) => {
                for entry in &s.entries {
                    match &entry.expr {
                        cel::common::ast::EntryExpr::StructField(f) => stack.push(&f.value),
                        cel::common::ast::EntryExpr::MapEntry(me) => {
                            stack.push(&me.key);
                            stack.push(&me.value);
                        }
                    }
                }
            }
            Expr::Unspecified | Expr::Ident(_) | Expr::Literal(_) => {}
        }
    }
    Ok(())
}
