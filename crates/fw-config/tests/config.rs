//! ConfigManager behaviour: validation, compile results, load/cache/last-good, writes, watcher.

use fw_config::{ConfigManager, LoadReport};
use fw_core::compiled::{CompiledAction, CompiledRule, CompiledTrigger, StepKind, Wake};
use fw_core::control::{ControlError, Kind, ObjectInfo};
use fw_core::history::{CacheEntry, ConfigCache};
use fw_core::spec::{FileWatchMode, Missed, OnError, Overlap};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn setup() -> (tempfile::TempDir, Arc<ConfigManager>) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ConfigManager::open(&dir.path().join("config"), None).unwrap();
    (dir, mgr)
}

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn trigger<'a>(r: &'a LoadReport, name: &str) -> &'a Arc<CompiledTrigger> {
    r.triggers.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("no trigger {name}"))
}

fn rule<'a>(r: &'a LoadReport, name: &str) -> &'a Arc<CompiledRule> {
    r.rules.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("no rule {name}"))
}

fn info<'a>(r: &'a LoadReport, kind: Kind, name: &str) -> &'a ObjectInfo {
    r.objects
        .iter()
        .find(|o| o.kind == kind && o.name == name)
        .unwrap_or_else(|| panic!("no object {name}"))
}

fn errors(mgr: &ConfigManager, kind: Kind, yaml: &str) -> String {
    match mgr.validate(kind, yaml) {
        Ok(w) => panic!("expected errors for {yaml:?}, got Ok({w:?})"),
        Err(e) => e.join("\n"),
    }
}

fn exec_stdin(r: &CompiledRule, step: usize) -> &fw_core::expr::Template {
    match &r.steps[step].kind {
        StepKind::Action(CompiledAction::Exec { stdin: Some(t), .. }) => t,
        other => panic!("not an exec step with stdin: {other:?}"),
    }
}

#[test]
fn trigger_validation_errors() {
    let (_d, mgr) = setup();
    let cases = [
        ("every: 2m\ncron: '* * * * *'\n", "trigger: at most one wake source, found every, cron"),
        ("every: 0\n", "every: must be greater than 0"),
        ("cron: '* * *'\n", "has 3 fields; expected 5, or 6 with seconds first"),
        ("cron: '61 * * * *'\n", "cron: `61 * * * *`:"),
        ("cron: '@daily'\n", "expected 5, or 6"),
        ("at: tomorrow\n", "at: `tomorrow` is not RFC 3339"),
        ("at: '2026-03-29 01:30'\ntz: Europe/London\n", "does not exist in Europe/London"),
        ("file: []\n", "file: needs at least one path"),
        ("file: ''\n", "file: empty path"),
        ("stream: []\n", "stream: needs a command"),
        ("tz: Mars/Base\n", "tz: unknown time zone `Mars/Base`"),
        ("poll: 1s\n", "poll: only for file triggers"),
        ("file: /x\npoll: 0\n", "poll: must be greater than 0"),
        ("restart: 1s\n", "restart: only for stream triggers"),
        ("missed: skip\n", "missed: only for time triggers"),
        ("settle: 0\n", "settle: must be greater than 0"),
        ("if: 'a &&'\n", "if: cannot compile"),
        ("value: 'nope('\n", "value: cannot compile"),
        ("probe: {}\n", "probe: needs one of exec, script, http or mcp"),
        (
            "probe: {exec: [x], http: {url: 'https://x/'}}\n",
            "exactly one of exec, script, http, mcp (found exec, http)",
        ),
        (
            "probe: {http: {url: 'https://x/'}, stdin: hi}\n",
            "probe: stdin, env and cwd are only for exec and script",
        ),
        (
            "probe: {mcp: {server: s, tool: t}, cwd: /}\n",
            "stdin, env and cwd are only for exec and script",
        ),
        ("probe: {exec: []}\n", "probe: exec: needs a command"),
        (
            "probe: {exec: [x], script: y}\n",
            "exactly one of exec, script, http, mcp (found exec, script)",
        ),
        ("probe: {script: ' '}\n", "probe: script: needs a script"),
        ("probe: {script: 'echo hi'}\n", "probe: script: needs a shebang"),
        (
            "probe: {script: '#!/bin/sh', env: {'A=B': v}}\n",
            "probe: script: env: invalid variable name `A=B`",
        ),
        ("probe: {script: '#!/bin/sh', stdin: '{{ ( }}'}\n", "probe: script: stdin:"),
        ("probe: {script: [x]}\n", "expected string scalar"),
        ("probe: {exec: ['{{ x( }}']}\n", "probe: exec[0]: cannot compile"),
        ("probe: {exec: [x], env: {'A=B': v}}\n", "probe: exec: env: invalid variable name `A=B`"),
        ("probe: {exec: [x], env: {A: '{{ }}'}}\n", "probe: exec: env.A:"),
        ("probe: {exec: [x], cwd: '{{ ( }}'}\n", "probe: exec: cwd:"),
        ("probe: {exec: [x], stdin: '{{ ( }}'}\n", "probe: exec: stdin:"),
        ("probe: {exec: [x], timeout: 0}\n", "probe: timeout: must be greater than 0"),
        ("probe: {http: {url: 'ftp://x/'}}\n", "`ftp://x/` is not an http:// or https:// URL"),
        ("probe: {http: {url: 'https://x/', method: 'GE T'}}\n", "invalid method `GE T`"),
        (
            "probe: {http: {url: 'https://x/', headers: {'Bad Name': v}}}\n",
            "invalid header name `Bad Name`",
        ),
        (
            "probe: {http: {url: 'https://x/', body: a, json: {a: 1}}}\n",
            "body and json are exclusive",
        ),
        (
            "probe: {http: {url: 'https://x/', json: {a: '{{ ( }}'}}}\n",
            "probe: http.json: cannot compile",
        ),
        ("probe: {http: {url: '{{ ( }}'}}\n", "probe: http.url: cannot compile"),
        ("probe: {mcp: {server: '', tool: t}}\n", "probe: mcp.server: empty"),
        ("probe: {mcp: {server: s, tool: ''}}\n", "probe: mcp.tool: empty"),
        ("probe: {mcp: {server: s, tool: t, args: [1]}}\n", "probe: mcp.args: must be a mapping"),
        (
            "probe: {mcp: {server: s, tool: t, args: {q: '{{ ( }}'}}}\n",
            "probe: mcp.args: cannot compile",
        ),
        ("probe: {exec: [cat], stdin: {path: x}}\n", "`stdin` must be text or {template: <name>}"),
        ("evry: 2m\n", "unknown field `evry`"),
        ("every: 2x\n", "invalid duration `2x`"),
        ("enabled: maybe\n", "line 1"),
        ("missed: twice\nevery: 1m\n", "unknown variant"),
        ("every: [2m\n", "line 1, column 8"),
    ];
    for (yaml, want) in cases {
        let e = errors(&mgr, Kind::Trigger, yaml);
        assert!(e.contains(want), "{yaml:?}: expected {want:?} in:\n{e}");
    }
}

#[test]
fn scripts_run_with_their_shebang_and_are_not_templates() {
    use fw_core::action::ResolvedAction;
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(
        &root,
        "triggers/disk.yaml",
        "every: 1m\nprobe:\n  script: |\n    #!/bin/sh\n    df -P / | awk 'NR==2 {print $5+0}'\n",
    );
    put(
        &root,
        "rules/say.yaml",
        "on: disk\ndo:\n  - script: |\n      #!/usr/bin/env python3\n      import os\n      print(\"{{ x }}\", os.environ[\"WHO\"])\n    env: {WHO: '{{ event.data.who }}'}\n    cwd: work\n",
    );
    let r = mgr.load();
    assert_eq!(r.errors, 0, "{:?}", r.objects);
    let render = |a: &CompiledAction| match a.render(&json!({"event": {"data": {"who": "bob"}}})) {
        Ok(ResolvedAction::Exec(e)) => e,
        other => panic!("{other:?}"),
    };
    let probe = render(trigger(&r, "disk").probe.as_ref().unwrap());
    assert_eq!(probe.script.as_deref(), Some("#!/bin/sh\ndf -P / | awk 'NR==2 {print $5+0}'\n"));
    assert!(probe.argv.is_empty());
    let StepKind::Action(a) = &rule(&r, "say").steps[0].kind else { panic!() };
    let step = render(a);
    assert_eq!(
        step.script.as_deref(),
        Some("#!/usr/bin/env python3\nimport os\nprint(\"{{ x }}\", os.environ[\"WHO\"])\n")
    );
    assert_eq!(step.env, [("WHO".to_string(), "bob".to_string())]);
    assert_eq!(step.cwd.as_deref(), Some("work"));
    assert_eq!(step.stdin, None, "the event as JSON, as for exec");

    // `{{ … }}` reading firewhen's variables was meant as a template: a warning says how to
    // pass the value. A script's own `{{ }}` (a Go template) is left alone.
    let w = mgr
        .validate(
            Kind::Rule,
            "on: disk\ndo: [{script: \"#!/bin/sh\necho '{{ event.data.who }}'\"}]\n",
        )
        .unwrap();
    assert_eq!(
        w,
        ["step 1: script: {{ … }} is not expanded in scripts; pass the value through env: \
          {NAME: \"{{ … }}\"} and use it in the script"]
    );
    let go = "on: disk\ndo: [{script: \"#!/bin/sh\ndocker inspect -f '{{.State.Status}}' web\"}]\n";
    assert_eq!(mgr.validate(Kind::Rule, go).unwrap(), Vec::<String>::new());
    let e = errors(&mgr, Kind::Rule, "on: disk\ndo: [{script: '#!/bin/sh', emit: disk}]\n");
    assert!(
        e.contains("emit is a step of its own, not combined with exec, script, http or mcp"),
        "{e}"
    );
}

#[test]
fn rule_validation_errors() {
    let (_d, mgr) = setup();
    let cases = [
        ("on: []\ndo: [{exec: [x]}]\n", "on: needs at least one trigger"),
        ("on: Bad\ndo: [{exec: [x]}]\n", "on: invalid trigger name `Bad`"),
        ("on: a\ndo: []\n", "do: needs at least one step"),
        ("on: a\nconcurrency: 0\ndo: [{exec: [x]}]\n", "concurrency: must be at least 1"),
        ("on: a\ncooldown: 0\ndo: [{exec: [x]}]\n", "cooldown: must be greater than 0"),
        ("on: a\ntimeout: 0\ndo: [{exec: [x]}]\n", "timeout: must be greater than 0"),
        ("on: a\nif: '1 +'\ndo: [{exec: [x]}]\n", "if: cannot compile"),
        (
            "on: a\ndo: [{}]\n",
            "step 1: needs one of exec, script, http, mcp, enable, disable or emit",
        ),
        (
            "on: a\ndo: [{id: x}]\n",
            "step 1: needs one of exec, script, http, mcp, enable, disable or emit",
        ),
        ("on: a\ndo: [{parallel: []}]\n", "step 1: parallel: needs at least one step"),
        (
            "on: a\ndo: [{parallel: [{exec: [x]}], exec: [y]}]\n",
            "either an action or a parallel group, not both",
        ),
        (
            "on: a\ndo: [{parallel: [{exec: [x]}], timeout: 1s}]\n",
            "belong on the steps inside parallel",
        ),
        (
            "on: a\ndo: [{parallel: [{exec: [x]}], env: {A: b}}]\n",
            "belong on the steps inside parallel",
        ),
        ("on: a\ndo: [{id: x, exec: [a]}, {id: x, exec: [b]}]\n", "step 2: duplicate step id `x`"),
        ("on: a\ndo: [{exec: [a]}, {id: '1', exec: [b]}]\n", "step 2: duplicate step id `1`"),
        (
            "on: a\ndo: [{exec: [a]}, {parallel: [{exec: [b]}, {id: '2.1', exec: [c]}]}]\n",
            "step 2.2: duplicate step id `2.1`",
        ),
        ("on: a\ndo: [{id: 'has space', exec: [a]}]\n", "step 1: invalid id `has space`"),
        ("on: a\ndo: [{exec: [a], retry: 0}]\n", "step 1: retry: attempts must be at least 1"),
        (
            "on: a\ndo: [{exec: [a], retry: {attempts: 0, backoff: 1s}}]\n",
            "attempts must be at least 1",
        ),
        (
            "on: a\ndo: [{exec: [a], retry: {attempts: 2, wait: 1s}}]\n",
            "`retry` must be a number of attempts",
        ),
        ("on: a\ndo: [{exec: [a], if: 'x =='}]\n", "step 1: if: cannot compile"),
        (
            "on: a\ndo: [{exec: [a]}, {parallel: [{exec: [b]}, {http: {url: x}}]}]\n",
            "step 2.2: http.url: `x` is not",
        ),
        (
            "on: a\ndo: [{parallel: [{exec: [b], timeout: 0}]}]\n",
            "step 1.1: timeout: must be greater than 0",
        ),
        ("on: a\noverlap: sometimes\ndo: [{exec: [x]}]\n", "unknown variant `sometimes`"),
        ("on: a\ndo: [{exec: [a], on_error: maybe}]\n", "unknown variant `maybe`"),
        ("on: a\ndo: [{exec: [a], bogus: 1}]\n", "unknown field `bogus`"),
        ("description: x\n", "missing field `on`"),
        ("", "a rule needs `on` and `do`"),
    ];
    for (yaml, want) in cases {
        let e = errors(&mgr, Kind::Rule, yaml);
        assert!(e.contains(want), "{yaml:?}: expected {want:?} in:\n{e}");
    }
}

#[test]
fn warnings_for_unknown_triggers_and_mcp_servers() {
    let (_d, mgr) = setup();
    put(mgr.root(), "triggers/known.yaml", "every: 1m\n");
    put(mgr.root(), "firewhen.yaml", "mcp_servers: {tools: {url: 'http://127.0.0.1:9/mcp'}}\n");
    mgr.load();
    let w = mgr
        .validate(Kind::Rule, "on: [known, nope]\ndo: [{mcp: {server: nowhere, tool: t}}, {mcp: {server: tools, tool: t}}]\n")
        .unwrap();
    assert_eq!(
        w,
        ["on: unknown trigger `nope`", "step 1: mcp.server: `nowhere` is not in mcp_servers"]
    );
    let w = mgr.validate(Kind::Trigger, "probe: {mcp: {server: tools, tool: t}}\n").unwrap();
    assert!(w.is_empty(), "{w:?}");
}

#[test]
fn once_triggers_and_enable_disable_steps() {
    use fw_core::action::{ResolvedAction, SwitchSpec};
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/unlock.yaml", "once: true\n");
    put(&root, "triggers/daily.yaml", "cron: '0 4 * * *'\n");
    put(
        &root,
        "rules/rearm.yaml",
        "on: daily\ndo:\n  - enable: unlock\n  - id: off\n    disable: [daily, unlock, daily]\n",
    );
    let r = mgr.load();
    assert_eq!(r.errors, 0, "{:?}", r.objects);
    assert!(trigger(&r, "unlock").once);
    assert!(!trigger(&r, "daily").once);
    let ru = rule(&r, "rearm");
    let actions: Vec<ResolvedAction> = ru
        .steps
        .iter()
        .map(|s| match &s.kind {
            StepKind::Action(a @ CompiledAction::Switch { .. }) => a.render(&json!({})).unwrap(),
            other => panic!("{other:?}"),
        })
        .collect();
    let names = |v: &[&str]| SwitchSpec { triggers: v.iter().map(|s| s.to_string()).collect() };
    assert_eq!(
        actions,
        [
            ResolvedAction::Enable(names(&["unlock"])),
            ResolvedAction::Disable(names(&["daily", "unlock"]))
        ]
    );
    assert_eq!((ru.steps[0].id.as_str(), ru.steps[1].id.as_str()), ("1", "off"));

    // Unknown names are warnings, as in `on:` (the trigger may come later).
    let w = mgr.validate(Kind::Rule, "on: daily\ndo: [{enable: [unlock, nope]}]\n").unwrap();
    assert_eq!(w, ["step 1: enable: unknown trigger `nope`"]);
    let cases = [
        (
            "do: [{enable: [a], disable: [b]}]",
            "step 1: a step has either enable or disable, not both",
        ),
        ("do: [{enable: [a], exec: [x]}]", "step 1: enable is a step of its own"),
        (
            "do: [{disable: [a], timeout: 5s}]",
            "step 1: stdin, env, cwd and timeout don't apply to disable",
        ),
        ("do: [{enable: []}]", "step 1: enable: needs at least one trigger name"),
        ("do: [{enable: ['{{ event.data.t }}']}]", "invalid trigger name `{{ event.data.t }}`"),
        ("do: [{parallel: [{enable: [a]}], disable: [b]}]", "either an action or a parallel group"),
    ];
    for (body, want) in cases {
        let yaml = format!("on: daily\n{body}\n");
        let e = errors(&mgr, Kind::Rule, &yaml);
        assert!(e.contains(want), "{yaml:?}: expected {want:?} in:\n{e}");
    }
    // Probes can't switch triggers.
    let e = errors(&mgr, Kind::Trigger, "every: 1m\nprobe: {enable: [a]}\n");
    assert!(e.contains("unknown field `enable`"), "{e}");
}

#[test]
fn compiled_defaults_and_shapes() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "firewhen.yaml", "tz: Europe/London\n");
    put(&root, "triggers/empty.yaml", "# event-only\n");
    put(
        &root,
        "triggers/web.yaml",
        "every: 90s\nprobe: {http: {url: 'https://example.com/'}}\nsettle: 1m\n",
    );
    put(&root, "triggers/cron.yaml", "cron: ' 0 9 * * 1-5 '\nmissed: skip\n");
    put(&root, "triggers/cron6.yaml", "cron: '30 0 9 * * *'\n");
    put(&root, "triggers/once.yaml", "at: '2026-12-01 09:00'\n");
    put(&root, "triggers/once-tokyo.yaml", "at: '2026-12-01T09:00'\ntz: Asia/Tokyo\n");
    put(&root, "triggers/once-utc.yaml", "at: '2026-12-01T09:00:00Z'\n");
    put(&root, "triggers/files.yaml", "file: [inbox, /abs/path]\npoll: 2s\n");
    put(&root, "triggers/one-file.yaml", "file: notes.txt\n");
    put(
        &root,
        "triggers/tail.yaml",
        "stream: [tail, -F, /x]\nenabled: false\ndescription: tails\n",
    );
    put(
        &root,
        "triggers/tail2.yaml",
        "stream: [tail, -F, /x]\nrestart: 5s\nif: wake.data.line != ''\nvalue: wake.data.line\n",
    );
    put(
        &root,
        "rules/r.yaml",
        concat!(
            "on: [web, web, cron]\n",
            "do:\n",
            "  - http: {url: 'https://example.com/{{ event.id }}', method: post, json: {v: '{{ event.value }}'}}\n",
            "  - id: group\n",
            "    parallel:\n",
            "      - exec: [echo, a]\n",
            "        retry: 3\n",
            "      - id: b\n",
            "        exec: [echo, b]\n",
            "        retry: {attempts: 2, backoff: 5s}\n",
            "        on_error: continue\n",
            "        timeout: 30s\n",
            "  - mcp: {server: s, tool: t}\n",
        ),
    );
    let r = mgr.load();
    assert_eq!(r.errors, 0, "{:?}", r.objects);
    assert_eq!(r.triggers.len(), 11);

    let t = trigger(&r, "empty");
    assert!(
        matches!(t.wake, Wake::Manual)
            && t.enabled
            && !t.has_value()
            && t.tz == chrono_tz::Europe::London
    );
    let t = trigger(&r, "web");
    assert!(matches!(t.wake, Wake::Every(d) if d == Duration::from_secs(90)));
    assert_eq!(t.settle, Some(Duration::from_secs(60)));
    assert_eq!(t.missed, Missed::Once);
    match t.probe.as_ref().unwrap() {
        CompiledAction::Http { method, conditional, timeout, .. } => {
            assert_eq!(method, "GET");
            assert!(*conditional, "probes default to conditional GETs");
            assert_eq!(*timeout, Duration::from_secs(60));
        }
        other => panic!("{other:?}"),
    }
    let t = trigger(&r, "cron");
    assert!(matches!(&t.wake, Wake::Cron(c) if c == "0 9 * * 1-5"));
    assert_eq!(t.missed, Missed::Skip);
    assert!(matches!(&trigger(&r, "cron6").wake, Wake::Cron(c) if c == "30 0 9 * * *"));
    // 2026-12-01 09:00 in London is UTC (no DST in December); Tokyo is UTC+9.
    assert!(matches!(trigger(&r, "once").wake, Wake::At(1_796_115_600_000)));
    assert!(matches!(trigger(&r, "once-utc").wake, Wake::At(1_796_115_600_000)));
    assert!(
        matches!(trigger(&r, "once-tokyo").wake, Wake::At(ms) if ms == 1_796_115_600_000 - 9 * 3_600_000)
    );
    assert_eq!(trigger(&r, "once-tokyo").tz, chrono_tz::Asia::Tokyo);
    match &trigger(&r, "files").wake {
        Wake::File { paths, poll } => {
            assert_eq!(paths, &[root.join("inbox"), "/abs/path".into()]);
            assert_eq!(*poll, Some(Duration::from_secs(2)));
        }
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(&trigger(&r, "one-file").wake, Wake::File { paths, poll: None } if paths == &[root.join("notes.txt")])
    );
    let t = trigger(&r, "tail");
    assert!(
        matches!(&t.wake, Wake::Stream { argv, restart } if argv == &["tail", "-F", "/x"] && *restart == Duration::from_secs(1))
    );
    assert!(!t.enabled);
    assert_eq!(info(&r, Kind::Trigger, "tail").description.as_deref(), Some("tails"));
    assert!(!info(&r, Kind::Trigger, "tail").enabled);
    let t = trigger(&r, "tail2");
    assert!(matches!(&t.wake, Wake::Stream { restart, .. } if *restart == Duration::from_secs(5)));
    assert!(t.gate.is_some() && t.value.is_some() && t.has_value());

    let ru = rule(&r, "r");
    assert_eq!(ru.on, ["web", "cron"]);
    assert_eq!(
        (ru.concurrency, ru.overlap, ru.cooldown, ru.timeout),
        (1, Overlap::Queue, None, None)
    );
    let ids: Vec<&str> = ru.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["1", "group", "3"]);
    match &ru.steps[0].kind {
        StepKind::Action(a @ CompiledAction::Http { method, conditional, timeout, .. }) => {
            assert_eq!(method, "POST");
            assert!(!conditional, "steps default to plain requests");
            assert_eq!(*timeout, Duration::from_secs(600));
            let ctx = json!({"event": {"id": 7, "value": {"k": [1]}}});
            let fw_core::action::ResolvedAction::Http(h) = a.render(&ctx).unwrap() else {
                panic!()
            };
            assert_eq!(h.url, "https://example.com/7");
            assert_eq!(h.body.as_deref(), Some(r#"{"v":{"k":[1]}}"#));
        }
        other => panic!("{other:?}"),
    }
    let StepKind::Parallel(children) = &ru.steps[1].kind else { panic!() };
    let child_ids: Vec<&str> = children.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(child_ids, ["2.1", "b"]);
    assert_eq!(children[0].retry.attempts, 3);
    assert_eq!(children[0].retry.backoff, Duration::from_secs(1));
    assert_eq!(children[0].on_error, OnError::Stop);
    assert_eq!(children[1].retry.attempts, 2);
    assert_eq!(children[1].retry.backoff, Duration::from_secs(5));
    assert_eq!(children[1].on_error, OnError::Continue);
    assert!(
        matches!(&children[1].kind, StepKind::Action(a) if a.timeout() == Duration::from_secs(30))
    );
    match &ru.steps[2].kind {
        StepKind::Action(a @ CompiledAction::Mcp { .. }) => {
            let fw_core::action::ResolvedAction::Mcp(m) = a.render(&json!({})).unwrap() else {
                panic!()
            };
            assert_eq!(m.args, json!({}));
        }
        other => panic!("{other:?}"),
    }
    // Hash = content hash of the file; nothing is running from an earlier version.
    let i = info(&r, Kind::Rule, "r");
    assert_eq!(i.hash, i.running_hash);
    assert_eq!(i.hash.as_deref(), Some(ru.hash.as_str()));
    assert!(i.path.ends_with("rules/r.yaml"), "{}", i.path);
}

#[test]
fn settings_errors_keep_previous_settings() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    let r = mgr.load();
    assert_eq!(r.settings, Default::default());
    assert!(r.settings_error.is_none());
    put(&root, "firewhen.yaml", "tz: Asia/Tokyo\nmax_concurrent_actions: 4\n");
    let r = mgr.load();
    assert_eq!(r.settings.tz.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(r.errors, 0);
    put(&root, "firewhen.yaml", "tz: Nowhere/City\n");
    let r = mgr.load();
    assert!(
        r.settings_error.as_deref().unwrap().starts_with("firewhen.yaml: tz: unknown time zone"),
        "{:?}",
        r.settings_error
    );
    assert_eq!(r.settings.max_concurrent_actions, Some(4), "previous settings stay in effect");
    assert_eq!(r.errors, 1);
    put(&root, "firewhen.yaml", "listen: [\n");
    let r = mgr.load();
    assert!(r.settings_error.as_deref().unwrap().contains("line 1"), "{:?}", r.settings_error);
    fs::remove_file(root.join("firewhen.yaml")).unwrap();
    let r = mgr.load();
    assert_eq!(r.settings, Default::default());
    assert_eq!(r.errors, 0);
}

#[derive(Default)]
struct FakeCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    puts: Mutex<Vec<String>>,
    retains: Mutex<Vec<Vec<String>>>,
}

impl ConfigCache for FakeCache {
    fn get(&self, path: &str) -> Option<CacheEntry> {
        self.entries.lock().get(path).cloned()
    }
    fn put(&self, entry: CacheEntry) {
        self.puts.lock().push(entry.path.clone());
        self.entries.lock().insert(entry.path.clone(), entry);
    }
    fn retain(&self, paths: &[String]) {
        self.retains.lock().push(paths.to_vec());
        self.entries.lock().retain(|k, _| paths.contains(k));
    }
}

#[test]
fn cache_hit_skips_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let cache = Arc::new(FakeCache::default());
    let mgr = ConfigManager::open(&root, Some(cache.clone())).unwrap();
    put(&root, "firewhen.yaml", "max_concurrent_actions: 3\n");
    put(&root, "triggers/t.yaml", "description: from file\nevery: 1m\n");
    put(&root, "rules/r.yaml", "on: t\ndo: [{exec: [echo]}]\n");
    let r = mgr.load();
    assert_eq!(r.errors, 0);
    let mut puts = cache.puts.lock().clone();
    puts.sort();
    assert_eq!(puts, ["firewhen.yaml", "rules/r.yaml", "triggers/t.yaml"]);
    assert_eq!(
        *cache.retains.lock(),
        [vec!["firewhen.yaml".to_string(), "triggers/t.yaml".into(), "rules/r.yaml".into()]]
    );

    // Tamper with the cached parse: a new manager that uses it shows the cached form, which
    // proves the YAML was not parsed again.
    {
        let mut entries = cache.entries.lock();
        let t = entries.get_mut("triggers/t.yaml").unwrap();
        t.parsed["description"] = json!("from cache");
        let s = entries.get_mut("firewhen.yaml").unwrap();
        s.parsed["max_concurrent_actions"] = json!(7);
    }
    cache.puts.lock().clear();
    let mgr2 = ConfigManager::open(&root, Some(cache.clone())).unwrap();
    let r = mgr2.load();
    assert_eq!(trigger(&r, "t").spec.description.as_deref(), Some("from cache"));
    assert_eq!(info(&r, Kind::Trigger, "t").description.as_deref(), Some("from cache"));
    assert_eq!(r.settings.max_concurrent_actions, Some(7));
    assert!(cache.puts.lock().is_empty(), "cache hits are not written back");

    // A changed file (size and hash differ) is parsed again and re-cached.
    put(&root, "triggers/t.yaml", "description: edited\nevery: 2m\n");
    let r = mgr2.load();
    assert_eq!(trigger(&r, "t").spec.description.as_deref(), Some("edited"));
    assert_eq!(*cache.puts.lock(), ["triggers/t.yaml"]);

    // A stale entry whose hash does not match is ignored even when time and size match.
    {
        let mut entries = cache.entries.lock();
        let t = entries.get_mut("triggers/t.yaml").unwrap();
        t.hash = "0".repeat(32);
        t.parsed["description"] = json!("stale");
    }
    let r = ConfigManager::open(&root, Some(cache.clone())).unwrap().load();
    assert_eq!(trigger(&r, "t").spec.description.as_deref(), Some("edited"));

    // Deleting a file drops its cache row; an unchanged file set does not call retain again.
    let before = cache.retains.lock().len();
    mgr2.load();
    assert_eq!(cache.retains.lock().len(), before);
    fs::remove_file(root.join("rules/r.yaml")).unwrap();
    mgr2.load();
    assert_eq!(cache.retains.lock().last().unwrap(), &["firewhen.yaml", "triggers/t.yaml"]);
    assert!(cache.get("rules/r.yaml").is_none());
}

#[test]
fn broken_edit_keeps_last_good_version() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/t.yaml", "every: 1m\n");
    put(&root, "rules/r.yaml", "on: t\ndo: [{exec: [echo, one]}]\n");
    let r1 = mgr.load();
    let good_t = trigger(&r1, "t").clone();
    let good_r = rule(&r1, "r").clone();

    put(&root, "triggers/t.yaml", "every: 0\n");
    put(&root, "rules/r.yaml", "on: t\ndo: [{exec: [echo, two]}\n");
    put(&root, "rules/new.yaml", "on: t\n");
    let r2 = mgr.load();
    assert!(Arc::ptr_eq(trigger(&r2, "t"), &good_t), "last good trigger stays in effect");
    assert!(Arc::ptr_eq(rule(&r2, "r"), &good_r), "last good rule stays in effect");
    assert!(
        r2.rules.iter().all(|r| r.name != "new"),
        "a broken file without a valid version does not run"
    );
    assert_eq!(r2.errors, 3);
    let ti = info(&r2, Kind::Trigger, "t");
    assert!(!ti.valid);
    assert_eq!(ti.running_hash.as_deref(), Some(good_t.hash.as_str()));
    assert_ne!(ti.hash, ti.running_hash);
    assert_eq!(ti.error.as_deref(), Some("triggers/t.yaml: every: must be greater than 0"));
    let ri = info(&r2, Kind::Rule, "r");
    assert!(ri.error.as_deref().unwrap().starts_with("rules/r.yaml: "), "{:?}", ri.error);
    assert!(ri.error.as_deref().unwrap().contains("line "), "{:?}", ri.error);
    assert!(ri.enabled, "enabled comes from the running version when the file does not parse");
    let ni = info(&r2, Kind::Rule, "new");
    assert_eq!(
        (ni.valid, ni.running_hash.as_ref(), ni.enabled),
        (false, None, false),
        "nothing runs"
    );
    assert!(ni.error.as_deref().unwrap().contains("missing field `do`"), "{:?}", ni.error);

    // Fixing the file replaces the running version.
    put(&root, "triggers/t.yaml", "every: 5m\n");
    let r3 = mgr.load();
    let t3 = trigger(&r3, "t");
    assert!(matches!(t3.wake, Wake::Every(d) if d == Duration::from_secs(300)));
    let ti = info(&r3, Kind::Trigger, "t");
    assert!(ti.valid && ti.error.is_none() && ti.hash == ti.running_hash);
    assert_eq!(mgr.objects(), r3.objects);
}

#[test]
fn unchanged_objects_keep_their_arc() {
    let (_d, mgr) = setup();
    put(mgr.root(), "triggers/t.yaml", "every: 1m\n");
    put(mgr.root(), "rules/r.yaml", "on: t\ndo: [{exec: [echo]}]\n");
    let a = mgr.load();
    let b = mgr.load();
    assert!(Arc::ptr_eq(trigger(&a, "t"), trigger(&b, "t")));
    assert!(Arc::ptr_eq(rule(&a, "r"), rule(&b, "r")));
}

#[test]
fn inline_templates_render() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/t.yaml", "every: 1m\n");
    put(
        &root,
        "rules/r.yaml",
        "on: t\n\
         do:\n  \
           - exec: [cat]\n    stdin: {template: greet.md}\n  \
           - exec: [cat]\n    stdin: {template: short}\n  \
           - exec: [cat]\n    stdin: {template: greet.md}\n\
         templates:\n  \
           greet.md: |\n    hello {{ event.value }}\n    bye\n  \
           short: '{{ event.value }}!'\n",
    );
    let r = mgr.load();
    assert_eq!(r.errors, 0, "{:?}", r.objects);
    let ctx = json!({"event": {"value": "x"}});
    let rule = rule(&r, "r");
    assert_eq!(exec_stdin(rule, 0).render(&ctx).unwrap(), "hello x\nbye\n");
    assert_eq!(exec_stdin(rule, 1).render(&ctx).unwrap(), "x!");
    assert_eq!(exec_stdin(rule, 2).render(&ctx).unwrap(), "hello x\nbye\n");
}

#[test]
fn inline_template_mistakes() {
    let (_d, mgr) = setup();
    put(mgr.root(), "triggers/t.yaml", "every: 1m\n");
    mgr.load();
    let step = |tpl: &str| format!("on: t\ndo: [{{exec: [cat], stdin: {{template: {tpl}}}}}]\n");
    let cases = [
        (
            step("nope.md") + "templates: {other.md: hi}\n",
            "step 1: exec: stdin.template: no template `nope.md` in this rule's templates",
        ),
        (
            step("prompts/x.md") + "templates: {x.md: hi}\n",
            "no template `prompts/x.md` in this rule's templates",
        ),
        (step("''"), "step 1: exec: stdin.template: needs a template name"),
        (step("x.md") + "templates: {x.md: '{{ ( }}'}\n", "templates.x.md: cannot compile"),
        (
            step("x.md") + "templates: {x.md: hi, 'bad name': hi}\n",
            "templates: invalid name `bad name` (letters, digits, _ . -; at most 64)",
        ),
        (step("x.md") + "templates: {x.md: [1, 2]}\n", "expected string scalar at line 3"),
    ];
    for (yaml, want) in &cases {
        let e = errors(&mgr, Kind::Rule, yaml);
        assert!(e.contains(want), "{yaml:?}: expected {want:?} in:\n{e}");
    }
    // A broken template is reported once, not again at each step that uses it.
    let e = errors(&mgr, Kind::Rule, &(step("x.md") + "templates: {x.md: '{{ ( }}'}\n"));
    assert_eq!(e.lines().count(), 1, "{e}");
    let e = errors(&mgr, Kind::Trigger, "probe: {exec: [cat], stdin: {template: x.md}}\n");
    assert!(e.contains("`x.md`: only rules have templates; give stdin as text"), "{e}");
    let w = mgr
        .validate(Kind::Rule, &(step("used.md") + "templates: {used.md: a, spare.md: b}\n"))
        .unwrap();
    assert_eq!(w, ["templates.spare.md: not used by any step"]);
}

#[test]
fn settings_tz_change_recompiles_triggers_without_their_own_tz() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "firewhen.yaml", "tz: Europe/London\n");
    put(&root, "triggers/local.yaml", "at: '2026-12-01 09:00'\n");
    put(&root, "triggers/own.yaml", "at: '2026-12-01 09:00'\ntz: Asia/Tokyo\n");
    let r1 = mgr.load();
    assert!(matches!(trigger(&r1, "local").wake, Wake::At(1_796_115_600_000)));
    put(&root, "firewhen.yaml", "tz: America/New_York\n");
    let r2 = mgr.load();
    let t = trigger(&r2, "local");
    assert_eq!(t.tz, chrono_tz::America::New_York);
    assert!(matches!(t.wake, Wake::At(ms) if ms == 1_796_115_600_000 + 5 * 3_600_000));
    assert!(Arc::ptr_eq(trigger(&r2, "own"), trigger(&r1, "own")));
}

#[test]
fn invalid_names_duplicates_and_ignored_files() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/Bad Name.yaml", "every: 1m\n");
    put(&root, "triggers/ok.yaml", "every: 1m\n");
    put(&root, "triggers/ok.yml", "every: 2m\n");
    put(&root, "triggers/alt.yml", "every: 3m\n");
    put(&root, "triggers/notes.txt", "not config\n");
    put(&root, "triggers/.hidden.yaml", "every: [\n");
    put(&root, "triggers/._ok.yaml", "\0\0");
    fs::create_dir_all(root.join("triggers/dir.yaml")).unwrap();
    let r = mgr.load();
    assert_eq!(r.errors, 2, "{:?}", r.objects);
    let names: Vec<(&str, bool)> = r.objects.iter().map(|o| (o.name.as_str(), o.valid)).collect();
    assert_eq!(names, [("Bad Name", false), ("alt", true), ("ok", true), ("ok", false)]);
    assert!(r.objects[0].error.as_deref().unwrap().contains("invalid name `Bad Name`"));
    assert!(
        r.objects[3]
            .error
            .as_deref()
            .unwrap()
            .contains("triggers/ok.yml: duplicate of triggers/ok.yaml")
    );
    assert!(matches!(trigger(&r, "ok").wake, Wake::Every(d) if d == Duration::from_secs(60)));
    assert!(matches!(trigger(&r, "alt").wake, Wake::Every(d) if d == Duration::from_secs(180)));
    assert_eq!(mgr.read(Kind::Trigger, "alt").unwrap().text, "every: 3m\n");
}

#[test]
fn new_versions_are_reported_once() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/t.yaml", "every: 1m\n");
    put(&root, "rules/bad.yaml", "on: t\n");
    let r = mgr.load();
    assert_eq!(r.new_versions.len(), 1, "invalid versions are not snapshots");
    assert_eq!(r.new_versions[0].1, "every: 1m\n");
    assert_eq!(r.new_versions[0].0, fw_core::util::content_hash(b"every: 1m\n"));
    assert!(mgr.load().new_versions.is_empty());
    mgr.write(Kind::Trigger, "t", "every: 2m\n", None).unwrap();
    let r = mgr.load();
    assert_eq!(
        r.new_versions,
        [(fw_core::util::content_hash(b"every: 2m\n"), "every: 2m\n".to_string())]
    );
    put(&root, "triggers/t.yaml", "every: 1m\n");
    assert!(mgr.load().new_versions.is_empty(), "an earlier version is not new");
}

#[test]
fn write_read_delete_with_if_match() {
    let (_d, mgr) = setup();
    let text = "# keep this comment\r\nevery:   1m   # and spacing\n";
    let out = mgr.write(Kind::Trigger, "t", text, None).unwrap();
    assert!(out.created);
    assert!(out.warnings.is_empty());
    let hash = out.info.hash.clone().unwrap();
    assert_eq!(out.info.running_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(
        fs::read_to_string(mgr.root().join("triggers/t.yaml")).unwrap(),
        text,
        "text is preserved exactly"
    );

    let f = mgr.read(Kind::Trigger, "t").unwrap();
    assert_eq!(f.text, text);
    assert_eq!(f.info.hash.as_deref(), Some(hash.as_str()));
    assert!(f.info.valid);

    // Wrong If-Match: conflict with the current hash; nothing changes.
    let err = mgr.write(Kind::Trigger, "t", "every: 2m\n", Some("\"nope\"")).unwrap_err();
    assert_eq!(err, ControlError::Conflict { current_hash: Some(hash.clone()) });
    assert_eq!(mgr.read(Kind::Trigger, "t").unwrap().text, text);
    // If-Match on a missing file: conflict without a hash.
    let err = mgr.write(Kind::Trigger, "u", "every: 2m\n", Some(&hash)).unwrap_err();
    assert_eq!(err, ControlError::Conflict { current_hash: None });
    assert!(!mgr.root().join("triggers/u.yaml").exists());
    // Matching If-Match (quoted, as in the HTTP header) replaces the file.
    let out = mgr.write(Kind::Trigger, "t", "every: 2m\n", Some(&format!("\"{hash}\""))).unwrap();
    assert!(!out.created);
    let new_hash = out.info.hash.unwrap();
    assert_ne!(new_hash, hash);
    let r = mgr.load();
    assert!(matches!(trigger(&r, "t").wake, Wake::Every(d) if d == Duration::from_secs(120)));

    // Rule warnings come back from write.
    let out = mgr.write(Kind::Rule, "r", "on: [t, ghost]\ndo: [{exec: [echo]}]\n", None).unwrap();
    assert_eq!(out.warnings, ["on: unknown trigger `ghost`"]);

    // Delete honours If-Match too.
    assert_eq!(
        mgr.delete(Kind::Trigger, "t", Some(&hash)).unwrap_err(),
        ControlError::Conflict { current_hash: Some(new_hash.clone()) }
    );
    mgr.delete(Kind::Trigger, "t", Some(&new_hash)).unwrap();
    assert!(matches!(mgr.read(Kind::Trigger, "t"), Err(ControlError::NotFound(_))));
    assert!(matches!(mgr.delete(Kind::Trigger, "t", None), Err(ControlError::NotFound(_))));
    assert!(mgr.objects().iter().all(|o| o.name != "t"));
    let r = mgr.load();
    assert!(r.triggers.is_empty(), "a deleted object stops");

    // Names are checked.
    assert!(matches!(
        mgr.write(Kind::Trigger, "Bad", "every: 1m\n", None),
        Err(ControlError::BadRequest(_))
    ));
    assert!(matches!(mgr.read(Kind::Rule, "../x"), Err(ControlError::NotFound(_))));
}

#[test]
fn write_updates_an_existing_yml_file() {
    let (_d, mgr) = setup();
    put(mgr.root(), "rules/r.yml", "on: t\ndo: [{exec: [echo]}]\n");
    mgr.load();
    mgr.write(Kind::Rule, "r", "on: t\ndo: [{exec: [echo, 2]}]\n", None).unwrap();
    assert!(!mgr.root().join("rules/r.yaml").exists());
    assert_eq!(
        fs::read_to_string(mgr.root().join("rules/r.yml")).unwrap(),
        "on: t\ndo: [{exec: [echo, 2]}]\n"
    );
}

#[test]
fn read_reports_on_disk_changes_before_reload() {
    let (_d, mgr) = setup();
    put(mgr.root(), "triggers/t.yaml", "every: 1m\n");
    mgr.load();
    put(mgr.root(), "triggers/t.yaml", "every: 0\n");
    let f = mgr.read(Kind::Trigger, "t").unwrap();
    assert!(!f.info.valid);
    assert_eq!(f.info.error.as_deref(), Some("triggers/t.yaml: every: must be greater than 0"));
    assert_ne!(f.info.hash, f.info.running_hash);
    assert!(f.info.running_hash.is_some());
}

#[test]
fn invalid_writes_change_nothing_and_leave_no_temp_files() {
    let (_d, mgr) = setup();
    mgr.write(Kind::Trigger, "t", "every: 1m\n", None).unwrap();
    let err = mgr.write(Kind::Trigger, "t", "every: 0\n", None).unwrap_err();
    assert_eq!(err, ControlError::Invalid(vec!["every: must be greater than 0".into()]));
    let err = mgr.write(Kind::Rule, "r", "on: t\ndo: [\n", None).unwrap_err();
    assert!(matches!(err, ControlError::Invalid(_)));
    for i in 0..20 {
        mgr.write(Kind::Trigger, "t", &format!("every: {}m\n", i + 1), None).unwrap();
    }
    for (sub, want) in [("triggers", vec!["t.yaml"]), ("rules", vec![])] {
        let names: Vec<String> = fs::read_dir(mgr.root().join(sub))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, want, "{sub}");
    }
}

#[test]
fn open_creates_the_layout() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ConfigManager::open(&dir.path().join("a/b/config"), None).unwrap();
    for sub in ["triggers", "rules", "bin"] {
        assert!(mgr.root().join(sub).is_dir(), "{sub}");
    }
    assert_eq!(mgr.bin_dir(), mgr.root().join("bin"));
    let r = mgr.load();
    assert_eq!((r.errors, r.triggers.len(), r.rules.len(), r.objects.len()), (0, 0, 0, 0));
}

async fn expect_change(rx: &mut tokio::sync::mpsc::Receiver<()>, what: &str) {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no change reported: {what}"))
        .expect("watcher stopped");
}

/// Drain anything reported so far (e.g. events from creating the layout).
async fn settle(rx: &mut tokio::sync::mpsc::Receiver<()>) {
    while tokio::time::timeout(Duration::from_millis(700), rx.recv()).await.is_ok() {}
}

async fn watcher_reports_changes(mode: FileWatchMode) {
    let (_d, mgr) = setup();
    let mut rx = mgr.watch(mode, Duration::from_millis(100)).unwrap();
    settle(&mut rx).await;
    put(mgr.root(), "triggers/t.yaml", "every: 1m\n");
    expect_change(&mut rx, "new trigger").await;
    settle(&mut rx).await;
    put(mgr.root(), "firewhen.yaml", "tz: UTC\n");
    expect_change(&mut rx, "settings file").await;
    settle(&mut rx).await;
    mgr.write(Kind::Rule, "r", "on: t\ndo: [{exec: [echo]}]\n", None).unwrap();
    expect_change(&mut rx, "write through the manager").await;
}

#[tokio::test]
async fn native_watcher_reports_changes() {
    watcher_reports_changes(FileWatchMode::Native).await;
}

#[tokio::test]
async fn poll_watcher_reports_changes() {
    watcher_reports_changes(FileWatchMode::Poll).await;
}

/// Wait until the watcher has reported everything that happened before now, such as `setup()`
/// creating the layout. FSEvents can deliver those late on a busy machine (it numbers events
/// after the watch took its starting point), later than `settle` waits. A change written now
/// in each watched folder is reported after every earlier one there, so once each is, nothing
/// older is on its way.
async fn catch_up(root: &Path, rx: &mut tokio::sync::mpsc::Receiver<()>) {
    for (rel, text) in [
        ("firewhen.yaml", "tz: UTC\n"),
        ("triggers/barrier.yaml", "every: 1m\n"),
        ("rules/barrier.yaml", "on: barrier\ndo: [{exec: [echo]}]\n"),
    ] {
        put(root, rel, text);
        expect_change(rx, rel).await;
        settle(rx).await;
    }
}

/// No reload within `window`.
async fn expect_quiet(rx: &mut tokio::sync::mpsc::Receiver<()>, window: Duration, what: &str) {
    assert!(tokio::time::timeout(window, rx.recv()).await.is_err(), "reloaded for {what}");
}

// Exec steps run in the config folder and `bin/` holds scripts (with venvs and the like):
// writes there must not reload. Only `firewhen.yaml` and the object files count.
async fn watcher_reloads_only_for_what_load_reads(mode: FileWatchMode) {
    let (_d, mgr) = setup();
    let root = mgr.root();
    let mut rx = mgr.watch(mode, Duration::from_millis(50)).unwrap();
    catch_up(root, &mut rx).await;
    put(root, "bin/tool.sh", "#!/bin/sh\n");
    put(root, "bin/venv/lib/site.py", "x = 1\n");
    put(root, "out.txt", "written by a rule");
    put(root, "triggers/notes.txt", "not an object");
    put(root, "rules/.r.yaml.swp", "an editor's swap file");
    put(root, "triggers/nested/t.yaml", "every: 1m\n");
    expect_quiet(&mut rx, Duration::from_millis(800), "files load() does not read").await;

    // A folder of objects removed and created again is watched again. While it is missing,
    // nothing reloads (a burst that never goes quiet reloads every 2 s).
    fs::remove_dir_all(root.join("triggers")).unwrap();
    expect_change(&mut rx, "triggers/ removed").await;
    settle(&mut rx).await;
    expect_quiet(&mut rx, Duration::from_millis(2500), "a missing triggers/").await;
    fs::create_dir(root.join("triggers")).unwrap();
    expect_change(&mut rx, "triggers/ back").await;
    settle(&mut rx).await;
    put(root, "triggers/t.yaml", "every: 1m\n");
    expect_change(&mut rx, "a trigger in the new triggers/").await;
    settle(&mut rx).await;
    put(root, "triggers/notes.txt", "still not an object");
    expect_quiet(&mut rx, Duration::from_millis(500), "a non-object in the new triggers/").await;
}

#[tokio::test]
async fn native_watcher_reloads_only_for_what_load_reads() {
    watcher_reloads_only_for_what_load_reads(FileWatchMode::Native).await;
}

#[tokio::test]
async fn poll_watcher_reloads_only_for_what_load_reads() {
    watcher_reloads_only_for_what_load_reads(FileWatchMode::Poll).await;
}

// The config folder moved away and back, or replaced by a copy, is watched again, with both
// folders of objects. While it is missing, nothing reloads.
async fn watcher_follows_the_config_folder(mode: FileWatchMode) {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    let away = root.with_file_name("config.away");
    let mut rx = mgr.watch(mode, Duration::from_millis(50)).unwrap();
    settle(&mut rx).await;

    fs::rename(&root, &away).unwrap();
    expect_change(&mut rx, "the config folder moved away").await;
    settle(&mut rx).await;
    expect_quiet(&mut rx, Duration::from_millis(2500), "a missing config folder").await;
    fs::rename(&away, &root).unwrap();
    expect_change(&mut rx, "the config folder back").await;
    settle(&mut rx).await;
    put(&root, "firewhen.yaml", "tz: UTC\n");
    expect_change(&mut rx, "settings in the folder that came back").await;
    settle(&mut rx).await;
    put(&root, "rules/r.yaml", "on: t\ndo: [{exec: [echo]}]\n");
    expect_change(&mut rx, "a rule in the folder that came back").await;
    settle(&mut rx).await;

    // A copy put in its place: new folders throughout.
    let copy = root.with_file_name("config.new");
    for sub in ["triggers", "rules"] {
        fs::create_dir_all(copy.join(sub)).unwrap();
    }
    fs::remove_dir_all(&root).unwrap();
    fs::rename(&copy, &root).unwrap();
    expect_change(&mut rx, "the config folder replaced").await;
    settle(&mut rx).await;
    put(&root, "triggers/t.yaml", "every: 1m\n");
    expect_change(&mut rx, "a trigger in the copy").await;
}

#[tokio::test]
async fn native_watcher_follows_the_config_folder() {
    watcher_follows_the_config_folder(FileWatchMode::Native).await;
}

#[tokio::test]
async fn poll_watcher_follows_the_config_folder() {
    watcher_follows_the_config_folder(FileWatchMode::Poll).await;
}

#[tokio::test]
async fn watcher_ignores_own_temp_files_and_coalesces_bursts() {
    let (_d, mgr) = setup();
    let mut rx = mgr.watch(FileWatchMode::Poll, Duration::from_millis(50)).unwrap();
    settle(&mut rx).await;
    put(mgr.root(), "triggers/.t.yaml.fw-tmp-1-0", "every: 1m\n");
    assert!(
        tokio::time::timeout(Duration::from_millis(800), rx.recv()).await.is_err(),
        "a temp file alone is not a change"
    );
    for i in 0..10 {
        put(mgr.root(), &format!("triggers/t{i}.yaml"), "every: 1m\n");
    }
    expect_change(&mut rx, "burst").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(800), rx.recv()).await.is_err(),
        "one burst is one message"
    );
}

#[test]
fn watch_needs_a_runtime() {
    let (_d, mgr) = setup();
    assert!(mgr.watch(FileWatchMode::Poll, Duration::from_secs(1)).is_err());
}

/// Prints load times for 200 triggers + 200 rules: cold (parse + compile), warm (nothing
/// changed: read + hash only) and with a cache hit (compile only).
#[test]
fn load_timing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let cache = Arc::new(FakeCache::default());
    let mgr = ConfigManager::open(&root, Some(cache.clone())).unwrap();
    for i in 0..200 {
        put(
            &root,
            &format!("triggers/t{i}.yaml"),
            "every: 1m\nif: state.x.value == 1\nprobe: {http: {url: 'https://example.com/{{ wake.at }}'}}\n",
        );
        put(
            &root,
            &format!("rules/r{i}.yaml"),
            &format!(
                "on: t{i}\nif: event.value > 3\ndo:\n  - exec: [echo, '{{{{ event.id }}}}']\n  - parallel:\n    - http: {{url: 'https://x/', json: {{a: '{{{{ steps[\"1\"].out }}}}'}}}}\n    - exec: [true]\n      if: steps['1'].ok\n"
            ),
        );
    }
    let t = std::time::Instant::now();
    let r = mgr.load();
    let cold = t.elapsed();
    assert_eq!(
        (r.errors, r.triggers.len(), r.rules.len()),
        (0, 200, 200),
        "{:?}",
        r.objects.iter().find(|o| !o.valid)
    );
    let t = std::time::Instant::now();
    mgr.load();
    let warm = t.elapsed();
    let t = std::time::Instant::now();
    let r = ConfigManager::open(&root, Some(cache)).unwrap().load();
    let cached = t.elapsed();
    assert_eq!(r.errors, 0);
    println!(
        "load 400 objects: cold {cold:?}, unchanged reload {warm:?}, start-up with cache {cached:?}"
    );
}

#[test]
fn set_enabled_edits_only_the_enabled_line() {
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "triggers/tick.yaml", "# keep me\nevery: 1m   # cadence\n");
    put(
        &root,
        "rules/r.yaml",
        "description: x\nenabled: true # note\non: tick\ndo:\n  - exec: [true]\n",
    );
    put(&root, "rules/flow.yaml", "{on: tick, do: [{exec: [true]}]}\n");
    mgr.load();

    let out = mgr.set_enabled(Kind::Trigger, "tick", false).unwrap();
    assert!(!out.info.enabled);
    let text = fs::read_to_string(root.join("triggers/tick.yaml")).unwrap();
    assert_eq!(text, "# keep me\nenabled: false\nevery: 1m   # cadence\n");
    assert!(!trigger(&mgr.load(), "tick").enabled);

    mgr.set_enabled(Kind::Rule, "r", false).unwrap();
    let text = fs::read_to_string(root.join("rules/r.yaml")).unwrap();
    assert_eq!(text, "description: x\nenabled: false # note\non: tick\ndo:\n  - exec: [true]\n");
    mgr.set_enabled(Kind::Rule, "r", true).unwrap();
    assert!(
        fs::read_to_string(root.join("rules/r.yaml")).unwrap().contains("enabled: true # note")
    );

    // Already in that state: nothing is written.
    let before = fs::metadata(root.join("rules/r.yaml")).unwrap().modified().unwrap();
    assert!(mgr.set_enabled(Kind::Rule, "r", true).unwrap().info.enabled);
    assert_eq!(fs::metadata(root.join("rules/r.yaml")).unwrap().modified().unwrap(), before);

    // A flow-style file can't take the line: refused, file unchanged.
    match mgr.set_enabled(Kind::Rule, "flow", false) {
        Err(ControlError::Invalid(e)) => assert!(e[0].contains("edit the file by hand"), "{e:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        fs::read_to_string(root.join("rules/flow.yaml")).unwrap(),
        "{on: tick, do: [{exec: [true]}]}\n"
    );
    assert!(matches!(mgr.set_enabled(Kind::Rule, "nope", false), Err(ControlError::NotFound(_))));
}

#[test]
fn set_settings_writes_keys_and_keeps_comments() {
    use fw_core::control::SettingsPatch;
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    let path = root.join(fw_config::SETTINGS_FILE);

    // No file yet: created with just the key.
    mgr.set_settings(&SettingsPatch { paused: Some(true), ..Default::default() }).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "paused: true\n");
    assert_eq!(mgr.load().settings.paused, Some(true));

    fs::write(&path, "# settings\nhistory_max_bytes: 5GB   # cap\ntz: UTC\n").unwrap();
    mgr.load();
    let patch = SettingsPatch {
        history_max_bytes: Some(json!("10GB")),
        paused: Some(false),
        web: Some(false),
        failures: None,
    };
    mgr.set_settings(&patch).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "# settings\nweb: false\npaused: false\nhistory_max_bytes: 10GB   # cap\ntz: UTC\n"
    );
    let s = mgr.load().settings;
    assert_eq!((s.history_max_bytes.map(|b| b.0), s.paused), (Some(10 << 30), Some(false)));
    assert_eq!(s.web, Some(false));

    mgr.set_settings(&SettingsPatch {
        history_max_bytes: Some(json!(2_097_152)),
        ..Default::default()
    })
    .unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("history_max_bytes: 2097152   # cap"));

    // Invalid values are refused and nothing is written.
    let before = fs::read_to_string(&path).unwrap();
    for bad in [json!("1KB"), json!("lots"), json!(-5), json!(true)] {
        let r = mgr.set_settings(&SettingsPatch {
            history_max_bytes: Some(bad.clone()),
            ..Default::default()
        });
        assert!(matches!(r, Err(ControlError::Invalid(_))), "{bad}: {r:?}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn emit_steps_and_rule_time_zones() {
    use fw_core::action::{EmitSpec, ResolvedAction};
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    put(&root, "firewhen.yaml", "tz: Asia/Tokyo\n");
    put(&root, "triggers/next.yaml", "description: event-only\n");
    put(
        &root,
        "rules/chain.yaml",
        "on: next\ndo:\n  - emit: next\n  - id: with-data\n    emit: next\n    data: {n: \"{{ event.data.n }}\", day: \"{{ date(now, tz) }}\", fixed: [1, two]}\n",
    );
    let r = mgr.load();
    assert_eq!(r.errors, 0, "{:?}", r.objects);
    let ru = rule(&r, "chain");
    assert_eq!(ru.tz, chrono_tz::Asia::Tokyo);
    let ctx = json!({"event": {"data": {"n": 3}}, "now": 1_790_000_000, "tz": "Asia/Tokyo"});
    let actions: Vec<ResolvedAction> = ru
        .steps
        .iter()
        .map(|s| match &s.kind {
            StepKind::Action(a @ CompiledAction::Emit { .. }) => a.render(&ctx).unwrap(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        actions,
        [
            ResolvedAction::Emit(EmitSpec { trigger: "next".into(), data: json!({}), depth: 0 }),
            ResolvedAction::Emit(EmitSpec {
                trigger: "next".into(),
                data: json!({"n": 3, "day": "2026-09-21", "fixed": [1, "two"]}),
                depth: 0
            }),
        ]
    );

    // A changed default time zone recompiles rules too.
    put(&root, "firewhen.yaml", "tz: Europe/London\n");
    assert_eq!(rule(&mgr.load(), "chain").tz, chrono_tz::Europe::London);

    let w = mgr.validate(Kind::Rule, "on: next\ndo: [{emit: nope}]\n").unwrap();
    assert_eq!(w, ["step 1: emit: unknown trigger `nope`"]);
    let cases = [
        ("do: [{emit: next, exec: [x]}]", "step 1: emit is a step of its own"),
        (
            "do: [{emit: next, enable: [a]}]",
            "step 1: enable is a step of its own, not combined with exec, script, http, mcp or emit",
        ),
        ("do: [{emit: next, stdin: x}]", "step 1: stdin, env, cwd and timeout don't apply to emit"),
        ("do: [{emit: '{{ event.data.t }}'}]", "invalid trigger name `{{ event.data.t }}`"),
        ("do: [{exec: [x], data: {a: 1}}]", "step 1: data belongs to an emit step"),
        ("do: [{emit: next, data: '{{ nope( }}'}]", "step 1: emit: data: cannot compile"),
        ("do: [{}]", "step 1: needs one of exec, script, http, mcp, enable, disable or emit"),
    ];
    for (body, want) in cases {
        let yaml = format!("on: next\n{body}\n");
        let e = errors(&mgr, Kind::Rule, &yaml);
        assert!(e.contains(want), "{yaml:?}: expected {want:?} in:\n{e}");
    }
    let e = errors(&mgr, Kind::Trigger, "every: 1m\nprobe: {emit: next}\n");
    assert!(e.contains("unknown field `emit`"), "{e}");
}

#[test]
fn the_failures_setting() {
    use fw_core::control::SettingsPatch;
    let (_d, mgr) = setup();
    let root = mgr.root().to_path_buf();
    let path = root.join(fw_config::SETTINGS_FILE);
    put(&root, "firewhen.yaml", "# settings\nweb: true\n");
    put(&root, "triggers/run_failed.yaml", "description: failed runs\n");
    mgr.load();
    let set = |f: Option<&str>| {
        mgr.set_settings(&SettingsPatch {
            failures: Some(f.map(str::to_string)),
            ..Default::default()
        })
    };
    set(Some("run_failed")).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "# settings\nfailures: run_failed\nweb: true\n");
    let r = mgr.load();
    assert_eq!(r.settings.failures.as_deref(), Some("run_failed"));
    assert_eq!(
        fw_config::EffectiveSettings::resolve(&r.settings).failures.as_deref(),
        Some("run_failed")
    );

    for (bad, want) in
        [(Some("nope"), "no trigger named `nope`"), (Some("Bad Name"), "not a trigger name")]
    {
        let e = format!("{:?}", set(bad).unwrap_err());
        assert!(e.contains(want), "{e}");
    }
    set(None).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "# settings\nweb: true\n");
    assert_eq!(mgr.load().settings.failures, None);

    // null in JSON clears it; an absent key leaves it alone.
    let p: SettingsPatch = serde_json::from_str(r#"{"failures": null}"#).unwrap();
    assert_eq!(p.failures, Some(None));
    let p: SettingsPatch = serde_json::from_str(r#"{"web": true}"#).unwrap();
    assert_eq!(p.failures, None);

    put(&root, "firewhen.yaml", "failures: Not-A-Name\n");
    let r = mgr.load();
    assert!(
        r.settings_error
            .as_deref()
            .is_some_and(|e| e.contains("failures: `Not-A-Name` is not a trigger name")),
        "{:?}",
        r.settings_error
    );
}

/// A cache that, on every write, checks that the manager's state can be read meanwhile (the
/// store's cache writes wait for the history writer).
#[derive(Default)]
struct ProbingCache {
    mgr: std::sync::OnceLock<std::sync::Weak<ConfigManager>>,
    writes: Mutex<Vec<String>>,
    blocked: Mutex<Vec<String>>,
}

impl ProbingCache {
    fn check(&self, what: &str) {
        let mgr = self.mgr.get().and_then(std::sync::Weak::upgrade).expect("manager");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(mgr.objects().len());
        });
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            self.blocked.lock().push(what.to_string());
        }
        self.writes.lock().push(what.to_string());
    }
}

impl ConfigCache for ProbingCache {
    fn get(&self, _: &str) -> Option<CacheEntry> {
        None
    }
    fn put(&self, entry: CacheEntry) {
        self.check(&entry.path);
    }
    fn retain(&self, _: &[String]) {
        self.check("retain");
    }
}

#[test]
fn cache_writes_do_not_hold_the_state_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let cache = Arc::new(ProbingCache::default());
    let mgr = ConfigManager::open(&root, Some(cache.clone())).unwrap();
    cache.mgr.set(Arc::downgrade(&mgr)).unwrap();
    put(&root, "firewhen.yaml", "max_concurrent_actions: 3\n");
    put(&root, "triggers/t.yaml", "every: 1m\n");
    put(&root, "rules/r.yaml", "on: t\ndo: [{exec: [echo]}]\n");
    assert_eq!(mgr.load().errors, 0);
    let mut writes = cache.writes.lock().clone();
    writes.sort();
    assert_eq!(writes, ["firewhen.yaml", "retain", "rules/r.yaml", "triggers/t.yaml"]);
    assert!(cache.blocked.lock().is_empty(), "state locked during {:?}", cache.blocked.lock());
}
