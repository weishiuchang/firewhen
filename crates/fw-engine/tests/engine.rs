//! Engine behaviour against a fake runner and sink (SPEC.md §4.3, §5, §8).

mod common;

use common::*;
use fw_core::action::ResolvedAction;
use fw_core::compiled::{CompiledAction, CompiledRule, CompiledStep, Retry};
use fw_core::control::ControlError;
use fw_core::expr::Template;
use fw_core::history::{RunStatus, RunSummary};
use fw_core::spec::Overlap;
use fw_core::util::now_ms;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

fn by_id(runs: &[RunSummary], id: i64) -> &RunSummary {
    runs.iter().find(|r| r.id == id).expect("run present")
}

#[tokio::test]
async fn gate_decides_whether_a_run_exists() {
    let mut h = harness(vec![
        CompiledRule {
            gate: gate("event.data.n > 1 && now > 0"),
            ..rule("r", &["t"], vec![exec("1", &["ok"])])
        },
        CompiledRule {
            gate: gate("event.data.nope == 1"),
            ..rule("broken", &["t2"], vec![exec("1", &["ok"])])
        },
        rule("other", &["elsewhere"], vec![exec("1", &["ok"])]),
    ]);
    h.fire("t", json!({"n": 1})).await;
    assert!(h.sink.records.lock().is_empty(), "a false gate creates no run");

    let e = h.fire("t", json!({"n": 2})).await;
    let runs = h.finished(1).await;
    assert_eq!(
        (runs[0].rule.as_str(), runs[0].status, runs[0].event_id),
        ("r", RunStatus::Ok, e.id)
    );
    assert_eq!(runs[0].trigger, "t");
    assert_eq!(runs[0].rule_hash, "hash-r");

    h.fire("t2", json!({})).await;
    let runs = h.finished(1).await;
    assert_eq!((runs[0].rule.as_str(), runs[0].status), ("broken", RunStatus::Failed));
    assert!(runs[0].reason.as_deref().unwrap().starts_with("if: "), "{:?}", runs[0].reason);
    assert_eq!(h.runner.calls.lock().len(), 1, "only the passing gate ran an action");
}

#[tokio::test]
async fn gate_reads_trigger_state() {
    let mut h = harness(vec![CompiledRule {
        gate: gate("state.net.value == true && now - state.net.at < dur('10m')"),
        ..rule("r", &["t"], vec![exec("1", &["ok"])])
    }]);
    h.state.update("net", |s| {
        s.value = Some(json!(false));
        s.at_ms = now_ms();
    });
    h.fire("t", json!({})).await;
    assert!(h.sink.records.lock().is_empty());
    h.state.update("net", |s| s.value = Some(json!(true)));
    h.fire("t", json!({})).await;
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);
}

#[tokio::test]
async fn data_used_merges_what_enabled_rules_read_of_event_data() {
    let h = harness(vec![
        CompiledRule {
            gate: gate("has(event.data.service) && state.net.value"),
            ..rule(
                "a",
                &["deploy"],
                vec![group(
                    "1",
                    vec![
                        gated(exec("x", &["echo", "{{ event.data.version }}"]), "event.id > 0"),
                        exec("y", &["echo", "{{ event.data.meta.by }} {{ steps.x.out }}"]),
                    ],
                )],
            )
        },
        rule("b", &["deploy", "tick"], vec![exec("1", &["echo", "{{ event.data.service }}"])]),
        CompiledRule {
            enabled: false,
            ..rule("off", &["deploy"], vec![exec("1", &["echo", "{{ event.data.ignored }}"])])
        },
        rule("whole", &["inbox"], vec![exec("1", &["echo", "{{ json(event.data) }}"])]),
        rule("none", &["clock"], vec![exec("1", &["echo", "{{ event.id }}"])]),
    ]);
    assert_eq!(
        h.engine.data_used("deploy"),
        Some(json!({"meta": {"by": true}, "service": true, "version": true}))
    );
    assert_eq!(h.engine.data_used("tick"), Some(json!({"service": true})));
    assert_eq!(h.engine.data_used("inbox"), Some(json!(true)));
    assert_eq!(h.engine.data_used("clock"), None);
    assert_eq!(h.engine.data_used("unknown"), None);
}

#[tokio::test]
async fn cooldown_turns_events_into_skipped_runs() {
    let mut h = harness(vec![CompiledRule {
        cooldown: Some(Duration::from_millis(500)),
        ..rule("r", &["t"], vec![exec("1", &["ok"])])
    }]);
    h.fire("t", json!({})).await;
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);

    h.fire("t", json!({})).await;
    let skipped = h.finished(1).await.remove(0);
    assert_eq!((skipped.status, skipped.reason.as_deref()), (RunStatus::Skipped, Some("cooldown")));
    let status = h.rule_status("r");
    assert!(status.cooldown_until_ms.unwrap() > now_ms());
    assert_eq!(status.last_status, Some(RunStatus::Skipped));

    tokio::time::sleep(Duration::from_millis(550)).await;
    assert_eq!(h.rule_status("r").cooldown_until_ms, None);
    h.fire("t", json!({})).await;
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);
    assert_eq!(h.runner.calls.lock().len(), 2);
    let ends = h.sink.ends();
    assert_eq!(ends.len(), 3, "the skipped run is recorded too");
}

#[tokio::test]
async fn queue_runs_fifo_one_at_a_time() {
    let mut h = harness(vec![rule("r", &["t"], vec![exec("1", &["sleep", "50"])])]);
    let mut fired = Vec::new();
    for n in 0..3 {
        fired.push(h.fire("t", json!({"n": n})).await.id);
    }
    let status = h.rule_status("r");
    assert_eq!((status.active_runs, status.queued), (1, 2));
    let runs = h.finished(3).await;
    assert!(runs.iter().all(|r| r.status == RunStatus::Ok));
    assert_eq!(h.runner.max_active.load(SeqCst), 1);
    let order: Vec<i64> = h.sink.starts().iter().map(|s| s.event_id).collect();
    assert_eq!(order, fired, "queued runs start in arrival order");
    assert!(runs[2].queue_ms >= 80, "the third run waited for two others: {}ms", runs[2].queue_ms);
    let status = h.rule_status("r");
    assert_eq!(
        (status.active_runs, status.queued, status.last_status),
        (0, 0, Some(RunStatus::Ok))
    );
    assert!(status.last_run_ms.is_some());
}

#[tokio::test]
async fn full_queue_drops_and_shutdown_cancels_everything() {
    let h = harness(vec![rule("r", &["t"], vec![exec("1", &["hold"])])]);
    for n in 0..102 {
        h.fire("t", json!({"n": n})).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await; // the first run's action is in flight
    let status = h.rule_status("r");
    assert_eq!((status.active_runs, status.queued), (1, 100));
    let ends = h.sink.ends();
    assert_eq!(ends.len(), 1);
    assert_eq!(
        (ends[0].status, ends[0].reason.as_deref()),
        (RunStatus::Dropped, Some("queue full"))
    );

    h.engine.shutdown().await;
    let ends = h.sink.ends();
    assert_eq!(ends.len(), 102, "every accepted run ends");
    let cancelled = ends.iter().filter(|e| e.status == RunStatus::Cancelled).count();
    assert_eq!(cancelled, 101);
    assert!(
        ends.iter()
            .filter(|e| e.status == RunStatus::Cancelled)
            .all(|e| e.reason.as_deref() == Some("shutdown"))
    );
    assert_eq!(h.runner.cancelled.load(SeqCst), 1, "the running action was cancelled");
    let status = h.rule_status("r");
    assert_eq!((status.active_runs, status.queued), (0, 0));

    // After shutdown: no new runs, no real test runs.
    h.fire("t", json!({})).await;
    assert_eq!(h.sink.ends().len(), 102);
    let err = h.engine.test("r", event("t", json!({})), true).await.unwrap_err();
    assert!(matches!(err, ControlError::Internal(_)));
}

#[tokio::test]
async fn pause_stops_running_and_queued_runs_and_drops_events() {
    let mut h = harness(vec![rule("r", &["t"], vec![exec("1", &["hold"]), exec("2", &["ok"])])]);
    for n in 0..3 {
        h.fire("t", json!({"n": n})).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await; // the first run's action is in flight
    assert_eq!(h.engine.fired(), 3);
    assert_eq!((h.rule_status("r").active_runs, h.rule_status("r").queued), (1, 2));

    h.engine.set_paused(true);
    assert!(h.engine.paused());
    let runs = h.finished(3).await;
    assert!(
        runs.iter()
            .all(|r| r.status == RunStatus::Cancelled && r.reason.as_deref() == Some("paused")),
        "{runs:?}"
    );
    assert_eq!(h.sink.ends().len(), 3);
    assert_eq!(h.runner.cancelled.load(SeqCst), 1, "the running action was stopped");
    assert_eq!(h.runner.exec_calls().len(), 1, "no further step started");

    // While paused: events are dropped (and not counted), real test runs refused, dry runs work.
    h.fire("t", json!({})).await;
    assert_eq!((h.sink.ends().len(), h.engine.fired()), (3, 3));
    let err = h.engine.test("r", event("t", json!({})), true).await.unwrap_err();
    assert!(matches!(err, ControlError::BadRequest(m) if m.contains("paused")));
    assert!(h.engine.test("r", event("t", json!({})), false).await.is_ok());

    h.engine.set_paused(false);
    h.runner.release(1);
    h.fire("t", json!({})).await;
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);
    assert_eq!(h.engine.fired(), 4);
}

#[tokio::test]
async fn overlap_drop_drops_events_at_the_limit() {
    let mut h = harness(vec![CompiledRule {
        overlap: Overlap::Drop,
        ..rule("r", &["t"], vec![exec("1", &["hold"])])
    }]);
    let first = h.fire("t", json!({})).await;
    h.fire("t", json!({})).await;
    let dropped = h.finished(1).await.remove(0);
    assert_eq!(
        (dropped.status, dropped.reason.as_deref()),
        (RunStatus::Dropped, Some("concurrency limit"))
    );
    h.runner.release(1);
    let done = h.finished(1).await.remove(0);
    assert_eq!((done.status, done.event_id), (RunStatus::Ok, first.id));
}

#[tokio::test]
async fn overlap_replace_cancels_the_oldest_run() {
    let mut h = harness(vec![CompiledRule {
        overlap: Overlap::Replace,
        ..rule("r", &["t"], vec![exec("1", &["{{ event.data.cmd }}"])])
    }]);
    h.fire("t", json!({"cmd": "hang"})).await;
    tokio::time::sleep(Duration::from_millis(30)).await; // the first run's action is in flight
    h.fire("t", json!({"cmd": "ok"})).await;
    let runs = h.finished(2).await;
    let starts = h.sink.starts();
    let (old, new) = (by_id(&runs, starts[0].id), by_id(&runs, starts[1].id));
    assert_eq!(old.status, RunStatus::Cancelled);
    assert_eq!(old.reason.clone().unwrap(), format!("replaced by run {}", new.id));
    assert_eq!(new.status, RunStatus::Ok);
    assert_eq!(h.runner.cancelled.load(SeqCst), 1, "the hanging action was dropped");
    let steps = h.sink.steps(old.id);
    assert_eq!(steps.len(), 1, "the in-flight attempt is recorded");
    assert!(!steps[0].ok);
    assert_eq!(steps[0].error.clone().unwrap(), format!("replaced by run {}", new.id));
}

#[tokio::test]
async fn a_run_replaced_before_it_began_starts_no_action() {
    let mut h = harness(vec![CompiledRule {
        overlap: Overlap::Replace,
        ..rule("r", &["t"], vec![exec("1", &["{{ event.data.cmd }}"])])
    }]);
    // Same-thread runtime: neither run task has been polled before the second event arrives.
    h.fire("t", json!({"cmd": "hang"})).await;
    h.fire("t", json!({"cmd": "ok"})).await;
    let runs = h.finished(2).await;
    assert_eq!(runs.iter().filter(|r| r.status == RunStatus::Cancelled).count(), 1);
    assert_eq!(h.runner.argv(), vec![vec!["ok"]]);
    assert_eq!(h.runner.cancelled.load(SeqCst), 0);
}

#[tokio::test]
async fn steps_run_in_sequence_and_see_earlier_results() {
    let mut h = harness(vec![rule(
        "r",
        &["t"],
        vec![
            exec("1", &["json", r#"{"n": 5}"#]),
            exec("double", &["ok", "{{ steps['1'].json.n * 2 }}"]),
            gated(http("3", "https://x/{{ steps.double.out }}"), "steps.double.out == '10'"),
        ],
    )]);
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Ok);
    assert_eq!(h.runner.argv()[1], vec!["ok", "10"]);
    let calls = h.runner.calls.lock();
    assert!(matches!(&calls[2].1, ResolvedAction::Http(s) if s.url == "https://x/10"));
    drop(calls);
    let steps = h.sink.steps(run.id);
    let ids: Vec<&str> = steps.iter().map(|s| s.step.as_str()).collect();
    assert_eq!(ids, ["1", "double", "3"]);
    assert_eq!(steps[2].kind, "http");
    assert_eq!(steps[2].status, Some(200));
}

#[tokio::test]
async fn parallel_children_run_at_once() {
    let mut h = harness(vec![rule(
        "r",
        &["t"],
        vec![
            group("g", vec![exec("a", &["sleep", "300"]), exec("b", &["sleep", "300"])]),
            gated(
                exec("after", &["ok"]),
                "steps.a.ok && steps.b.ok && steps.g.ok && !steps.g.skipped",
            ),
        ],
    )]);
    let t0 = Instant::now();
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Ok);
    assert!(t0.elapsed() < Duration::from_millis(550), "children overlapped: {:?}", t0.elapsed());
    assert_eq!(h.runner.max_active.load(SeqCst), 2);
    let steps = h.sink.steps(run.id);
    let group = steps.iter().find(|s| s.step == "g").unwrap();
    assert_eq!((group.kind.as_str(), group.ok), ("parallel", true));
    assert!(group.duration_ms >= 290);
    assert!(steps.iter().any(|s| s.step == "after" && s.ok && !s.skipped));
}

#[tokio::test]
async fn parallel_group_ok_depends_on_stop_children() {
    let mut h = harness(vec![rule(
        "r",
        &["t"],
        vec![
            group("g1", vec![continue_on_error(exec("x", &["fail"])), exec("y", &["ok", "y"])]),
            group("g2", vec![exec("z", &["fail"]), exec("w", &["sleep", "30"])]),
            exec("never", &["ok", "never"]),
        ],
    )]);
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.reason.as_deref(), Some("step `g2` failed: failed child steps: z"));
    let steps = h.sink.steps(run.id);
    let get = |id: &str| steps.iter().find(|s| s.step == id).cloned();
    assert!(
        get("g1").unwrap().ok,
        "a failing child with on_error: continue does not fail the group"
    );
    assert!(!get("g2").unwrap().ok);
    assert!(get("w").unwrap().ok, "siblings of a failed child still finish");
    assert!(get("never").is_none());
    assert!(!h.runner.argv().contains(&vec!["ok".to_string(), "never".to_string()]));
}

#[tokio::test]
async fn step_if_reads_results_and_skips() {
    let mut h = harness(vec![rule(
        "r",
        &["t"],
        vec![
            continue_on_error(exec("1", &["fail"])),
            gated(exec("2", &["ok"]), "steps['1'].ok"),
            gated(group("3", vec![exec("3.1", &["ok"])]), "event.data.go == true"),
            gated(
                exec("4", &["ok", "{{ steps['1'].exit }}"]),
                "!steps['1'].ok && steps['2'].skipped && steps['3.1'].skipped",
            ),
            gated(exec("5", &["ok"]), "steps.nope.ok"),
        ],
    )]);
    h.fire("t", json!({"go": false})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Failed, "a gate error fails its step (on_error: stop)");
    assert!(
        run.reason.as_deref().unwrap().starts_with("step `5` failed: if: "),
        "{:?}",
        run.reason
    );
    let steps = h.sink.steps(run.id);
    let get = |id: &str| steps.iter().find(|s| s.step == id).cloned().unwrap();
    assert!(get("2").skipped && !get("2").ok);
    assert!(get("3").skipped && get("3.1").skipped, "children of a skipped group are skipped");
    assert_eq!(get("3").kind, "parallel");
    assert!(get("4").ok);
    assert_eq!(h.runner.argv(), vec![vec!["fail"], vec!["ok", "1"]]);
}

#[tokio::test]
async fn retries_back_off_doubling() {
    let retry = Retry { attempts: 3, backoff: Duration::from_millis(50) };
    let mut h = harness(vec![
        rule("r", &["t"], vec![CompiledStep { retry, ..exec("1", &["flaky", "a", "2"]) }]),
        rule(
            "gives-up",
            &["t2"],
            vec![CompiledStep {
                retry: Retry { attempts: 2, ..retry },
                ..exec("1", &["flaky", "b", "5"])
            }],
        ),
    ]);
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Ok);
    let steps = h.sink.steps(run.id);
    let attempts: Vec<(u32, bool)> = steps.iter().map(|s| (s.attempt, s.ok)).collect();
    assert_eq!(attempts, [(1, false), (2, false), (3, true)]);
    let times: Vec<Instant> = h.runner.calls.lock().iter().map(|(t, _)| *t).collect();
    assert!(times[1] - times[0] >= Duration::from_millis(50));
    assert!(times[2] - times[1] >= Duration::from_millis(100), "backoff doubles");

    h.fire("t2", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.reason.as_deref(), Some("step `1` failed: exit 1"));
    assert_eq!(h.sink.steps(run.id).len(), 2);
}

#[tokio::test]
async fn on_error_stop_or_continue() {
    let mut h = harness(vec![
        rule("stops", &["t"], vec![exec("1", &["fail"]), exec("2", &["ok", "stops"])]),
        rule(
            "goes-on",
            &["t"],
            vec![continue_on_error(exec("1", &["fail"])), exec("2", &["ok", "goes-on"])],
        ),
    ]);
    h.fire("t", json!({})).await;
    let runs = h.finished(2).await;
    let get = |name: &str| runs.iter().find(|r| r.rule == name).unwrap();
    assert_eq!(get("stops").status, RunStatus::Failed);
    assert_eq!(get("stops").reason.as_deref(), Some("step `1` failed: exit 1"));
    assert_eq!(get("goes-on").status, RunStatus::Ok);
    let argv = h.runner.argv();
    assert!(argv.contains(&vec!["ok".to_string(), "goes-on".to_string()]));
    assert!(!argv.contains(&vec!["ok".to_string(), "stops".to_string()]));
}

#[tokio::test]
async fn rule_timeout_times_out_the_run() {
    let mut h = harness(vec![CompiledRule {
        timeout: Some(Duration::from_millis(100)),
        ..rule(
            "r",
            &["t"],
            vec![
                exec("1", &["ok"]),
                group("2", vec![exec("2.1", &["hang"]), exec("2.2", &["ok"])]),
            ],
        )
    }]);
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::TimedOut);
    assert_eq!(run.reason.as_deref(), Some("rule timeout 100ms exceeded"));
    assert!(run.duration_ms.unwrap() >= 100);
    assert_eq!(h.runner.cancelled.load(SeqCst), 1);
    let steps = h.sink.steps(run.id);
    let get = |id: &str| steps.iter().find(|s| s.step == id).cloned().unwrap();
    assert!(get("1").ok && get("2.2").ok);
    for id in ["2.1", "2"] {
        assert_eq!(get(id).error.as_deref(), Some("rule timeout 100ms exceeded"), "{id}");
    }
}

#[tokio::test]
async fn exec_steps_get_env_and_the_event_on_stdin() {
    let with_stdin = CompiledAction::Exec {
        argv: vec![Template::parse("ok").unwrap()],
        script: None,
        stdin: Some(Template::parse("hello {{ event.data.who }}").unwrap()),
        env: vec![("MINE".into(), Template::parse("{{ event.trigger }}").unwrap())],
        cwd: None,
        timeout: Duration::from_secs(5),
    };
    let mut h =
        harness(vec![rule("r", &["t"], vec![exec("first", &["ok"]), step("2", with_stdin)])]);
    let e = h.fire("t", json!({"who": "bob"})).await;
    let run = h.finished(1).await.remove(0);
    let calls = h.runner.exec_calls();
    let stdin: Value = serde_json::from_str(calls[0].stdin.as_deref().unwrap()).unwrap();
    assert_eq!(stdin, e.to_ctx(), "the event as JSON (the `event` variable's shape)");
    let env = |i: usize, k: &str| calls[i].env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(env(0, "FIREWHEN_RULE").as_deref(), Some("r"));
    assert_eq!(env(0, "FIREWHEN_RUN"), Some(run.id.to_string()));
    assert_eq!(env(0, "FIREWHEN_STEP").as_deref(), Some("first"));
    assert_eq!(env(0, "FIREWHEN_EVENT_ID"), Some(e.id.to_string()));
    assert_eq!(calls[1].stdin.as_deref(), Some("hello bob"));
    assert_eq!(env(1, "MINE").as_deref(), Some("t"));
    assert_eq!(env(1, "FIREWHEN_STEP").as_deref(), Some("2"));
    assert_eq!(calls[1].timeout, Some(Duration::from_secs(5)));
}

#[tokio::test]
async fn template_errors_fail_the_step() {
    let mut h =
        harness(vec![rule("r", &["t"], vec![exec("1", &["ok", "{{ event.data.missing }}"])])]);
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(run.status, RunStatus::Failed);
    let steps = h.sink.steps(run.id);
    assert!(steps[0].error.as_deref().unwrap().contains("cannot evaluate"), "{:?}", steps[0].error);
    assert!(h.runner.calls.lock().is_empty());
}

#[tokio::test]
async fn dry_run_renders_without_running() {
    let h = harness(vec![CompiledRule {
        gate: gate("event.data.n > 1"),
        cooldown: Some(Duration::from_secs(3600)),
        ..rule(
            "r",
            &["t"],
            vec![
                exec("1", &["ok", "{{ event.data.n }}"]),
                gated(exec("2", &["ok", "{{ steps['1'].exit }}"]), "steps['1'].ok"),
                gated(exec("3", &["ok"]), "event.data.n > 100"),
                group(
                    "4",
                    vec![
                        exec("4.1", &["ok", "{{ state.x.value }}"]),
                        http("4.2", "https://h/{{ event.id }}"),
                    ],
                ),
                gated(exec("5", &["ok"]), "steps['4.2'].status == 200 && steps['4'].ok"),
            ],
        )
    }]);
    h.state.update("x", |s| s.value = Some(json!("sv")));
    let e = event("t", json!({"n": 5}));
    let report = h.engine.test("r", e.clone(), false).await.unwrap();
    assert!(!report.executed && report.run_id.is_none());
    assert_eq!(report.event, e.to_ctx());
    assert_eq!(report.gate.as_ref().unwrap().result, Some(true));
    let ids: Vec<&str> = report.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["1", "2", "3", "4", "4.1", "4.2", "5"]);
    let s = |id: &str| report.steps.iter().find(|s| s.id == id).unwrap();
    let argv = |id: &str| match s(id).action.as_ref().unwrap() {
        ResolvedAction::Exec(spec) => spec.argv.clone(),
        other => panic!("not exec: {other:?}"),
    };
    assert_eq!(argv("1"), ["ok", "5"]);
    assert_eq!(argv("2"), ["ok", "0"], "earlier steps are assumed ok");
    let gate2 = s("2").gate.as_ref().unwrap();
    assert_eq!(gate2.result, Some(true));
    assert!(gate2.error.as_deref().unwrap().starts_with("best effort"));
    assert!(s("3").skipped && s("3").action.is_none());
    assert!(s("4").action.is_none() && !s("4").skipped);
    assert_eq!(argv("4.1"), ["ok", "sv"]);
    assert!(
        matches!(s("4.2").action.as_ref().unwrap(), ResolvedAction::Http(h) if h.url == format!("https://h/{}", e.id))
    );
    assert_eq!(s("5").gate.as_ref().unwrap().result, Some(true));
    match s("1").action.as_ref().unwrap() {
        ResolvedAction::Exec(spec) => {
            assert!(spec.env.contains(&("FIREWHEN_RUN".into(), "dry-run".into())));
            assert_eq!(
                serde_json::from_str::<Value>(spec.stdin.as_deref().unwrap()).unwrap(),
                e.to_ctx()
            );
        }
        _ => unreachable!(),
    }
    assert!(h.runner.calls.lock().is_empty(), "a dry run runs nothing");
    assert!(h.sink.records.lock().is_empty(), "and records nothing");

    let report = h.engine.test("r", event("t", json!({"n": 0})), false).await.unwrap();
    assert_eq!(
        report.gate.unwrap().result,
        Some(false),
        "the gate is reported, the steps still render"
    );
    assert_eq!(report.steps.len(), 7);

    let missing = h.engine.test("nope", event("t", json!({})), false).await.unwrap_err();
    assert!(matches!(missing, ControlError::NotFound(_)));
}

#[tokio::test]
async fn dry_run_reports_render_errors() {
    let h = harness(vec![rule("r", &["t"], vec![exec("1", &["ok", "{{ event.data.nope }}"])])]);
    let report = h.engine.test("r", event("t", json!({})), false).await.unwrap();
    assert!(report.steps[0].action.is_none());
    assert!(report.steps[0].error.as_deref().unwrap().contains("cannot evaluate"));
}

#[tokio::test]
async fn test_execute_runs_for_real_ignoring_gate_and_cooldown() {
    let h = harness(vec![CompiledRule {
        gate: gate("event.data.n > 100"),
        cooldown: Some(Duration::from_secs(3600)),
        ..rule(
            "r",
            &["t"],
            vec![
                group("g", vec![exec("a", &["sleep", "20"]), exec("b", &["json", "[1]"])]),
                gated(exec("c", &["fail"]), "steps.b.json[0] == 1"),
            ],
        )
    }]);
    for _ in 0..2 {
        let report = h.engine.test("r", event("t", json!({"n": 1})), true).await.unwrap();
        assert!(report.executed);
        assert_eq!(report.gate.as_ref().unwrap().result, Some(false));
        let ids: Vec<&str> = report.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["g", "a", "b", "c"], "definition order");
        let c = &report.steps[3];
        assert_eq!(c.gate.as_ref().unwrap().result, Some(true));
        assert_eq!(c.result.as_ref().unwrap().exit, Some(1));
        assert!(matches!(c.action, Some(ResolvedAction::Exec(_))));
        let run_id = report.run_id.unwrap();
        let end = h.sink.ends().into_iter().find(|e| e.id == run_id).unwrap();
        assert_eq!(end.status, RunStatus::Failed);
        assert_eq!(h.sink.steps(run_id).len(), 4);
    }
    assert_eq!(h.sink.starts().len(), 2, "cooldown did not skip the second test run");
}

#[tokio::test]
async fn apply_swaps_rules_while_runs_continue() {
    let v1 = CompiledRule {
        concurrency: 2,
        hash: "v1".into(),
        ..rule("r", &["t"], vec![exec("1", &["hold"])])
    };
    let mut h = harness(vec![v1]);
    h.fire("t", json!({})).await;
    let v2 = CompiledRule {
        concurrency: 2,
        hash: "v2".into(),
        ..rule("r", &["t"], vec![exec("1", &["ok", "v2"])])
    };
    h.engine.apply(vec![Arc::new(v2)]);
    h.fire("t", json!({})).await;
    let second = h.finished(1).await.remove(0);
    assert_eq!((second.rule_hash.as_str(), second.status), ("v2", RunStatus::Ok));
    assert_eq!(h.rule_status("r").active_runs, 1, "the old version still runs");
    h.runner.release(1);
    let first = h.finished(1).await.remove(0);
    assert_eq!((first.rule_hash.as_str(), first.status), ("v1", RunStatus::Ok));

    let off = CompiledRule { enabled: false, ..rule("r", &["t"], vec![exec("1", &["ok"])]) };
    h.engine.apply(vec![Arc::new(off)]);
    h.fire("t", json!({})).await;
    assert_eq!(
        h.rule_status("r").last_status,
        Some(RunStatus::Ok),
        "disabled rules stay in status"
    );
    h.engine.apply(Vec::new());
    h.fire("t", json!({})).await;
    assert!(h.engine.status().is_empty());
    assert_eq!(h.sink.starts().len(), 2, "disabled and removed rules do not run");
}

#[tokio::test]
async fn apply_cancels_queued_runs_of_removed_rules_and_starts_more_when_raised() {
    let mut h = harness(vec![
        rule("r", &["t"], vec![exec("1", &["hold"])]),
        rule("q", &["u"], vec![exec("1", &["hold"])]),
    ]);
    h.fire("t", json!({})).await;
    h.fire("t", json!({})).await;
    for _ in 0..3 {
        h.fire("u", json!({})).await;
    }
    assert_eq!(h.rule_status("q").queued, 2);
    let q3 = CompiledRule { concurrency: 3, ..rule("q", &["u"], vec![exec("1", &["hold"])]) };
    h.engine.apply(vec![Arc::new(q3)]);
    let status = h.engine.status();
    assert_eq!(status.len(), 1);
    assert_eq!(
        (status[0].active_runs, status[0].queued),
        (3, 0),
        "raised concurrency starts queued runs"
    );
    let cancelled = h.finished(1).await.remove(0);
    assert_eq!((cancelled.rule.as_str(), cancelled.status), ("r", RunStatus::Cancelled));
    assert_eq!(cancelled.reason.as_deref(), Some("rule removed"));
    h.runner.release(4);
    let runs = h.finished(4).await;
    assert!(
        runs.iter().all(|r| r.status == RunStatus::Ok),
        "the running run of the removed rule finishes"
    );
}

#[tokio::test]
async fn restore_runs_seeds_cooldown_and_last_status() {
    let h = harness(vec![CompiledRule {
        cooldown: Some(Duration::from_secs(3600)),
        ..rule("r", &["t"], vec![exec("1", &["ok"])])
    }]);
    let past = |id: i64, ago_ms: i64, status| RunSummary {
        id,
        rule: "r".into(),
        rule_hash: "h".into(),
        trigger: "t".into(),
        event_id: 1,
        queued_ms: now_ms() - ago_ms,
        started_ms: now_ms() - ago_ms,
        ended_ms: Some(now_ms() - ago_ms),
        status,
        reason: None,
        duration_ms: Some(0),
        queue_ms: 0,
    };
    h.engine
        .restore_runs(&[past(2, 1_000, RunStatus::Skipped), past(1, 60_000, RunStatus::Failed)]);
    let status = h.rule_status("r");
    assert_eq!(status.last_status, Some(RunStatus::Skipped));
    let until = status.cooldown_until_ms.unwrap();
    assert!(
        (until - (now_ms() - 60_000 + 3_600_000)).abs() < 1_000,
        "cooldown counts from the run that started"
    );
    h.fire("t", json!({})).await;
    assert_eq!(h.sink.ends()[0].status, RunStatus::Skipped);
}

#[tokio::test]
async fn spawn_consumes_events_until_the_channel_closes() {
    let mut h = harness(vec![rule("r", &["t"], vec![exec("1", &["ok"])])]);
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let task = h.engine.spawn(rx);
    tx.send(event("t", json!({}))).await.unwrap();
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);
    drop(tx);
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
}

/// Two producers and a rule-swapping task race on a 2-worker runtime (as in the service). Every
/// accepted run must end exactly once and the engine must drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_dispatch_and_apply_keep_runs_consistent() {
    let rules = |version: &str, with_drop: bool| {
        let mut rules = vec![
            CompiledRule {
                concurrency: 2,
                hash: version.into(),
                ..rule("q", &["t"], vec![exec("1", &["sleep", "1"])])
            },
            CompiledRule {
                overlap: Overlap::Replace,
                hash: version.into(),
                ..rule("rep", &["t"], vec![exec("1", &["sleep", "3"])])
            },
        ];
        if with_drop {
            rules.push(CompiledRule {
                overlap: Overlap::Drop,
                concurrency: 3,
                ..rule(
                    "drop",
                    &["t"],
                    vec![group("g", vec![exec("a", &["sleep", "2"]), exec("b", &["ok"])])],
                )
            });
        }
        rules.into_iter().map(Arc::new).collect::<Vec<_>>()
    };
    let h = harness(Vec::new());
    h.engine.apply(rules("v0", true));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let engine = Arc::clone(&h.engine);
        tasks.push(tokio::spawn(async move {
            for i in 0..200 {
                engine.dispatch(event("t", json!({"i": i}))).await;
                if i % 8 == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }));
    }
    let engine = Arc::clone(&h.engine);
    tasks.push(tokio::spawn(async move {
        for v in 1..=10 {
            engine.apply(rules(&format!("v{v}"), v % 2 == 0));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }));
    for task in tasks {
        task.await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while h.engine.status().iter().any(|s| s.active_runs > 0 || s.queued > 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the engine drains");
    h.engine.shutdown().await;

    let starts: Vec<i64> = h.sink.starts().iter().map(|s| s.id).collect();
    let mut ends: Vec<i64> = h.sink.ends().iter().map(|e| e.id).collect();
    let mut sorted = starts.clone();
    sorted.sort_unstable();
    ends.sort_unstable();
    assert_eq!(sorted, ends, "every run that started ended exactly once");
    assert!(starts.len() >= 400, "q alone saw 400 events: {}", starts.len());
    let run_ids: std::collections::HashSet<i64> = starts.into_iter().collect();
    let records = h.sink.records.lock();
    for rec in records.iter() {
        if let fw_core::history::HistoryRecord::Step(s) = rec {
            assert!(run_ids.contains(&s.run_id), "step of an unknown run");
        }
    }
}

#[tokio::test]
async fn live_events_follow_a_run() {
    use fw_core::control::LiveEvent;
    let mut h = harness(vec![rule("r", &["t"], vec![exec("1", &["ok"])])]);
    h.fire("t", json!({})).await;
    let mut kinds = Vec::new();
    let mut dispatched = None;
    while kinds.last() != Some(&"run_finished") {
        let ev = tokio::time::timeout(Duration::from_secs(5), h.rx.recv()).await.unwrap().unwrap();
        match &ev {
            LiveEvent::RunStarted { run } => assert_eq!(run.status, RunStatus::Running),
            LiveEvent::Dispatched { rules, .. } => dispatched = Some(rules.clone()),
            _ => {}
        }
        kinds.push(ev.type_name());
    }
    // `dispatched` follows the start; the run's own events may come before or after it.
    kinds.retain(|k| *k != "dispatched");
    assert_eq!(kinds, ["run_started", "step", "run_finished"]);
    assert_eq!(dispatched, Some(vec!["r".to_string()]));
}

#[tokio::test]
async fn dispatched_lists_only_rules_that_got_a_run() {
    use fw_core::control::LiveEvent;
    let mut gated = rule("gated", &["t"], vec![exec("1", &["ok"])]);
    gated.gate = gate("false");
    let mut h = harness(vec![gated]);
    for trigger in ["t", "nobody-listens"] {
        h.fire(trigger, json!({})).await;
        let ev = tokio::time::timeout(Duration::from_secs(5), h.rx.recv()).await.unwrap().unwrap();
        let LiveEvent::Dispatched { rules, .. } = ev else { panic!("{trigger}: {ev:?}") };
        assert!(rules.is_empty(), "{trigger}: {rules:?}");
    }
}

#[tokio::test]
async fn failed_and_timed_out_runs_are_reported() {
    use fw_core::event::WakeKind;
    let mut h = harness(vec![
        rule("bad", &["t"], vec![exec("1", &["fail"])]),
        rule("good", &["t"], vec![exec("1", &["ok"])]),
        CompiledRule {
            timeout: Some(Duration::from_millis(50)),
            ..rule("slow", &["t"], vec![exec("1", &["hang"])])
        },
        CompiledRule { gate: gate("event.data.missing"), ..rule("gate", &["t"], vec![]) },
    ]);
    let (tx, mut failures) = tokio::sync::mpsc::channel(16);
    h.engine.report_failures(tx);
    let mut e = event("t", json!({}));
    e.depth = 2;
    h.engine.dispatch(e).await;
    h.finished(4).await;
    let mut got: Vec<(String, RunStatus, u32)> = Vec::new();
    while let Ok(f) = failures.try_recv() {
        got.push((f.run.rule.clone(), f.run.status, f.depth));
        assert!(f.run.reason.is_some(), "{f:?}");
    }
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        got,
        [
            ("bad".to_string(), RunStatus::Failed, 2),
            ("gate".to_string(), RunStatus::Failed, 2),
            ("slow".to_string(), RunStatus::TimedOut, 2),
        ]
    );

    // Test runs (Run now, `firewhen test --execute`) are not reported.
    let mut t = event("t", json!({}));
    t.kind = WakeKind::Test;
    h.engine.test("bad", t, true).await.unwrap();
    assert!(failures.try_recv().is_err());
}

#[tokio::test]
async fn emit_steps_carry_the_next_depth_and_rules_see_tz() {
    let emit = CompiledAction::Emit {
        trigger: "next".into(),
        data: Some(
            fw_core::expr::JsonTemplate::parse(&json!({"day": "{{ date(now, tz) }}"})).unwrap(),
        ),
    };
    let mut h = harness(vec![CompiledRule {
        gate: gate("tz == 'Asia/Tokyo'"),
        tz: chrono_tz::Asia::Tokyo,
        ..rule("r", &["t"], vec![step("e", emit), exec("2", &["ok", "{{ tz }}"])])
    }]);
    let mut e = event("t", json!({}));
    e.depth = 4;
    h.engine.dispatch(e).await;
    assert_eq!(h.finished(1).await[0].status, RunStatus::Ok);
    let calls: Vec<ResolvedAction> = h.runner.calls.lock().iter().map(|(_, a)| a.clone()).collect();
    let today =
        chrono::Utc::now().with_timezone(&chrono_tz::Asia::Tokyo).format("%Y-%m-%d").to_string();
    match &calls[0] {
        ResolvedAction::Emit(s) => {
            assert_eq!((s.trigger.as_str(), s.depth), ("next", 5));
            assert_eq!(s.data, json!({ "day": today }));
        }
        other => panic!("{other:?}"),
    }
    match &calls[1] {
        ResolvedAction::Exec(s) => assert_eq!(s.argv, ["ok", "Asia/Tokyo"]),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn live_step_events_carry_a_cut_output() {
    let big = "x".repeat(5000);
    let mut h = harness(vec![rule("r", &["t"], vec![exec("1", &["ok", &big])])]);
    let mut live = h.live.subscribe();
    h.fire("t", json!({})).await;
    let run = h.finished(1).await.remove(0);
    assert_eq!(h.sink.steps(run.id)[0].out, big, "history keeps the whole output");
    let step = std::iter::from_fn(|| live.try_recv().ok())
        .find_map(|e| match e {
            fw_core::control::LiveEvent::Step { step } => Some(step),
            _ => None,
        })
        .expect("a live step event");
    assert_eq!(step.out.len(), fw_core::control::LIVE_TEXT_MAX);
    assert!(step.out_truncated && !step.err_truncated);
}
