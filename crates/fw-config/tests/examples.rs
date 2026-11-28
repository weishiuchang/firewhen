//! `examples/config` (seeded into new installs) must load without errors, and every expression
//! and template in it must evaluate against realistic contexts.

use fw_config::ConfigManager;
use fw_core::compiled::{CompiledStep, StepKind, Wake};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            fs::copy(e.path(), &target).unwrap();
        }
    }
}

fn step_result(ok: bool) -> Value {
    json!({"ok": ok, "skipped": false, "exit": 0, "status": 200, "out": "out", "err": "",
           "json": null, "error": null, "duration_ms": 12})
}

fn check_steps(steps: &[CompiledStep], ctx: &Value) {
    for s in steps {
        if let Some(g) = &s.gate {
            g.eval_bool(ctx).unwrap_or_else(|e| panic!("step {} gate: {e}", s.id));
        }
        match &s.kind {
            StepKind::Action(a) => {
                a.render(ctx).unwrap_or_else(|e| panic!("step {}: {e}", s.id));
            }
            StepKind::Parallel(children) => check_steps(children, ctx),
        }
    }
}

fn all_ids(steps: &[CompiledStep], out: &mut Vec<String>) {
    for s in steps {
        out.push(s.id.clone());
        if let StepKind::Parallel(c) = &s.kind {
            all_ids(c, out);
        }
    }
}

#[test]
fn examples_load_and_evaluate() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    copy_dir(&src, &root);
    let mgr = ConfigManager::open(&root, None).unwrap();
    let r = mgr.load();
    assert_eq!(r.errors, 0, "settings: {:?}\n{:#?}", r.settings_error, r.objects);
    assert_eq!(r.triggers.len(), 5);
    assert_eq!(r.rules.len(), 4);
    assert!(r.triggers.iter().any(|t| matches!(t.wake, Wake::Every(_))));
    assert!(r.triggers.iter().any(|t| matches!(t.wake, Wake::Cron(_)) && t.probe.is_some()));
    assert!(r.triggers.iter().any(|t| matches!(t.wake, Wake::Manual)));
    assert!(r.triggers.iter().any(|t| matches!(t.wake, Wake::File { .. }) && t.settle.is_some()));
    assert!(r.triggers.iter().any(|t| matches!(t.wake, Wake::Stream { .. }) && !t.enabled));
    assert!(
        r.rules.iter().any(|ru| ru.steps.iter().any(|s| matches!(s.kind, StepKind::Parallel(_))))
    );

    // Every rule's `on:` names an example trigger.
    for ru in &r.rules {
        for t in &ru.on {
            assert!(
                r.triggers.iter().any(|tr| &tr.name == t),
                "rule {} listens to unknown {t}",
                ru.name
            );
        }
    }

    // Triggers: gates and probes evaluate against a wake.
    for t in &r.triggers {
        let wake = json!({"kind": "stream", "at": 1, "at_ms": 1000, "data": {"line": "ERROR x", "scheduled_ms": 1000}});
        let ctx = json!({"wake": wake, "state": {}, "now": 1, "now_ms": 1000});
        if let Some(g) = &t.gate {
            g.eval_bool(&ctx).unwrap_or_else(|e| panic!("trigger {} gate: {e}", t.name));
        }
        if let Some(p) = &t.probe {
            p.render(&ctx).unwrap_or_else(|e| panic!("trigger {} probe: {e}", t.name));
        }
    }

    // Rules: gates, steps and templates evaluate against an event carrying the wake data of
    // every example source, with every step present (ok and failed).
    let event = json!({
        "id": 42, "trigger": "x", "at": 1, "at_ms": 1000, "kind": "manual",
        "value": "new page", "prev": "old page",
        "data": {"service": "api", "version": "1.2.3", "paths": ["/data/inbox/a"], "scheduled_ms": 1000},
    });
    for ok in [true, false] {
        for ru in &r.rules {
            let mut ids = Vec::new();
            all_ids(&ru.steps, &mut ids);
            let steps: serde_json::Map<String, Value> =
                ids.into_iter().map(|id| (id, step_result(ok))).collect();
            let ctx =
                json!({"event": event, "state": {}, "steps": steps, "now": 1, "now_ms": 1000});
            if let Some(g) = &ru.gate {
                assert!(g.eval_bool(&ctx).unwrap_or_else(|e| panic!("rule {} gate: {e}", ru.name)));
            }
            check_steps(&ru.steps, &ctx);
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(src.join("bin/note")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "bin/note must be executable");
    }
}
