//! `every`, `cron`, `at`, clock jumps and missed times.

use super::*;
use fw_core::event::WakeKind;
use tokio::time::Instant;

fn scheduled(e: &Event) -> i64 {
    e.data["scheduled_ms"].as_i64().expect("scheduled_ms")
}

/// The first due time, once the trigger's task has computed it.
async fn next_due(h: &H, name: &str) -> i64 {
    for _ in 0..100 {
        if let Some(n) = h.status_of(name).next_ms {
            return n;
        }
        tokio::time::sleep(ms(10)).await;
    }
    panic!("no next due time for {name}");
}

#[tokio::test]
async fn every_fires_on_cadence() {
    let mut h = harness();
    let start = Instant::now();
    h.host.apply(vec![Arc::new(trig("tick", WakeSource::Every(ms(150))))]);
    let first = h.event(ms(2000)).await.expect("first wake");
    assert!(start.elapsed() >= ms(140), "first wake one interval after start");
    assert_eq!(first.kind, WakeKind::Time);
    assert_eq!(first.trigger, "tick");
    assert_eq!((first.value.clone(), first.prev.clone()), (None, None));
    let second = h.event(ms(2000)).await.expect("second wake");
    let third = h.event(ms(2000)).await.expect("third wake");
    assert_eq!(scheduled(&second) - scheduled(&first), 150);
    assert_eq!(scheduled(&third) - scheduled(&second), 150);
    assert!(third.at_ms - scheduled(&third) < 100, "fires close to its due time");
    let st = h.status_of("tick");
    assert_eq!(st.wake, "every 150ms");
    assert!(st.running);
    assert!(st.next_ms.unwrap() > scheduled(&third));
    assert_eq!(st.last_fired_ms, Some(third.at_ms));
    // State of a trigger without a value: time only.
    let s = h.state.get("tick").unwrap();
    assert_eq!((s.value, s.at_ms, s.fired_ms), (None, third.at_ms, Some(third.at_ms)));
}

#[tokio::test]
async fn cron_fires_each_second() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(trig("sec", WakeSource::Cron("* * * * * *".into())))]);
    let next = next_due(&h, "sec").await;
    assert_eq!(next % 1000, 0);
    let a = h.event(ms(2500)).await.expect("first");
    let b = h.event(ms(2500)).await.expect("second");
    assert_eq!(scheduled(&a) % 1000, 0);
    assert_eq!(scheduled(&b) - scheduled(&a), 1000);
}

#[tokio::test]
async fn at_fires_once() {
    let mut h = harness();
    let due = h.clock.now_ms() + 200;
    h.host.apply(vec![
        Arc::new(trig("once", WakeSource::At(due))),
        Arc::new(trig("past", WakeSource::At(due - 10_000))),
    ]);
    assert_eq!(next_due(&h, "once").await, due);
    assert_eq!(h.status_of("past").next_ms, None);
    let e = h.event(ms(2000)).await.expect("at wake");
    assert_eq!((e.trigger.as_str(), scheduled(&e)), ("once", due));
    assert!(h.events_for(ms(500)).await.is_empty(), "fires once; a past `at` never");
    assert_eq!(h.status_of("once").next_ms, None);
}

fn hourly(missed: Missed) -> CompiledTrigger {
    CompiledTrigger { missed, ..trig("hourly", WakeSource::Every(Duration::from_secs(3600))) }
}

#[tokio::test]
async fn clock_jump_wakes_once_for_missed_times() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(hourly(Missed::Once))]);
    let first_due = next_due(&h, "hourly").await;
    tokio::time::sleep(ms(100)).await;
    // "Sleep" through two and a half intervals.
    h.clock.shift(2 * 3_600_000 + 30 * 60_000);
    let e = h.event(ms(2000)).await.expect("one wake for the missed times");
    assert_eq!(scheduled(&e), first_due + 3_600_000, "the latest missed time");
    assert!(h.events_for(ms(300)).await.is_empty(), "only one wake");
    assert_eq!(h.status_of("hourly").next_ms, Some(first_due + 2 * 3_600_000));
}

#[tokio::test]
async fn clock_jump_skips_missed_times() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(hourly(Missed::Skip))]);
    let first_due = next_due(&h, "hourly").await;
    tokio::time::sleep(ms(100)).await;
    h.clock.shift(2 * 3_600_000 + 30 * 60_000);
    assert!(h.events_for(ms(600)).await.is_empty(), "missed times are skipped");
    assert_eq!(h.status_of("hourly").next_ms, Some(first_due + 2 * 3_600_000));
}

#[tokio::test]
async fn clock_going_back_recomputes_next_due() {
    let h = harness();
    h.host.apply(vec![Arc::new(hourly(Missed::Once))]);
    next_due(&h, "hourly").await;
    tokio::time::sleep(ms(100)).await;
    h.clock.shift(-3 * 3_600_000);
    let deadline = Instant::now() + ms(2000);
    loop {
        let next = h.status_of("hourly").next_ms.unwrap();
        let ahead = next - h.clock.now_ms();
        if ahead <= 3_600_000 {
            assert!(ahead > 3_500_000, "re-anchored one interval after the new now");
            break;
        }
        assert!(Instant::now() < deadline, "next due not recomputed after the clock went back");
        tokio::time::sleep(ms(20)).await;
    }
}

#[tokio::test]
async fn small_drift_is_not_a_jump() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(hourly(Missed::Once))]);
    let due = next_due(&h, "hourly").await;
    h.clock.shift(1_500);
    assert!(h.events_for(ms(300)).await.is_empty());
    assert_eq!(h.status_of("hourly").next_ms, Some(due));
}
