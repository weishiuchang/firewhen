//! `apply`: unchanged triggers keep running, changed ones restart, removed ones stop.

use super::*;
use fw_core::state::TriggerState;
use serde_json::json;
use std::collections::HashMap;

/// Prints the pid of a `sleep` it started, then waits.
fn pid_stream(hash: &str) -> Arc<CompiledTrigger> {
    Arc::new(CompiledTrigger { hash: hash.into(), ..trig("s", stream("sleep 30 & echo $!; wait")) })
}

fn manual(name: &str) -> Arc<CompiledTrigger> {
    Arc::new(trig(name, WakeSource::Manual))
}

async fn pid_line(h: &mut H) -> i32 {
    let e = h.event(ms(3000)).await.expect("pid line");
    assert_eq!(e.trigger, "s");
    e.data["line"].as_str().unwrap().trim().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_diffs_by_identity() {
    let mut states = HashMap::new();
    for n in ["m", "gone", "old"] {
        states.insert(
            n.to_string(),
            TriggerState { value: Some(json!(1)), at_ms: 1, ..Default::default() },
        );
    }
    let mut h = harness_with(native(), StateStore::new(states));
    let disabled = Arc::new(CompiledTrigger { enabled: false, ..trig("d", WakeSource::Manual) });
    let (s1, m, gone) = (pid_stream("h1"), manual("m"), manual("gone"));
    h.host.apply(vec![Arc::clone(&s1), Arc::clone(&m), Arc::clone(&disabled), Arc::clone(&gone)]);
    let pid1 = pid_line(&mut h).await;
    let names: Vec<(String, bool)> =
        h.host.status().into_iter().map(|s| (s.name, s.running)).collect();
    assert_eq!(
        names,
        [("d".to_string(), false), ("gone".into(), true), ("m".into(), true), ("s".into(), true)]
    );
    assert!(h.state.get("old").is_none(), "state of unknown triggers dropped");
    assert!(h.state.get("m").is_some(), "state of known triggers kept");

    // The same objects (fw-config reuses the Arc of an unchanged object): nothing restarts.
    h.host.apply(vec![Arc::clone(&s1), Arc::clone(&m), Arc::clone(&disabled), Arc::clone(&gone)]);
    assert!(h.events_for(ms(400)).await.is_empty(), "unchanged stream restarted");
    assert!(alive(pid1));

    // A recompiled object (new Arc, here a changed hash): restarted, the old process group
    // killed; removed trigger stopped.
    h.host.apply(vec![pid_stream("h2"), manual("m"), Arc::clone(&disabled)]);
    let pid2 = pid_line(&mut h).await;
    assert_ne!(pid1, pid2);
    assert!(wait_dead(pid1).await, "old stream process survived the restart");
    assert!(h.host.status().iter().all(|s| s.name != "gone"));
    assert!(h.state.get("gone").is_none(), "state of a removed trigger dropped");
    assert!(matches!(
        h.host.emit("gone", json!({})).await,
        Err(fw_core::control::ControlError::NotFound(_))
    ));
    assert_eq!(h.state.get("m").unwrap().value, Some(json!(1)));

    // A time-zone change alone also restarts (it can come from settings).
    h.host.apply(vec![
        Arc::new(CompiledTrigger { tz: chrono_tz::Europe::London, ..(*pid_stream("h2")).clone() }),
        manual("m"),
    ]);
    let pid3 = pid_line(&mut h).await;
    assert!(wait_dead(pid2).await);

    // Disabling stops it.
    h.host.apply(vec![Arc::new(CompiledTrigger { enabled: false, ..(*pid_stream("h3")).clone() })]);
    assert!(wait_dead(pid3).await, "disabled stream kept running");
    let st = h.status_of("s");
    assert!(!st.running && st.next_ms.is_none());
    h.host.shutdown().await;
}

#[tokio::test]
async fn emits_during_a_restart_are_answered() {
    let h = harness();
    h.host.apply(vec![manual("m")]);
    let host = Arc::clone(&h.host);
    let emits = tokio::spawn(async move {
        let mut answered = 0;
        for i in 0..50 {
            match host.emit("m", json!({ "i": i })).await {
                Ok(r) if r.fired => answered += 1,
                Ok(r) => panic!("{r:?}"),
                Err(fw_core::control::ControlError::Internal(_)) => answered += 1,
                Err(e) => panic!("{e}"),
            }
        }
        answered
    });
    for i in 0..20 {
        let t = CompiledTrigger { hash: format!("h{i}"), ..trig("m", WakeSource::Manual) };
        h.host.apply(vec![Arc::new(t)]);
        tokio::task::yield_now().await;
    }
    assert_eq!(tokio::time::timeout(ms(3000), emits).await.expect("emits hang").unwrap(), 50);
}
