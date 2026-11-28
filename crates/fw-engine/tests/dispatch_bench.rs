//! Dispatch micro-benchmark: events through a rule whose gate is false (SPEC.md §12).
//! Prints the per-event cost; asserts the < 10 µs target only in release builds.

mod common;

use common::*;
use fw_core::compiled::CompiledRule;
use serde_json::json;
use std::time::Instant;

const EVENTS: u32 = 100_000;

#[tokio::test]
async fn dispatch_with_false_gate() {
    let h = harness(vec![
        CompiledRule {
            gate: gate("event.data.n > 1000000 && state.net.value == true"),
            ..rule("r", &["t"], vec![exec("1", &["ok"])])
        },
        rule("elsewhere", &["other"], vec![exec("1", &["ok"])]),
    ]);
    h.state.update("net", |s| s.value = Some(json!(true)));
    let template = event("t", json!({"n": 1, "line": "a typical stream line with some text"}));
    let t0 = Instant::now();
    for n in 0..EVENTS {
        let mut e = template.clone();
        e.id = i64::from(n);
        h.engine.dispatch(e).await;
    }
    let per_event = t0.elapsed() / EVENTS;
    println!("dispatch with a false gate: {per_event:?} per event ({EVENTS} events)");
    assert!(h.sink.records.lock().is_empty());
    assert!(h.runner.calls.lock().is_empty());
    if !cfg!(debug_assertions) {
        assert!(per_event.as_micros() < 10, "dispatch took {per_event:?} per event");
    }
}
