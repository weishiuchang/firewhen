//! CEL expressions and `{{ }}` templates (SPEC.md §7).
//!
//! CONTRACT (fixed by the scaffold; implementers may add items but must not change these
//! signatures): `Program`, `Template` and `JsonTemplate` are cheap to clone, `Send + Sync`,
//! compiled once and evaluated many times against a context ([`Ctx`]): a JSON object whose
//! top-level keys become CEL variables, or `(name, value)` pairs borrowed from their owners.
//!
//! Evaluation converts only the parts of the context an expression reads (see `convert`), so a
//! large `state` or `steps` costs nothing unless it is used as a whole.

mod convert;
mod duration;
mod env;
mod template;

use convert::{Need, Needs};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Compile or evaluation failure. `src` is the offending expression or template.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ExprError {
    #[error("cannot compile `{src}`: {msg}")]
    Compile { src: String, msg: String },
    #[error("cannot evaluate `{src}`: {msg}")]
    Eval { src: String, msg: String },
}

fn compile_err(src: &str, msg: impl Into<String>) -> ExprError {
    ExprError::Compile { src: src.to_string(), msg: msg.into() }
}

fn eval_err(src: &str, msg: impl Into<String>) -> ExprError {
    ExprError::Eval { src: src.to_string(), msg: msg.into() }
}

/// What an expression reads of its context, or of one value in it.
///
/// Found by scanning the expression when it compiles. The scan errs towards including, never
/// towards leaving out: a comprehension variable named like a context variable counts as reading
/// that variable, for example.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Reads {
    /// Nothing.
    #[default]
    Nothing,
    /// The value as a whole: passed to a function, iterated, compared, or indexed by a computed
    /// key.
    Whole,
    /// Only these fields, each with what is read of it.
    Fields(BTreeMap<String, Reads>),
}

impl Reads {
    fn of(needs: &Needs) -> Self {
        if needs.is_empty() {
            return Reads::Nothing;
        }
        Reads::Fields(needs.iter().map(|(k, n)| (k.clone(), Reads::of_need(n))).collect())
    }

    fn of_need(need: &Need) -> Self {
        match need {
            Need::Full => Reads::Whole,
            Need::Fields(m) => {
                Reads::Fields(m.iter().map(|(k, n)| (k.clone(), Reads::of_need(n))).collect())
            }
        }
    }

    pub fn is_nothing(&self) -> bool {
        *self == Reads::Nothing
    }

    /// What is read of the value at `path` (e.g. `["event", "data"]`): `Whole` when it or a
    /// value containing it is read as a whole.
    pub fn at(&self, path: &[&str]) -> Reads {
        let mut cur = self;
        for field in path {
            match cur {
                Reads::Fields(m) => match m.get(*field) {
                    Some(r) => cur = r,
                    None => return Reads::Nothing,
                },
                other => return other.clone(),
            }
        }
        cur.clone()
    }

    /// Add what `other` reads.
    pub fn merge(&mut self, other: &Reads) {
        match (&mut *self, other) {
            (_, Reads::Nothing) | (Reads::Whole, _) => {}
            (Reads::Fields(a), Reads::Fields(b)) => {
                for (k, v) in b {
                    a.entry(k.clone()).or_default().merge(v);
                }
            }
            (_, o) => *self = o.clone(),
        }
    }

    /// As JSON: `Nothing` → null, `Whole` → true, `Fields` → an object of each field's reads.
    pub fn to_json(&self) -> Value {
        match self {
            Reads::Nothing => Value::Null,
            Reads::Whole => Value::Bool(true),
            Reads::Fields(m) => {
                Value::Object(m.iter().map(|(k, r)| (k.clone(), r.to_json())).collect())
            }
        }
    }
}

/// A parsed expression and what it reads of the context.
struct Compiled {
    src: Arc<str>,
    program: cel::Program,
    needs: Needs,
}

impl Compiled {
    fn new(src: &str) -> Result<Self, ExprError> {
        let env = env::shared();
        let program = env.compile(src).map_err(|e| {
            let msg: Vec<String> =
                e.errors.iter().map(|e| format!("{}:{}: {}", e.pos.0, e.pos.1, e.msg)).collect();
            compile_err(src, msg.join("; "))
        })?;
        env::check_functions(program.expression(), env).map_err(|m| compile_err(src, m))?;
        let mut needs = Needs::new();
        convert::collect_needs(program.expression(), &mut needs);
        Ok(Compiled { src: src.into(), program, needs })
    }

    fn exec(&self, bound: &cel::Context<'_, '_>) -> Result<cel::Value, ExprError> {
        self.program.execute(bound).map_err(|e| eval_err(&self.src, e.to_string()))
    }

    fn exec_json(&self, bound: &cel::Context<'_, '_>) -> Result<Value, ExprError> {
        convert::to_json(&self.exec(bound)?).map_err(|m| eval_err(&self.src, m))
    }
}

/// The variables an evaluation sees: a JSON object whose keys are the variables, or
/// `(name, value)` pairs borrowed from their owners, so large values (an event, every trigger's
/// state, earlier steps' output) are not copied into one object first. Evaluation reads only
/// the variables it uses; a name given twice resolves to its first pair.
#[derive(Debug, Clone, Copy)]
pub enum Ctx<'a> {
    Object(&'a Value),
    Vars(&'a [(&'a str, &'a Value)]),
}

impl<'a> Ctx<'a> {
    fn get(self, name: &str) -> Option<&'a Value> {
        match self {
            Ctx::Object(v) => v.get(name),
            Ctx::Vars(vars) => vars.iter().find(|(n, _)| *n == name).map(|(_, v)| *v),
        }
    }
}

impl<'a> From<&'a Value> for Ctx<'a> {
    fn from(v: &'a Value) -> Self {
        Ctx::Object(v)
    }
}

impl<'a> From<&'a [(&'a str, &'a Value)]> for Ctx<'a> {
    fn from(vars: &'a [(&'a str, &'a Value)]) -> Self {
        Ctx::Vars(vars)
    }
}

/// A CEL context holding the variables `needs` names, converted from `ctx`.
fn bind<'v>(ctx: Ctx<'v>, needs: &Needs) -> cel::Context<'v, 'v> {
    let mut c = cel::Context::with_env(Arc::clone(env::shared()));
    for (name, need) in needs {
        if let Some(v) = ctx.get(name) {
            c.add_variable_as_val(name.as_str(), convert::to_val(v, need));
        }
    }
    c
}

/// A compiled CEL program.
#[derive(Clone)]
pub struct Program {
    src: Arc<str>,
    inner: Arc<Compiled>,
}

impl std::fmt::Debug for Program {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Program").field(&self.src).finish()
    }
}

impl Program {
    /// Compile `src`. Errors are `ExprError::Compile`.
    pub fn compile(src: &str) -> Result<Self, ExprError> {
        let inner = Arc::new(Compiled::new(src)?);
        Ok(Program { src: Arc::clone(&inner.src), inner })
    }

    pub fn source(&self) -> &str {
        &self.src
    }

    /// What the program reads of the context.
    pub fn reads(&self) -> Reads {
        Reads::of(&self.inner.needs)
    }

    /// Whether the program reads the context variable `var` (cheaper than `reads`).
    pub fn uses(&self, var: &str) -> bool {
        self.inner.needs.contains_key(var)
    }

    /// Evaluate against `ctx` (a JSON object, each key a variable, or borrowed variables).
    /// Returns the result as JSON (CEL timestamps → RFC 3339 strings, durations → seconds as
    /// float, bytes → base64 string).
    pub fn eval<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<Value, ExprError> {
        self.inner.exec_json(&bind(ctx.into(), &self.inner.needs))
    }

    /// Like `eval`, but the result must be a bool (anything else is `ExprError::Eval`).
    pub fn eval_bool<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<bool, ExprError> {
        match self.inner.exec(&bind(ctx.into(), &self.inner.needs))? {
            cel::Value::Bool(b) => Ok(b),
            other => Err(eval_err(&self.src, format!("expected a bool, got {}", other.type_of()))),
        }
    }
}

enum Part {
    Text(String),
    Expr(Arc<Compiled>),
}

struct TemplateInner {
    parts: Vec<Part>,
    /// Index into `parts` when the template is one expression plus optional whitespace.
    single: Option<usize>,
    needs: Needs,
}

/// A string with `{{ expr }}` parts. `{{{{` is a literal `{{`.
#[derive(Clone)]
pub struct Template {
    src: Arc<str>,
    inner: Arc<TemplateInner>,
}

impl std::fmt::Debug for Template {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Template").field(&self.src).finish()
    }
}

impl Template {
    /// Parse and compile every embedded expression.
    pub fn parse(src: &str) -> Result<Self, ExprError> {
        let pieces = template::split(src).map_err(|m| compile_err(src, m))?;
        let mut parts = Vec::with_capacity(pieces.len());
        let mut needs = Needs::new();
        for piece in pieces {
            parts.push(match piece {
                template::Piece::Text(t) => Part::Text(t),
                template::Piece::Expr(e) => {
                    let c = Compiled::new(e)?;
                    convert::merge_needs(&mut needs, &c.needs);
                    Part::Expr(Arc::new(c))
                }
            });
        }
        let exprs: Vec<usize> =
            (0..parts.len()).filter(|&i| matches!(parts[i], Part::Expr(_))).collect();
        let blank = parts.iter().all(|p| match p {
            Part::Text(t) => t.trim().is_empty(),
            Part::Expr(_) => true,
        });
        let single = (exprs.len() == 1 && blank).then(|| exprs[0]);
        Ok(Template { src: src.into(), inner: Arc::new(TemplateInner { parts, single, needs }) })
    }

    pub fn source(&self) -> &str {
        &self.src
    }

    /// What the template's expressions read of the context.
    pub fn reads(&self) -> Reads {
        Reads::of(&self.inner.needs)
    }

    /// Whether the template reads the context variable `var` (cheaper than `reads`).
    pub fn uses(&self, var: &str) -> bool {
        self.inner.needs.contains_key(var)
    }

    /// True when the template has no expressions (rendering returns the source unchanged).
    /// With a `{{{{` escape the rendered text differs from the source; see `static_text`.
    pub fn is_static(&self) -> bool {
        self.inner.parts.iter().all(|p| matches!(p, Part::Text(_)))
    }

    /// The rendered text of a template without expressions (`{{{{` already turned into `{{`).
    pub fn static_text(&self) -> Option<&str> {
        match self.inner.parts.as_slice() {
            [] => Some(""),
            [Part::Text(t)] => Some(t),
            _ => None,
        }
    }

    /// Render to a string: string values as-is, null as empty, other values as compact JSON.
    pub fn render<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<String, ExprError> {
        if let Some(t) = self.static_text() {
            return Ok(t.to_string());
        }
        self.render_bound(&bind(ctx.into(), &self.inner.needs))
    }

    fn render_bound(&self, bound: &cel::Context<'_, '_>) -> Result<String, ExprError> {
        let mut out = String::new();
        for part in &self.inner.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Expr(c) => match c.exec(bound)? {
                    cel::Value::String(s) => out.push_str(&s),
                    cel::Value::Null => {}
                    v => {
                        let j = convert::to_json(&v).map_err(|m| eval_err(&c.src, m))?;
                        out.push_str(&j.to_string());
                    }
                },
            }
        }
        Ok(out)
    }

    /// If the whole template is exactly one `{{ expr }}` (surrounding whitespace allowed), return
    /// the expression's typed value; otherwise `Value::String(self.render(ctx)?)`.
    pub fn render_value<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<Value, ExprError> {
        if let Some(t) = self.static_text() {
            return Ok(Value::String(t.to_string()));
        }
        self.render_value_bound(&bind(ctx.into(), &self.inner.needs))
    }

    fn render_value_bound(&self, bound: &cel::Context<'_, '_>) -> Result<Value, ExprError> {
        match self.inner.single.map(|i| &self.inner.parts[i]) {
            Some(Part::Expr(c)) => c.exec_json(bound),
            _ => self.render_bound(bound).map(Value::String),
        }
    }
}

enum Node {
    /// A subtree without expressions, rendered as is.
    Lit(Value),
    Str(Template),
    Arr(Vec<Node>),
    Obj(Vec<(String, Node)>),
}

struct JsonInner {
    root: Node,
    needs: Needs,
}

/// A JSON value whose string leaves (not keys) are templates rendered with `render_value`.
#[derive(Clone)]
pub struct JsonTemplate {
    src: Value,
    inner: Arc<JsonInner>,
}

impl std::fmt::Debug for JsonTemplate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("JsonTemplate").field(&self.src).finish()
    }
}

fn parse_node(v: &Value, needs: &mut Needs) -> Result<Node, ExprError> {
    Ok(match v {
        Value::String(s) => {
            let t = Template::parse(s)?;
            match t.static_text() {
                Some(text) => Node::Lit(Value::String(text.to_string())),
                None => {
                    convert::merge_needs(needs, &t.inner.needs);
                    Node::Str(t)
                }
            }
        }
        Value::Array(items) => {
            let nodes =
                items.iter().map(|i| parse_node(i, needs)).collect::<Result<Vec<_>, _>>()?;
            if nodes.iter().all(|n| matches!(n, Node::Lit(_))) {
                Node::Lit(Value::Array(nodes.into_iter().map(into_lit).collect()))
            } else {
                Node::Arr(nodes)
            }
        }
        Value::Object(map) => {
            let mut entries = Vec::with_capacity(map.len());
            for (k, v) in map {
                entries.push((k.clone(), parse_node(v, needs)?));
            }
            if entries.iter().all(|(_, n)| matches!(n, Node::Lit(_))) {
                Node::Lit(Value::Object(
                    entries.into_iter().map(|(k, n)| (k, into_lit(n))).collect(),
                ))
            } else {
                Node::Obj(entries)
            }
        }
        other => Node::Lit(other.clone()),
    })
}

fn into_lit(n: Node) -> Value {
    match n {
        Node::Lit(v) => v,
        _ => unreachable!("only called on literal nodes"),
    }
}

fn render_node(n: &Node, bound: &cel::Context<'_, '_>) -> Result<Value, ExprError> {
    Ok(match n {
        Node::Lit(v) => v.clone(),
        Node::Str(t) => t.render_value_bound(bound)?,
        Node::Arr(items) => {
            Value::Array(items.iter().map(|i| render_node(i, bound)).collect::<Result<_, _>>()?)
        }
        Node::Obj(entries) => {
            let mut out = serde_json::Map::new();
            for (k, v) in entries {
                out.insert(k.clone(), render_node(v, bound)?);
            }
            Value::Object(out)
        }
    })
}

impl JsonTemplate {
    pub fn parse(v: &Value) -> Result<Self, ExprError> {
        let mut needs = Needs::new();
        let root = parse_node(v, &mut needs)?;
        Ok(JsonTemplate { src: v.clone(), inner: Arc::new(JsonInner { root, needs }) })
    }

    pub fn source(&self) -> &Value {
        &self.src
    }

    /// What the templates in the value read of the context.
    pub fn reads(&self) -> Reads {
        Reads::of(&self.inner.needs)
    }

    /// Whether the templates read the context variable `var` (cheaper than `reads`).
    pub fn uses(&self, var: &str) -> bool {
        self.inner.needs.contains_key(var)
    }

    pub fn render<'a>(&self, ctx: impl Into<Ctx<'a>>) -> Result<Value, ExprError> {
        match &self.inner.root {
            Node::Lit(v) => Ok(v.clone()),
            root => render_node(root, &bind(ctx.into(), &self.inner.needs)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Clone + Send + Sync>() {}

    #[test]
    fn types_are_clone_send_sync() {
        assert_send_sync::<Program>();
        assert_send_sync::<Template>();
        assert_send_sync::<JsonTemplate>();
    }

    /// Binding only the paths an expression reads gives the same result (or the same error) as
    /// converting the whole context.
    #[test]
    fn pruned_binding_matches_full_binding() {
        let ctx = serde_json::json!({
            "event": {"id": 1, "data": {"line": "SEV2 x", "list": [1, {"a": 2}], "s": "str"}},
            "state": {"net": {"value": true, "at": 5}, "web-1": {"value": {"k": [1]}, "at": 6}},
            "steps": {"1": {"ok": true, "json": {"n": 2}}, "2.1": {"ok": false, "json": null}},
            "now": 10,
        });
        let exprs = [
            "state.net.value",
            "state['web-1'].value.k[0] == 1",
            "has(state.net.at) && !has(state.net.fired) && has(state.net)",
            "has(state.gone)",
            "state.gone.value",
            "event.data.s.value",
            "event.data.list[1].a",
            "event.data.list.size() + size(event.data)",
            "state.exists(k, state[k].at > 5)",
            "[state.net].map(state, state.value)",
            "[{'value': 3}].map(state, state.value)[0] + state.net.at",
            "steps['2.1'].json == null && steps['1'].json.n == 2",
            "steps['1']['json']['n'] * now",
            "{'a': state.net}.a.value && event.data == event.data",
            "json(state.net) + json(event.data.list)",
            "event.data.line.matches('SEV[12]') ? event.id : -1",
            "now.value",
            "missing.x",
        ];
        let mut full = Needs::new();
        for name in ["event", "state", "steps", "now"] {
            full.insert(name.to_string(), convert::Need::Full);
        }
        for src in exprs {
            let c = Compiled::new(src).unwrap();
            let pruned = c.exec_json(&bind(Ctx::Object(&ctx), &c.needs));
            let whole = c.exec_json(&bind(Ctx::Object(&ctx), &full));
            assert_eq!(pruned, whole, "{src}");
        }
    }

    /// Borrowed variables evaluate like the same variables in one object.
    #[test]
    fn borrowed_vars_match_an_object() {
        let event = serde_json::json!({"id": 7, "data": {"line": "x"}});
        let state = serde_json::json!({"net": {"value": true}});
        let now = serde_json::json!(10);
        let obj = serde_json::json!({"event": event, "state": state, "now": now});
        let vars = [("event", &event), ("state", &state), ("now", &now)];
        for src in ["event.id + now", "state.net.value && event.data.line == 'x'", "has(steps.a)"] {
            let p = Program::compile(src).unwrap();
            assert_eq!(p.eval(&vars[..]), p.eval(&obj), "{src}");
        }
        let t = Template::parse("{{ event.id }}-{{ now }}").unwrap();
        assert_eq!(t.render(&vars[..]).unwrap(), "7-10");
        assert_eq!(t.render(&obj).unwrap(), "7-10");
    }
}
