//! Emits from rules (`emit_as`): their kind and chain depth reach the event; `tz` is in scope.

use super::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_emits_keep_their_kind_and_depth() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(trig("next", WakeSource::Manual))]);
    let r = h.host.emit_as("next", json!({"n": 1}), WakeKind::Rule, 3).await.unwrap();
    assert!(r.fired, "{r:?}");
    let e = h.event(ms(2000)).await.expect("an event");
    assert_eq!((e.kind, e.depth, e.data), (WakeKind::Rule, 3, json!({"n": 1})));
    assert_eq!(h.sink.events()[0].kind, WakeKind::Rule);

    h.host.emit("next", json!({})).await.unwrap();
    let e = h.event(ms(2000)).await.expect("an event");
    assert_eq!((e.kind, e.depth), (WakeKind::Manual, 0));
    assert!(matches!(
        h.host.emit_as("gone", json!({}), WakeKind::Rule, 1).await,
        Err(ControlError::NotFound(_))
    ));
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settled_wakes_keep_the_deepest_chain() {
    let mut h = harness();
    let t = CompiledTrigger { settle: Some(ms(150)), ..trig("burst", WakeSource::Manual) };
    h.host.apply(vec![Arc::new(t)]);
    for depth in [2, 5, 1] {
        h.host.emit_as("burst", json!({}), WakeKind::Rule, depth).await.unwrap();
    }
    let e = h.event(ms(2000)).await.expect("the settled event");
    assert_eq!((e.depth, e.data["count"].clone()), (5, json!(3)));
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tz_is_the_triggers_time_zone() {
    let h = harness();
    let t = CompiledTrigger {
        value: Some(prog("tz + ' ' + date(wake.at, tz)")),
        tz: chrono_tz::Asia::Tokyo,
        ..trig("day", WakeSource::Manual)
    };
    h.host.apply(vec![Arc::new(t)]);
    h.host.emit("day", json!({})).await.unwrap();
    let v = h.status_of("day").value.expect("a baseline value");
    let today = chrono::Utc::now().with_timezone(&chrono_tz::Asia::Tokyo).format("%Y-%m-%d");
    // The test clock starts at the real time; a midnight between the two reads is unlikely.
    assert_eq!(v, json!(format!("Asia/Tokyo {today}")));
    h.host.shutdown().await;
}
