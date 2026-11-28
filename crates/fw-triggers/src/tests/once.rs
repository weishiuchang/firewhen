//! `once` triggers: the first fire goes to the once channel, then the trigger stays spent until
//! it is re-armed or its version changes.

use super::*;
use serde_json::json;

fn once(name: &str, wake: WakeSource) -> CompiledTrigger {
    CompiledTrigger { once: true, ..trig(name, wake) }
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(ms(3000), rx.recv()).await.expect("a once event in time").expect("open")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fires_once_into_the_once_channel_then_stays_spent() {
    let mut h = harness();
    let mut once_events = h.host.take_once_events().expect("once events");
    assert!(h.host.take_once_events().is_none(), "handed out once");
    let t = Arc::new(once("tick", WakeSource::Every(ms(50))));
    h.host.apply(vec![Arc::clone(&t)]);
    let first = next(&mut once_events).await;
    assert_eq!(first.trigger, "tick");

    tokio::time::sleep(ms(300)).await;
    assert!(once_events.try_recv().is_err(), "fired again");
    assert!(h.events.try_recv().is_err(), "a once event went to the engine's channel");
    assert_eq!(h.sink.events().len(), 1);
    let s = h.status_of("tick");
    assert!(!s.running && s.next_ms.is_none(), "{s:?}");
    assert_eq!(s.wake, "every 50ms, once");
    let r = h.host.emit("tick", json!({})).await.unwrap();
    assert!(!r.fired && r.note.as_deref().is_some_and(|n| n.contains("fired once")), "{r:?}");

    // The same version applied again stays spent; re-arming starts it again.
    h.host.apply(vec![Arc::clone(&t)]);
    tokio::time::sleep(ms(200)).await;
    assert!(once_events.try_recv().is_err(), "re-applying the same version re-armed it");
    assert!(h.host.rearm("tick"));
    assert!(!h.host.rearm("tick"), "only a spent trigger re-arms");
    assert!(!h.host.rearm("missing"));
    assert_ne!(next(&mut once_events).await.id, first.id);
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_emit_spends_it_and_a_new_version_starts_fresh() {
    let mut h = harness();
    let mut once_events = h.host.take_once_events().unwrap();
    h.host.apply(vec![Arc::new(once("go", WakeSource::Manual))]);
    assert!(h.host.emit("go", json!({"n": 1})).await.unwrap().fired);
    assert_eq!(next(&mut once_events).await.data, json!({"n": 1}));
    assert!(!h.host.emit("go", json!({})).await.unwrap().fired);
    h.host.once_failed("go", "disk full");
    let error = h.status_of("go").error.unwrap_or_default();
    assert!(error.contains("disk full") && error.contains("re-arm"), "{error}");

    let changed = CompiledTrigger { hash: "h2".into(), ..once("go", WakeSource::Manual) };
    h.host.apply(vec![Arc::new(changed)]);
    assert_eq!(h.status_of("go").error, None);
    assert!(h.host.emit("go", json!({})).await.unwrap().fired);
    next(&mut once_events).await;

    // Without `once`, nothing is spent and events go to the engine.
    h.host.apply(vec![Arc::new(trig("plain", WakeSource::Manual))]);
    for _ in 0..2 {
        assert!(h.host.emit("plain", json!({})).await.unwrap().fired);
        assert!(h.event(ms(1000)).await.is_some());
    }
    h.host.once_failed("plain", "x");
    assert_eq!(h.status_of("plain").error, None, "only a spent trigger shows it");
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_once_stream_stops_its_command_after_the_first_line() {
    let h = harness();
    let mut once_events = h.host.take_once_events().unwrap();
    h.host.apply(vec![Arc::new(once("s", stream("echo $$; echo two; exec sleep 30")))]);
    let e = next(&mut once_events).await;
    let pid: i32 = e.data["line"].as_str().unwrap().parse().unwrap();
    assert!(wait_dead(pid).await, "the stream's command still runs after the trigger fired");
    assert!(once_events.try_recv().is_err(), "a second line fired");
    h.host.shutdown().await;
}
