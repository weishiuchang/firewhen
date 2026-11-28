use fw_expr::{ExprError, JsonTemplate, Program, Reads, Template};
use serde_json::{Value, json};
use std::time::Instant;

fn ctx() -> Value {
    json!({
        "event": {
            "id": 42, "trigger": "alerts", "at": 1_790_000_000, "at_ms": 1_790_000_000_123i64,
            "kind": "stream", "value": 0.75, "prev": null,
            "data": {"line": "SEV1: api down", "json": {"count": 3, "tags": ["a", "b"]}}
        },
        "state": {
            "net": {"value": true, "prev": false, "at": 1_789_999_000, "fired": 1_789_999_000},
            "deploy": {"value": "v2", "prev": "v1", "at": 1_789_999_700, "fired": null},
            "wce-5xx": {"value": {"rate": 0.02}, "prev": null, "at": 1_789_999_900, "fired": null}
        },
        "steps": {
            "1": {"ok": true, "skipped": false, "exit": 0, "out": " hello \n", "json": null},
            "2.1": {"ok": false, "skipped": false, "exit": 3, "out": "", "json": {"n": 7}}
        },
        "now": 1_790_000_000,
        "now_ms": 1_790_000_000_500i64
    })
}

fn eval(src: &str) -> Value {
    Program::compile(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .eval(&ctx())
        .unwrap_or_else(|e| panic!("{e}"))
}

fn eval_err(src: &str) -> ExprError {
    Program::compile(src).unwrap().eval(&ctx()).expect_err(src)
}

fn truthy(src: &str) {
    assert_eq!(eval(src), json!(true), "{src}");
}

#[test]
fn arithmetic() {
    assert_eq!(eval("1 + 2 * 3"), json!(7));
    assert_eq!(eval("7 / 2"), json!(3));
    assert_eq!(eval("7 % 3"), json!(1));
    assert_eq!(eval("-(2 - 5)"), json!(3));
    assert_eq!(eval("2.5 * 2.0"), json!(5.0));
    assert_eq!(eval("event.data.json.count * 10 + 1"), json!(31));
    assert_eq!(eval("now - state.deploy.at"), json!(300));
    assert!(matches!(eval_err("1 / 0"), ExprError::Eval { .. }));
}

#[test]
fn int_double_mixes() {
    // Comparisons and equality work across int and double; arithmetic needs `double()`.
    truthy("1 < 1.5");
    truthy("1 == 1.0");
    truthy("event.value > 0");
    truthy("event.value < 1");
    truthy("state['wce-5xx'].value.rate >= 0.01");
    truthy("event.data.json.count == 3.0");
    assert_eq!(eval("double(event.data.json.count) * event.value"), json!(2.25));
    assert_eq!(eval("int(2.7)"), json!(2));
    assert!(matches!(eval_err("event.data.json.count * event.value"), ExprError::Eval { .. }));
    // JSON integers are ints, other numbers doubles.
    let p = Program::compile("[type(a) == int, type(b) == double, type(c) == uint]").unwrap();
    let r = p.eval(&json!({"a": 3, "b": 3.0, "c": u64::MAX})).unwrap();
    assert_eq!(r, json!([true, true, true]));
    assert_eq!(
        Program::compile("c").unwrap().eval(&json!({"c": u64::MAX})).unwrap(),
        json!(u64::MAX)
    );
}

#[test]
fn strings() {
    truthy("event.data.line.contains('api')");
    truthy("event.data.line.startsWith('SEV1')");
    truthy("event.data.line.endsWith('down')");
    assert_eq!(eval("size(event.data.line)"), json!(14));
    assert_eq!(eval("event.data.line.size()"), json!(14));
    assert_eq!(eval("trim(steps['1'].out)"), json!("hello"));
    assert_eq!(eval("lower(event.data.line)"), json!("sev1: api down"));
    assert_eq!(eval("upper('straße')"), json!("STRASSE"));
    assert_eq!(eval("event.trigger + '/' + string(event.id)"), json!("alerts/42"));
    assert!(matches!(eval_err("trim(1)"), ExprError::Eval { .. }));
}

#[test]
fn regex_matches() {
    truthy(r#"event.data.line.matches("(?i)sev[12]")"#);
    truthy(r#"matches(event.data.line, "^SEV\\d")"#);
    assert_eq!(eval("event.data.line.matches('^sev')"), json!(false));
    let e = eval_err("event.data.line.matches('(')");
    assert!(e.to_string().contains("not a valid regex"), "{e}");
}

#[test]
fn has_and_missing() {
    truthy("has(event.data.line)");
    truthy("!has(event.data.nope)");
    truthy("has(state.net) && !has(state.gone)");
    truthy("has(steps['2.1'].json.n)");
    // A missing field or variable is an evaluation error that names the expression.
    let e = eval_err("event.data.nope == 1");
    assert_eq!(
        e,
        ExprError::Eval { src: "event.data.nope == 1".into(), msg: "No such key: nope".into() }
    );
    let e = eval_err("probe.ok");
    assert!(
        matches!(&e, ExprError::Eval { src, msg } if src == "probe.ok" && msg.contains("probe")),
        "{e}"
    );
    assert!(matches!(eval_err("state['nope'].value"), ExprError::Eval { .. }));
    // A context that isn't an object has no variables.
    assert!(Program::compile("event").unwrap().eval(&json!([1])).is_err());
    assert_eq!(Program::compile("1").unwrap().eval(&json!(null)).unwrap(), json!(1));
}

#[test]
fn list_macros() {
    truthy("event.data.json.tags.exists(t, t == 'b')");
    truthy("event.data.json.tags.all(t, size(t) == 1)");
    truthy("[1, 2, 3].exists_one(x, x > 2)");
    assert_eq!(eval("[1, 2, 3, 4].filter(x, x % 2 == 0)"), json!([2, 4]));
    assert_eq!(eval("[1, 2, 3].map(x, x * x)"), json!([1, 4, 9]));
    assert_eq!(eval("event.data.json.tags.map(t, upper(t))"), json!(["A", "B"]));
    truthy("'a' in event.data.json.tags");
    truthy("state.exists(k, state[k].value == 'v2')");
    assert_eq!(eval("state.filter(k, state[k].fired != null)"), json!(["net"]));
    assert_eq!(eval("size(steps)"), json!(2));
}

#[test]
fn maps() {
    truthy("state.net.value == true");
    truthy("state['wce-5xx'].value == {'rate': 0.02}");
    truthy("steps['2.1'].json.n == 7 && !steps['2.1'].ok");
    truthy("'net' in state");
    truthy("{'a': {'b': [1, 2]}}.a.b[1] == 2");
    assert_eq!(
        eval("state.deploy"),
        json!({"value": "v2", "prev": "v1", "at": 1_789_999_700, "fired": null})
    );
    assert_eq!(
        eval("{'b': 1, 'a': [true, null], 1: 'x'}"),
        json!({"1": "x", "a": [true, null], "b": 1})
    );
}

#[test]
fn dur_function() {
    assert_eq!(eval("dur('500ms')"), json!(0));
    assert_eq!(eval("dur('90s')"), json!(90));
    assert_eq!(eval("dur('2m')"), json!(120));
    assert_eq!(eval("dur('1h30m')"), json!(5400));
    assert_eq!(eval("dur('1d')"), json!(86400));
    assert_eq!(eval("dur('45')"), json!(45));
    truthy("now - state.deploy.at < dur('10m')");
    let e = eval_err("dur('soon')");
    assert!(e.to_string().contains("invalid duration"), "{e}");
}

#[test]
fn json_functions() {
    assert_eq!(
        eval("json({'b': [1, true, null], 'a': 'x'})"),
        json!(r#"{"a":"x","b":[1,true,null]}"#)
    );
    assert_eq!(eval("json(event.data.json)"), json!(r#"{"count":3,"tags":["a","b"]}"#));
    assert_eq!(eval("json('q\"')"), json!(r#""q\"""#));
    assert_eq!(eval("json(2.5)"), json!("2.5"));
    assert_eq!(eval(r#"parse_json('{"a": {"b": [1, 2.5]}}').a.b"#), json!([1, 2.5]));
    truthy(r#"parse_json('{"ok": true}').ok"#);
    truthy("parse_json(json(state)) == state");
    assert_eq!(eval("parse_json('null')"), json!(null));
    let e = eval_err("parse_json('{')");
    assert!(e.to_string().contains("parse_json"), "{e}");
}

#[test]
fn result_conversion() {
    assert_eq!(eval("timestamp('2026-12-01T09:00:00Z')"), json!("2026-12-01T09:00:00Z"));
    assert_eq!(
        eval("timestamp('2026-12-01T09:00:00.5+01:00')"),
        json!("2026-12-01T09:00:00.500+01:00")
    );
    assert_eq!(eval("duration('1m30s')"), json!(90.0));
    assert_eq!(eval("duration('1.5s')"), json!(1.5));
    assert_eq!(eval("b'hi'"), json!("aGk="));
    assert_eq!(eval("null"), json!(null));
    assert_eq!(eval("[1, 'a', [2.5]]"), json!([1, "a", [2.5]]));
}

#[test]
fn eval_bool() {
    let p = Program::compile("state.net.value && event.kind == 'stream'").unwrap();
    assert!(p.eval_bool(&ctx()).unwrap());
    let p = Program::compile("event.id").unwrap();
    let e = p.eval_bool(&ctx()).unwrap_err();
    assert_eq!(
        e,
        ExprError::Eval { src: "event.id".into(), msg: "expected a bool, got int".into() }
    );
}

#[test]
fn compile_errors() {
    let e = Program::compile("1 +").unwrap_err();
    assert!(matches!(&e, ExprError::Compile { src, .. } if src == "1 +"), "{e}");
    let e = Program::compile("event.data.line.startswith('x')").unwrap_err();
    assert_eq!(
        e,
        ExprError::Compile {
            src: "event.data.line.startswith('x')".into(),
            msg: "unknown function `startswith`".into(),
        }
    );
    assert!(Program::compile("lowercase(x)").is_err());
    let msg = |src: &str| match Program::compile(src).unwrap_err() {
        ExprError::Compile { msg, .. } => msg,
        e => panic!("{e}"),
    };
    assert_eq!(
        msg("steps['1'].out.trim()"),
        "`trim` cannot be called as a method with 0 argument(s)"
    );
    assert_eq!(msg("dur()"), "`dur` cannot be called with 0 argument(s)");
    assert_eq!(msg("lower('a', 'b')"), "`lower` cannot be called with 2 argument(s)");
    assert_eq!(msg("'abc'.size(1)"), "`size` cannot be called as a method with 1 argument(s)");
    assert_eq!(msg("optional.nope(1)"), "unknown function `nope`");
    // Everything the standard library and firewhen declare compiles.
    for ok in [
        "size(x) + int('1') + uint(1) + double(1) + string(1) + bool('true') + bytes('a') + dyn(1)",
        "type(x) == int && timestamp(1).getFullYear() > 0 && duration('1s') > duration('0s')",
        "optional.of(1).hasValue() && x.?y.orValue(1) == 1 && optional.none().hasValue() == false",
        "x.contains('a') || x.startsWith('a') || x.endsWith('a') || x.matches('a') || matches(x, 'a')",
        "dur('1s') + size(json(x)) + size(parse_json('[]')) + size(trim(x) + lower(x) + upper(x))",
        "[1].all(i, i > 0) && [1].exists(i, i > 0) && [1].exists_one(i, i > 0) && has(x.y)",
        "[1].map(i, i) == [1].filter(i, true) && 1 in [1] && !false ? -1 : 2",
    ] {
        Program::compile(ok).unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn program_basics() {
    let p = Program::compile("event.id + 1").unwrap();
    assert_eq!(p.source(), "event.id + 1");
    let q = p.clone();
    assert_eq!(q.eval(&ctx()).unwrap(), json!(43));
    assert_eq!(format!("{p:?}"), r#"Program("event.id + 1")"#);
}

#[test]
fn templates_static() {
    let t = Template::parse("plain text").unwrap();
    assert!(t.is_static());
    assert_eq!(t.static_text(), Some("plain text"));
    assert_eq!(t.render(&ctx()).unwrap(), "plain text");
    assert_eq!(t.render_value(&json!(null)).unwrap(), json!("plain text"));
    let t = Template::parse("").unwrap();
    assert!(t.is_static());
    assert_eq!(t.render(&ctx()).unwrap(), "");
}

#[test]
fn templates_mixed() {
    let t = Template::parse("run {{ event.id }} on {{event.trigger}}: {{ trim(steps['1'].out) }}!")
        .unwrap();
    assert!(!t.is_static());
    assert_eq!(t.static_text(), None);
    assert_eq!(t.render(&ctx()).unwrap(), "run 42 on alerts: hello!");
    let t = Template::parse(
        "v={{ event.prev }}|{{ event.data.json }}|{{ event.value }}|{{ state.net.value }}",
    )
    .unwrap();
    assert_eq!(t.render(&ctx()).unwrap(), r#"v=|{"count":3,"tags":["a","b"]}|0.75|true"#);
    // Not a single expression: always a string.
    assert_eq!(
        t.render_value(&ctx()).unwrap(),
        json!(r#"v=|{"count":3,"tags":["a","b"]}|0.75|true"#)
    );
    assert_eq!(
        Template::parse("{{ 1 }}{{ 2 }}").unwrap().render_value(&ctx()).unwrap(),
        json!("12")
    );
}

#[test]
fn templates_single_expression_typed() {
    let t = Template::parse("{{ event.data.json }}").unwrap();
    assert_eq!(t.render_value(&ctx()).unwrap(), json!({"count": 3, "tags": ["a", "b"]}));
    let t = Template::parse("  {{ event.id + 1 }}\n").unwrap();
    assert_eq!(t.render_value(&ctx()).unwrap(), json!(43));
    assert_eq!(t.render(&ctx()).unwrap(), "  43\n");
    assert_eq!(
        Template::parse("{{ event.prev }}").unwrap().render_value(&ctx()).unwrap(),
        json!(null)
    );
    assert_eq!(
        Template::parse("{{ event.trigger }}").unwrap().render_value(&ctx()).unwrap(),
        json!("alerts")
    );
}

#[test]
fn templates_escapes() {
    let t = Template::parse("{{{{ not an expression }}").unwrap();
    assert!(t.is_static());
    assert_eq!(t.static_text(), Some("{{ not an expression }}"));
    assert_eq!(t.render(&ctx()).unwrap(), "{{ not an expression }}");
    let t = Template::parse("{{{{{{ event.id }} }}").unwrap();
    assert_eq!(t.render(&ctx()).unwrap(), "{{42 }}");
    let t = Template::parse(r#"{{ {"k": {"n": 1}}.k }}"#).unwrap();
    assert_eq!(t.render_value(&ctx()).unwrap(), json!({"n": 1}));
    let t = Template::parse(r#"a{{ "}}" }}b"#).unwrap();
    assert_eq!(t.render(&ctx()).unwrap(), "a}}b");
    assert_eq!(Template::parse("x }} y").unwrap().render(&ctx()).unwrap(), "x }} y");
}

#[test]
fn templates_errors() {
    let e = Template::parse("hello {{ event.id").unwrap_err();
    assert!(
        matches!(&e, ExprError::Compile { src, msg } if src == "hello {{ event.id" && msg.contains("never closed")),
        "{e}"
    );
    assert!(matches!(Template::parse("a {{ }}").unwrap_err(), ExprError::Compile { .. }));
    let e = Template::parse("a {{ 1 + }} b").unwrap_err();
    assert!(matches!(&e, ExprError::Compile { src, .. } if src == "1 +"), "{e}");
    let e = Template::parse("a {{ nope(1) }}").unwrap_err();
    assert!(
        matches!(&e, ExprError::Compile { msg, .. } if msg.contains("unknown function")),
        "{e}"
    );
    let t = Template::parse("id={{ event.missing }}").unwrap();
    let e = t.render(&ctx()).unwrap_err();
    assert_eq!(
        e,
        ExprError::Eval { src: "event.missing".into(), msg: "No such key: missing".into() }
    );
    assert!(t.render_value(&ctx()).is_err());
    assert_eq!(t.source(), "id={{ event.missing }}");
}

#[test]
fn json_template_nesting() {
    let src = json!({
        "q": "{{ event.data.line }}",
        "n": ["{{ 1 + 1 }}", "x {{ 'y' }}", 3, {"deep": "{{ state['wce-5xx'].value }}"}],
        "lit": "{{{{ no }}",
        "keys {{ stay }}": true,
        "static": {"a": [1, "two", null]},
        "count": " {{ event.data.json.count }} "
    });
    let t = JsonTemplate::parse(&src).unwrap();
    assert_eq!(t.source(), &src);
    assert_eq!(
        t.render(&ctx()).unwrap(),
        json!({
            "q": "SEV1: api down",
            "n": [2, "x y", 3, {"deep": {"rate": 0.02}}],
            "lit": "{{ no }}",
            "keys {{ stay }}": true,
            "static": {"a": [1, "two", null]},
            "count": 3
        })
    );
    let t = JsonTemplate::parse(&json!({"a": ["{{{{ x }}", 1]})).unwrap();
    assert_eq!(t.render(&json!(null)).unwrap(), json!({"a": ["{{ x }}", 1]}));
    assert_eq!(
        JsonTemplate::parse(&json!("{{ now }}")).unwrap().render(&ctx()).unwrap(),
        json!(1_790_000_000)
    );
    assert!(JsonTemplate::parse(&json!({"a": ["{{ 1 + }}"]})).is_err());
    let e = JsonTemplate::parse(&json!([{"a": "{{ event.nope }}"}]))
        .unwrap()
        .render(&ctx())
        .unwrap_err();
    assert!(matches!(e, ExprError::Eval { .. }));
}

#[test]
fn shared_across_threads() {
    let p = Program::compile("event.id * 2").unwrap();
    let t = Template::parse("{{ event.trigger }}-{{ event.id }}").unwrap();
    let c = ctx();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..100 {
                    assert_eq!(p.eval(&c).unwrap(), json!(84));
                    assert_eq!(t.render(&c).unwrap(), "alerts-42");
                }
            });
        }
    });
}

/// A context the size of a busy service: 50 triggers with JSON values, a 32 KB stream line and
/// step outputs. Evaluation only converts what the expression reads.
fn reads_json(r: &Reads) -> Value {
    r.to_json()
}

#[test]
fn reads_lists_the_fields_an_expression_uses() {
    let p = Program::compile(
        "has(event.data.service) && event.data['version'] != '' && state.net.value",
    )
    .unwrap();
    let r = p.reads();
    assert_eq!(reads_json(&r.at(&["event", "data"])), json!({"service": true, "version": true}));
    assert_eq!(reads_json(&r.at(&["state"])), json!({"net": {"value": true}}));
    assert!(r.at(&["steps"]).is_nothing());
    assert!(r.at(&["event", "id"]).is_nothing());
    // Below a value read whole, everything is read.
    assert_eq!(
        Program::compile("size(event.data) > 0").unwrap().reads().at(&["event", "data", "x"]),
        Reads::Whole
    );
    assert_eq!(
        Program::compile("json(event)").unwrap().reads().at(&["event", "data"]),
        Reads::Whole
    );
    assert_eq!(reads_json(&Program::compile("now > 1").unwrap().reads()), json!({"now": true}));
    assert!(Program::compile("1 + 2 == 3").unwrap().reads().is_nothing());
}

#[test]
fn reads_of_templates_and_merging() {
    let t = Template::parse("deploying {{ event.data.service }} at {{ event.at }}").unwrap();
    assert_eq!(
        reads_json(&t.reads().at(&["event"])),
        json!({"at": true, "data": {"service": true}})
    );
    assert!(Template::parse("static text").unwrap().reads().is_nothing());
    let j =
        JsonTemplate::parse(&json!({"q": "{{ event.data.query }}", "n": ["{{ steps.a.json.n }}"]}))
            .unwrap();
    assert_eq!(
        reads_json(&j.reads()),
        json!({"event": {"data": {"query": true}}, "steps": {"a": {"json": {"n": true}}}})
    );

    let mut r = t.reads();
    r.merge(&j.reads());
    assert_eq!(reads_json(&r.at(&["event", "data"])), json!({"query": true, "service": true}));
    r.merge(&Program::compile("event.data.exists(k, k == 'x')").unwrap().reads());
    assert_eq!(r.at(&["event", "data"]), Reads::Whole);
    let mut n = Reads::Nothing;
    n.merge(&Reads::Nothing);
    assert!(n.is_nothing());
    assert_eq!(n.to_json(), Value::Null);
}

fn big_ctx() -> Value {
    let mut c = ctx();
    let state = c["state"].as_object_mut().unwrap();
    for i in 0..50 {
        let value = json!({"items": (0..20).map(|j| json!({"id": j, "name": format!("item-{j}")})).collect::<Vec<_>>()});
        state
            .insert(format!("t{i}"), json!({"value": value, "prev": null, "at": 1, "fired": null}));
    }
    c["event"]["data"]["line"] = json!(format!("SEV1 {}", "x".repeat(32 << 10)));
    c["steps"]["1"]["out"] = json!("y".repeat(64 << 10));
    c
}

fn per_eval(n: u32, mut f: impl FnMut()) -> std::time::Duration {
    for _ in 0..n / 100 {
        f();
    }
    let start = Instant::now();
    for _ in 0..n {
        f();
    }
    start.elapsed() / n
}

#[test]
fn micro_benchmark() {
    const N: u32 = 100_000;
    let debug = cfg!(debug_assertions);
    let c = big_ctx();
    let gate = Program::compile(
        "state.net.value == true && now - state.deploy.at < dur('10m') && event.data.line.startsWith('SEV')",
    )
    .unwrap();
    let cond = per_eval(N, || assert!(gate.eval_bool(&c).unwrap()));
    let tpl =
        Template::parse("{{ event.trigger }} fired at {{ event.at }} ({{ state.deploy.value }})")
            .unwrap();
    let render = per_eval(N, || assert!(!tpl.render(&c).unwrap().is_empty()));
    // cel 0.16 compiles the pattern of `matches()` on every call (`regex::Regex::new` in its
    // `string.rs`), which dominates this gate; caching it needs the `regex` crate as a direct
    // dependency. Measured with fewer iterations and not asserted.
    let re_gate =
        Program::compile(r#"event.data.line.matches("(?i)sev[12]") && state.net.value == true"#)
            .unwrap();
    let re =
        per_eval(if debug { 2_000 } else { 10_000 }, || assert!(re_gate.eval_bool(&c).unwrap()));
    println!(
        "fw-expr per eval ({}): gate {cond:?}, 3-part template {render:?}, gate with matches() {re:?}",
        if debug { "debug" } else { "release" },
    );
    if !debug {
        assert!(cond.as_micros() < 50, "condition took {cond:?} per eval");
        assert!(render.as_micros() < 50, "template took {render:?} per render");
    }
}

#[test]
fn date_gives_the_local_calendar_date() {
    let at = |src: &str, ctx: Value| Program::compile(src).unwrap().eval(&ctx).unwrap();
    // 2026-03-29 00:30 UTC is 01:30 GMT; BST starts at 01:00 UTC.
    let c = json!({"t": 1_774_744_200, "tz": "Europe/London"});
    assert_eq!(at("date(t, tz)", c.clone()), json!("2026-03-29"));
    assert_eq!(at("date(t, 'America/New_York')", c.clone()), json!("2026-03-28"));
    assert_eq!(at("date(t, '')", c.clone()), json!("2026-03-29"));
    assert_eq!(at("date(double(t) + 0.9, 'UTC')", c.clone()), json!("2026-03-29"));
    assert_eq!(
        at("date(timestamp('2026-12-31T23:30:00Z'), 'Asia/Tokyo')", c.clone()),
        json!("2027-01-01")
    );
    // A day that starts at 04:00: 03:00 local still counts as the day before.
    let early = json!({"t": 1_796_871_600, "tz": "Europe/London"}); // 2026-12-10 03:00 GMT
    assert_eq!(at("date(t - dur('4h'), tz)", early.clone()), json!("2026-12-09"));
    assert_eq!(at("date(t, tz)", early), json!("2026-12-10"));
    for (src, msg) in [
        ("date(t, 'Mars/Base')", "unknown time zone `Mars/Base`"),
        ("date('today', tz)", "expected unix seconds"),
        ("date(t, 5)", "no matching overload for 'date'"),
    ] {
        let e = Program::compile(src).unwrap().eval(&c).expect_err(src).to_string();
        assert!(e.contains(msg), "{src}: {e}");
    }
    let e = Program::compile("date(t)").expect_err("one argument").to_string();
    assert!(e.contains("`date` cannot be called with 1 argument"), "{e}");
}
