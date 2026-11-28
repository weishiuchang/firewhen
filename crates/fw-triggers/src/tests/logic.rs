//! Emit, `if`, probes, values, change detection, baseline, settle, failed probes.

use super::*;
use fw_core::action::ResolvedAction;
use fw_core::control::ControlError;
use fw_core::event::WakeKind;
use fw_core::state::TriggerState;
use serde_json::{Value, json};
use std::collections::HashMap;

fn manual(name: &str) -> CompiledTrigger {
    trig(name, WakeSource::Manual)
}

/// A trigger whose probe returns `wake.data.v`.
fn probed(settle: Option<Duration>) -> CompiledTrigger {
    CompiledTrigger { probe: Some(probe("{{ wake.data.v }}")), settle, ..manual("p") }
}

async fn emit(h: &H, name: &str, payload: Value) -> fw_core::control::EmitResult {
    h.host.emit(name, payload).await.expect("emit")
}

#[tokio::test]
async fn emit_fires_event_only_trigger() {
    let mut h = harness();
    // The wake's time (`last_wake_ms`) and the event's are separate readings: a clock standing
    // still makes them agree.
    let now = h.clock.freeze();
    h.host.apply(vec![Arc::new(manual("deploy"))]);
    let r = emit(&h, "deploy", json!({"service": "api"})).await;
    assert!(r.fired);
    let e = h.event(ms(1000)).await.expect("event");
    assert_eq!(Some(e.id), r.event_id);
    assert_eq!((e.trigger.as_str(), e.kind), ("deploy", WakeKind::Manual));
    assert_eq!(e.data, json!({"service": "api"}));
    assert_eq!((e.value, e.prev), (None, None));
    assert_eq!(e.at_ms, now, "the trigger's clock");
    let s = h.state.get("deploy").unwrap();
    assert_eq!((s.fired_ms, s.at_ms), (Some(e.at_ms), e.at_ms));
    assert_eq!(h.sink.events().len(), 1);
    assert_eq!(h.sink.events()[0].id, e.id);
    match h.live.try_recv() {
        Ok(LiveEvent::Fired { event }) => assert_eq!(event.id, e.id),
        other => panic!("expected a fired live event, got {other:?}"),
    }
    assert_eq!(h.status_of("deploy").last_wake_ms, Some(e.at_ms));
}

#[tokio::test]
async fn emit_unknown_and_disabled() {
    let h = harness();
    h.host.apply(vec![Arc::new(CompiledTrigger { enabled: false, ..manual("off") })]);
    assert!(matches!(h.host.emit("nope", json!({})).await, Err(ControlError::NotFound(_))));
    let r = emit(&h, "off", json!({})).await;
    assert!(!r.fired);
    assert!(r.note.unwrap().contains("disabled"));
    let st = h.status_of("off");
    assert!(!st.running);
    assert_eq!(st.wake, "event");
}

#[tokio::test]
async fn if_gates_wakes() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(CompiledTrigger {
        gate: Some(prog("wake.data.x > 1")),
        ..manual("g")
    })]);
    let r = emit(&h, "g", json!({"x": 1})).await;
    assert!(!r.fired && r.note.unwrap().contains("`if` is false"));
    assert!(emit(&h, "g", json!({"x": 2})).await.fired);
    let r = emit(&h, "g", json!({})).await;
    assert!(!r.fired && r.note.unwrap().contains("if:"));
    assert!(h.status_of("g").error.unwrap().starts_with("if:"));
    assert_eq!(h.events_for(ms(100)).await.len(), 1);
    assert!(emit(&h, "g", json!({"x": 1})).await.note.is_some());
    assert_eq!(h.status_of("g").error, None, "a good wake clears the error");
    assert!(h.runner.calls.lock().is_empty());
}

#[tokio::test]
async fn if_sees_state_and_now() {
    let mut states = HashMap::new();
    states.insert(
        "net".to_string(),
        TriggerState { value: Some(json!(true)), at_ms: 1, ..Default::default() },
    );
    let mut h = harness_with(native(), StateStore::new(states));
    let gate = prog("state.net.value == true && now > 0 && now_ms > now && wake.kind == 'manual'");
    h.host.apply(vec![
        Arc::new(manual("net")),
        Arc::new(CompiledTrigger { gate: Some(gate), ..manual("g") }),
    ]);
    assert!(emit(&h, "g", json!({})).await.fired);
    assert!(h.event(ms(500)).await.is_some());
}

#[tokio::test]
async fn fires_only_on_change_after_a_baseline() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(probed(None))]);
    let notes = [
        (json!(1), false, "baseline"),
        (json!(1), false, "unchanged"),
        (json!(2), true, "changed"),
        (json!(2), false, "unchanged"),
        (json!("x"), true, "changed"),
    ];
    for (v, fired, note) in &notes {
        let r = emit(&h, "p", json!({ "v": v })).await;
        assert_eq!(r.fired, *fired, "{v}: {r:?}");
        assert!(r.note.as_deref().unwrap().contains(note), "{v}: {r:?}");
    }
    let events = h.events_for(ms(100)).await;
    assert_eq!(events.len(), 2);
    assert_eq!((events[0].value.clone(), events[0].prev.clone()), (Some(json!(2)), Some(json!(1))));
    assert_eq!(
        (events[1].value.clone(), events[1].prev.clone()),
        (Some(json!("x")), Some(json!(2)))
    );
    let s = h.state.get("p").unwrap();
    assert_eq!((s.value, s.prev), (Some(json!("x")), Some(json!(2))));

    let probes = h.sink.probes();
    assert_eq!(
        probes.iter().map(|p| p.changed).collect::<Vec<_>>(),
        [true, false, true, false, true]
    );
    assert!(probes.iter().all(|p| p.ok && p.duration_ms == 2));
    assert_eq!(probes[0].output.as_deref(), Some("1\n"));
    assert_eq!(probes[1].output, None, "output only stored when the value changed");
    // Non-JSON output: the trimmed text.
    assert_eq!(probes[4].value, Some(json!("x")));
    // The probe is rendered with the wake in scope.
    match &h.runner.calls.lock()[2] {
        ResolvedAction::Exec(e) => assert_eq!(e.argv, ["probe", "2"]),
        other => panic!("{other:?}"),
    }
    assert!(matches!(h.live.try_recv(), Ok(LiveEvent::Probe { .. })));
    assert_eq!(h.status_of("p").value, Some(json!("x")));
}

#[tokio::test]
async fn previous_value_from_state_means_no_baseline() {
    let mut states = HashMap::new();
    states.insert(
        "p".to_string(),
        TriggerState { value: Some(json!(1)), at_ms: 5, ..Default::default() },
    );
    let mut h = harness_with(native(), StateStore::new(states));
    h.host.apply(vec![Arc::new(probed(None))]);
    assert!(!emit(&h, "p", json!({"v": 1})).await.fired);
    assert!(emit(&h, "p", json!({"v": 2})).await.fired);
    let e = h.event(ms(500)).await.unwrap();
    assert_eq!((e.value, e.prev), (Some(json!(2)), Some(json!(1))));
}

#[tokio::test]
async fn value_expression_over_the_probe() {
    let mut h = harness();
    let t = CompiledTrigger {
        probe: Some(probe("{{ json(wake.data) }}")),
        value: Some(prog("probe.json.n > 5 && probe.ok")),
        ..manual("v")
    };
    h.host.apply(vec![Arc::new(t)]);
    assert!(emit(&h, "v", json!({"n": 3})).await.note.unwrap().contains("baseline"));
    assert!(emit(&h, "v", json!({"n": 7})).await.fired);
    assert!(!emit(&h, "v", json!({"n": 9})).await.fired);
    let e = h.event(ms(500)).await.unwrap();
    assert_eq!((e.value, e.prev), (Some(json!(true)), Some(json!(false))));
}

#[tokio::test]
async fn value_without_probe() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(CompiledTrigger {
        value: Some(prog("wake.data.v * 2")),
        ..manual("v")
    })]);
    emit(&h, "v", json!({"v": 1})).await;
    assert!(emit(&h, "v", json!({"v": 2})).await.fired);
    let e = h.event(ms(500)).await.unwrap();
    assert_eq!((e.value, e.prev), (Some(json!(4)), Some(json!(2))));
    let probes = h.sink.probes();
    assert_eq!(probes.len(), 2);
    assert!(probes.iter().all(|p| p.ok && p.duration_ms == 0 && p.output.is_none()));
    assert!(h.runner.calls.lock().is_empty());
}

#[tokio::test]
async fn failed_probe_changes_nothing() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(probed(None))]);
    emit(&h, "p", json!({"v": 1})).await;
    let r = emit(&h, "p", json!({"v": "fail"})).await;
    assert!(!r.fired && r.note.unwrap().contains("probe failed: exit code 1"));
    let failed = h.sink.probes().pop().unwrap();
    assert!(!failed.ok && !failed.changed && failed.value.is_none());
    assert_eq!(failed.output.as_deref(), Some("partial\nboom"));
    assert_eq!(failed.error.as_deref(), Some("exit code 1"));
    assert_eq!(h.state.get("p").unwrap().value, Some(json!(1)));
    assert!(h.status_of("p").error.unwrap().contains("probe failed"));
    assert!(emit(&h, "p", json!({"v": 2})).await.fired);
    let e = h.event(ms(500)).await.unwrap();
    assert_eq!(e.prev, Some(json!(1)), "the failed probe was not a value");
    assert_eq!(h.status_of("p").error, None);
}

#[tokio::test]
async fn value_and_template_errors_count_as_failed_probes() {
    let h = harness();
    h.host.apply(vec![
        Arc::new(CompiledTrigger { value: Some(prog("probe.json.missing")), ..probed(None) }),
        Arc::new(CompiledTrigger { probe: Some(probe("{{ wake.data.nope }}")), ..manual("t") }),
    ]);
    let r = emit(&h, "p", json!({"v": 1})).await;
    assert!(r.note.unwrap().contains("probe failed: value:"));
    let r = emit(&h, "t", json!({})).await;
    assert!(r.note.unwrap().contains("probe failed: probe template:"));
    assert!(h.sink.probes().iter().all(|p| !p.ok));
    assert!(h.state.get("p").is_none_or(|s| s.value.is_none()));
}

#[tokio::test]
async fn settle_debounces_wakes() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(CompiledTrigger { settle: Some(ms(300)), ..manual("d") })]);
    let start = tokio::time::Instant::now();
    for k in 1..=3 {
        let r = emit(&h, "d", json!({ "k": k })).await;
        assert!(!r.fired && r.note.unwrap().contains(&format!("{k} merged")));
        tokio::time::sleep(ms(100)).await;
    }
    let e = h.event(ms(2000)).await.expect("debounced event");
    assert!(start.elapsed() >= ms(480), "fires once quiet for `settle` after the last wake");
    assert_eq!(e.data, json!({"k": 3, "count": 3}));
    assert!(h.events_for(ms(400)).await.is_empty(), "one event for the burst");
}

#[tokio::test]
async fn settle_holds_a_new_value() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(probed(Some(ms(300))))]);
    emit(&h, "p", json!({"v": 1})).await;
    let start = tokio::time::Instant::now();
    assert!(emit(&h, "p", json!({"v": 2})).await.note.unwrap().contains("settling"));
    tokio::time::sleep(ms(100)).await;
    assert!(
        emit(&h, "p", json!({"v": 2, "w": "later"}))
            .await
            .note
            .unwrap()
            .contains("settling: fires in")
    );
    assert_eq!(h.state.get("p").unwrap().value, Some(json!(1)), "not reported while settling");
    let e = h.event(ms(2000)).await.expect("settled event");
    let waited = start.elapsed();
    assert!(waited >= ms(290) && waited < ms(1000), "{waited:?}");
    assert_eq!((e.value, e.prev), (Some(json!(2)), Some(json!(1))));
    assert_eq!(e.data, json!({"v": 2, "w": "later"}), "the latest wake's data");
}

#[tokio::test]
async fn settle_flip_back_does_not_fire() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(probed(Some(ms(300))))]);
    emit(&h, "p", json!({"v": 1})).await;
    emit(&h, "p", json!({"v": 2})).await;
    tokio::time::sleep(ms(100)).await;
    let r = emit(&h, "p", json!({"v": 1})).await;
    assert!(r.note.unwrap().contains("changed back"));
    assert!(h.events_for(ms(600)).await.is_empty());
    assert_eq!(h.state.get("p").unwrap().value, Some(json!(1)));
}

#[tokio::test]
async fn settle_restarts_on_a_different_new_value() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(probed(Some(ms(300))))]);
    emit(&h, "p", json!({"v": 1})).await;
    emit(&h, "p", json!({"v": 5})).await;
    tokio::time::sleep(ms(200)).await;
    let start = tokio::time::Instant::now();
    emit(&h, "p", json!({"v": 6})).await;
    let e = h.event(ms(2000)).await.expect("event for the last value");
    assert!(start.elapsed() >= ms(290));
    assert_eq!((e.value, e.prev), (Some(json!(6)), Some(json!(1))));
    assert!(h.events_for(ms(400)).await.is_empty());
}

#[test]
fn state_is_built_only_when_mentioned() {
    assert!(!crate::task::uses_state(&CompiledTrigger {
        gate: Some(prog("wake.data.x > 1")),
        ..probed(None)
    }));
    assert!(crate::task::uses_state(&CompiledTrigger {
        gate: Some(prog("state.a.value")),
        ..manual("a")
    }));
    assert!(crate::task::uses_state(&CompiledTrigger {
        probe: Some(probe("{{ state.a.at }}")),
        ..manual("a")
    }));
    assert!(crate::task::uses_state(&CompiledTrigger {
        value: Some(prog("has(state.a)")),
        ..manual("a")
    }));
}
