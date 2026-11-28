use fw_core::event::WakeKind;
use fw_core::history::*;
use fw_core::util::{id_time_ms, min_id_at, new_id, now_ms};
use fw_store::{Store, StoreOptions};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HOUR: i64 = 3_600_000;

fn open(dir: &tempfile::TempDir, opts: StoreOptions) -> Arc<Store> {
    Store::open(&dir.path().join("data/firewhen.db"), opts).expect("open store")
}

fn probe(trigger: &str, at_ms: i64, value: Option<Value>, output: Option<String>) -> HistoryRecord {
    HistoryRecord::Probe(ProbeRecord {
        trigger: trigger.into(),
        at_ms,
        duration_ms: 12,
        ok: value.is_some(),
        value: value.clone(),
        changed: false,
        error: if value.is_some() { None } else { Some("probe failed".into()) },
        output,
    })
}

fn event(
    id: i64,
    trigger: &str,
    at_ms: i64,
    value: Option<Value>,
    prev: Option<Value>,
) -> EventRecord {
    EventRecord {
        id,
        trigger: trigger.into(),
        at_ms,
        kind: WakeKind::Time,
        value,
        prev,
        data: json!({"n": 1}),
    }
}

fn run_start(id: i64, rule: &str, event_id: i64, queued_ms: i64, started_ms: i64) -> HistoryRecord {
    HistoryRecord::RunStart(RunStartRecord {
        id,
        rule: rule.into(),
        rule_hash: format!("hash-{rule}"),
        trigger: "tick".into(),
        event_id,
        queued_ms,
        started_ms,
    })
}

fn run_end(id: i64, rule: &str, ended_ms: i64, status: RunStatus) -> HistoryRecord {
    HistoryRecord::RunEnd(RunEndRecord { id, rule: rule.into(), ended_ms, status, reason: None })
}

fn step(run_id: i64, id: &str, started_ms: i64, out: &str) -> StepRecord {
    StepRecord {
        run_id,
        step: id.into(),
        attempt: 1,
        kind: "exec".into(),
        started_ms,
        duration_ms: 5,
        wait_ms: 1,
        ok: true,
        skipped: false,
        exit: Some(0),
        status: None,
        error: None,
        out: out.into(),
        err: String::new(),
        out_truncated: false,
        err_truncated: false,
    }
}

#[test]
fn round_trip_of_every_record_kind() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions::default());
    let t0 = now_ms() - HOUR;

    let p1 = ProbeRecord {
        trigger: "web".into(),
        at_ms: t0,
        duration_ms: 40,
        ok: true,
        value: Some(json!({"etag": "a", "n": 1})),
        changed: true,
        error: None,
        output: Some("<html>".into()),
    };
    let p2 = ProbeRecord {
        trigger: "web".into(),
        at_ms: t0 + 1000,
        duration_ms: 50,
        ok: false,
        value: None,
        changed: false,
        error: Some("timeout".into()),
        output: None,
    };
    let ev = EventRecord {
        id: new_id(),
        trigger: "web".into(),
        at_ms: t0 + 10,
        kind: WakeKind::Manual,
        value: Some(json!(null)),
        prev: None,
        data: json!({"paths": ["/a", "/b"]}),
    };
    let run_id = new_id();
    let start = RunStartRecord {
        id: run_id,
        rule: "notify".into(),
        rule_hash: "h1".into(),
        trigger: "web".into(),
        event_id: ev.id,
        queued_ms: t0 + 10,
        started_ms: t0 + 15,
    };
    let s1 = StepRecord {
        run_id,
        step: "1".into(),
        attempt: 1,
        kind: "exec".into(),
        started_ms: t0 + 16,
        duration_ms: 7,
        wait_ms: 2,
        ok: false,
        skipped: false,
        exit: Some(3),
        status: None,
        error: Some("exit 3".into()),
        out: "hello\n".into(),
        err: "oops\n".into(),
        out_truncated: true,
        err_truncated: false,
    };
    let s2 = StepRecord {
        attempt: 2,
        started_ms: t0 + 30,
        ok: true,
        exit: Some(0),
        error: None,
        out: String::new(),
        err: String::new(),
        out_truncated: false,
        ..s1.clone()
    };
    let s3 = StepRecord {
        step: "2".into(),
        kind: "http".into(),
        started_ms: t0 + 40,
        exit: None,
        status: Some(204),
        skipped: true,
        ..s2.clone()
    };
    let end = RunEndRecord {
        id: run_id,
        rule: "notify".into(),
        ended_ms: t0 + 60,
        status: RunStatus::Ok,
        reason: Some("done".into()),
    };
    let sample = SampleRecord {
        at_ms: t0,
        cpu_user_ms: 10,
        cpu_sys_ms: 5,
        rss_bytes: 20 << 20,
        db_bytes: 4096,
        open_fds: 12,
    };
    for rec in [
        HistoryRecord::Snapshot { hash: "h1".into(), text: "on: [web]\n".into() },
        HistoryRecord::Snapshot { hash: "h1".into(), text: "on: [web]\n".into() },
        HistoryRecord::Probe(p1.clone()),
        HistoryRecord::Probe(p2.clone()),
        HistoryRecord::Event(ev.clone()),
        HistoryRecord::RunStart(start),
        HistoryRecord::Step(s1.clone()),
        HistoryRecord::Step(s2.clone()),
        HistoryRecord::Step(s3.clone()),
        HistoryRecord::RunEnd(end),
        HistoryRecord::Sample(sample.clone()),
    ] {
        store.record(rec);
    }
    store.flush();

    let runs = store.runs(&RunQuery::default()).unwrap();
    assert_eq!(runs.len(), 1);
    let r = &runs[0];
    assert_eq!(
        r,
        &RunSummary {
            id: run_id,
            rule: "notify".into(),
            rule_hash: "h1".into(),
            trigger: "web".into(),
            event_id: ev.id,
            queued_ms: t0 + 10,
            started_ms: t0 + 15,
            ended_ms: Some(t0 + 60),
            status: RunStatus::Ok,
            reason: Some("done".into()),
            duration_ms: Some(45),
            queue_ms: 5,
        }
    );
    let detail = store.run(run_id).unwrap().expect("run detail");
    assert_eq!(detail.run, *r);
    assert_eq!(detail.event.as_ref(), Some(&ev));
    assert_eq!(detail.steps, vec![s1, s2, s3]);
    assert_eq!(detail.rule_text.as_deref(), Some("on: [web]\n"));
    assert!(store.run(run_id + 1).unwrap().is_none());

    assert_eq!(store.events(&EventQuery::default()).unwrap(), vec![ev.clone()]);
    let probes =
        store.probes(&EventQuery { trigger: Some("web".into()), ..Default::default() }).unwrap();
    assert_eq!(probes, vec![p2.clone(), p1.clone()]);
    assert_eq!(store.probes(&EventQuery::default()).unwrap(), vec![p2, p1]);
    assert!(
        store
            .probes(&EventQuery { trigger: Some("other".into()), ..Default::default() })
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.samples(None, None).unwrap(), vec![sample]);

    let st = store.status().unwrap();
    assert_eq!((st.runs, st.events, st.probes, st.dropped_records), (1, 1, 2, 0));
    assert_eq!(st.oldest_ms, Some(t0));
    assert!(st.used_bytes > 0 && st.db_bytes >= st.used_bytes);
    assert_eq!(st.max_bytes, 5 << 30);
    assert!(st.path.ends_with("firewhen.db"));
    assert_eq!(st.last_trim_ms, None);

    let stats = store.stats(&StatsQuery::default()).unwrap();
    assert_eq!(stats.len(), 2);
    assert_eq!(
        (stats[0].kind, stats[0].key.as_str(), stats[0].count),
        (StatsKind::Rule, "notify", 1)
    );
    assert_eq!((stats[0].max_ms, stats[0].mean_queue_ms, stats[0].failures), (45, 5, 0));
    assert_eq!(
        (stats[1].kind, stats[1].key.as_str(), stats[1].count),
        (StatsKind::Trigger, "web", 2)
    );
    assert_eq!((stats[1].failures, stats[1].max_ms, stats[1].mean_ms), (1, 50, 45));
}

#[test]
fn run_queries_filter_and_page() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions::default());
    let t0 = now_ms() - 10 * HOUR;
    let mut ids = Vec::new();
    for n in 0..20i64 {
        let id = new_id();
        ids.push(id);
        let rule = if n % 2 == 0 { "even" } else { "odd" };
        let started = t0 + n * HOUR / 2;
        store.record(run_start(id, rule, 0, started, started));
        let status = if n % 5 == 0 { RunStatus::Failed } else { RunStatus::Ok };
        if n < 19 {
            store.record(run_end(id, rule, started + 100, status));
        }
    }
    store.flush();
    let all = store.runs(&RunQuery::default()).unwrap();
    assert_eq!(all.len(), 20);
    assert_eq!(all[0].id, ids[19], "newest first");
    assert_eq!(all[0].status, RunStatus::Running);
    assert_eq!(all[0].ended_ms, None);
    assert_eq!(all[0].duration_ms, None);

    let even = store.runs(&RunQuery { rule: Some("even".into()), ..Default::default() }).unwrap();
    assert_eq!(even.len(), 10);
    assert!(even.iter().all(|r| r.rule == "even"));

    let failed =
        store.runs(&RunQuery { status: Some(RunStatus::Failed), ..Default::default() }).unwrap();
    assert_eq!(
        failed.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![ids[15], ids[10], ids[5], ids[0]]
    );

    let page1 = store.runs(&RunQuery { limit: Some(7), ..Default::default() }).unwrap();
    let page2 = store
        .runs(&RunQuery { limit: Some(7), before_id: Some(page1[6].id), ..Default::default() })
        .unwrap();
    assert_eq!(page1.len(), 7);
    assert_eq!(page2[0].id, ids[12]);

    let window = store
        .runs(&RunQuery {
            since_ms: Some(t0 + 2 * HOUR),
            until_ms: Some(t0 + 4 * HOUR),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        window.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![ids[7], ids[6], ids[5], ids[4]]
    );

    let capped = store.runs(&RunQuery { limit: Some(10_000), ..Default::default() }).unwrap();
    assert_eq!(capped.len(), 20);

    // A run end whose start record was lost still shows up, started when its id was taken.
    let lost = new_id();
    let started = id_time_ms(lost);
    store.record(run_end(lost, "orphan", started + 50, RunStatus::Cancelled));
    store.flush();
    let orphan = store.run(lost).unwrap().unwrap().run;
    assert_eq!(
        (orphan.rule.as_str(), orphan.status, orphan.started_ms, orphan.duration_ms),
        ("orphan", RunStatus::Cancelled, started, Some(50))
    );
    assert_eq!(store.status().unwrap().runs, 21);
}

#[test]
fn batching_throughput_50k_records() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions { queue_capacity: 60_000, ..Default::default() });
    let t0 = now_ms() - HOUR;
    let total = 50_000usize;
    let start = Instant::now();
    let mut n = 0;
    let mut i = 0i64;
    while n < total {
        match n % 5 {
            0 => store.record(probe(&format!("t{}", i % 7), t0 + i, Some(json!(i)), None)),
            1 => store.record(HistoryRecord::Event(event(
                new_id(),
                "tick",
                t0 + i,
                Some(json!(i)),
                None,
            ))),
            2 => store.record(run_start(1_000_000 + i, "r", 0, t0 + i, t0 + i)),
            3 => store.record(run_end(1_000_000 + i - 1, "r", t0 + i + 3, RunStatus::Ok)),
            _ => store.record(HistoryRecord::Step(step(1_000_000 + i - 2, "1", t0 + i, "out"))),
        }
        n += 1;
        i += 1;
    }
    let enqueue = start.elapsed();
    store.flush();
    let elapsed = start.elapsed();
    let st = store.status().unwrap();
    assert_eq!(st.dropped_records, 0);
    assert_eq!(st.probes, 10_000);
    assert_eq!(st.events, 10_000);
    assert_eq!(st.runs, 10_000);
    println!(
        "fw-store: {total} records committed in {elapsed:?} ({:.0} records/s); record() {:.0} ns each",
        total as f64 / elapsed.as_secs_f64(),
        enqueue.as_nanos() as f64 / total as f64
    );
}

#[test]
fn full_queue_drops_and_counts() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions { queue_capacity: 1, ..Default::default() });
    let t0 = now_ms();
    let sent = 20_000u64;
    for i in 0..sent as i64 {
        store.record(probe("p", t0 + i, Some(json!(i)), None));
    }
    store.flush();
    let st = store.status().unwrap();
    assert!(st.dropped_records > 0, "a one-slot queue must overflow");
    assert_eq!(st.probes + st.dropped_records, sent);
}

#[test]
fn flush_does_not_wait_for_the_batch_interval() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        open(&dir, StoreOptions { batch_interval: Duration::from_secs(30), ..Default::default() });
    store.record(probe("p", now_ms(), Some(json!(1)), None));
    let start = Instant::now();
    store.flush();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(store.probes(&EventQuery::default()).unwrap().len(), 1);
}

#[test]
fn stats_percentiles_from_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions::default());
    let hour0 = (now_ms() / HOUR - 3) * HOUR;
    for d in 1..=100i64 {
        let id = new_id();
        let started = hour0 + d * 1000;
        store.record(run_start(id, "build", 0, started - 10, started));
        let status = if d % 10 == 0 { RunStatus::TimedOut } else { RunStatus::Ok };
        store.record(run_end(id, "build", started + d, status));
        store.record(probe("tick", hour0 + HOUR + d, Some(json!(d)), None));
    }
    store.record(probe("tick", hour0 + HOUR + 500, None, None));
    store.flush();

    let rule = |stats: &[Stats]| stats.iter().find(|s| s.kind == StatsKind::Rule).cloned();
    let all = store.stats(&StatsQuery::default()).unwrap();
    let b = rule(&all).unwrap();
    assert_eq!(b.key, "build");
    assert_eq!((b.count, b.failures), (100, 10));
    assert_eq!((b.p50_ms, b.p95_ms, b.max_ms, b.mean_ms, b.mean_queue_ms), (63, 100, 100, 50, 10));
    let t = all.iter().find(|s| s.kind == StatsKind::Trigger).unwrap();
    assert_eq!((t.key.as_str(), t.count, t.failures, t.max_ms), ("tick", 101, 1, 12));
    assert_eq!((t.p50_ms, t.p95_ms, t.mean_queue_ms), (12, 12, 0));

    // Filters select rows; the window works in whole hours.
    let only_rule =
        store.stats(&StatsQuery { rule: Some("build".into()), ..Default::default() }).unwrap();
    assert_eq!(only_rule.len(), 1);
    let only_trigger =
        store.stats(&StatsQuery { trigger: Some("tick".into()), ..Default::default() }).unwrap();
    assert_eq!(only_trigger.len(), 1);
    assert_eq!(only_trigger[0].kind, StatsKind::Trigger);
    let first_hour = store
        .stats(&StatsQuery {
            since_ms: Some(hour0),
            until_ms: Some(hour0 + HOUR - 1),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(first_hour.len(), 1);
    assert_eq!(first_hour[0].kind, StatsKind::Rule);
    let later = store
        .stats(&StatsQuery { since_ms: Some(hour0 + 2 * HOUR), ..Default::default() })
        .unwrap();
    assert!(later.is_empty());
}

#[test]
fn trimming_keeps_newest_per_trigger_and_stays_under_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let cap = 2u64 << 20;
    let store = open(&dir, StoreOptions { max_bytes: cap, batch_rows: 50, ..Default::default() });
    let t0 = now_ms() - 10 * HOUR;
    let triggers = ["a", "b", "c", "d", "e"];
    let blob = "x".repeat(1500);
    let rounds = 600i64;
    let mut last_event = std::collections::HashMap::new();
    store.record(HistoryRecord::Snapshot { hash: "hash-r".into(), text: "rule text".into() });
    for round in 0..rounds {
        let at = t0 + round * 1000;
        for (k, t) in triggers.iter().enumerate() {
            // Trigger "e" ends with a failed probe: its newest probe with a value must survive too.
            let value = if *t == "e" && round == rounds - 1 { None } else { Some(json!(round)) };
            store.record(probe(t, at + k as i64, value, Some(blob.clone())));
            if round % 50 == k as i64 {
                let id = new_id();
                store.record(HistoryRecord::Event(event(id, t, at, Some(json!(round)), None)));
                last_event.insert(*t, id);
            }
        }
        let id = new_id();
        store.record(run_start(id, "r", 0, at, at));
        store.record(HistoryRecord::Step(step(id, "1", at, &blob)));
        store.record(run_end(id, "r", at + 10, RunStatus::Ok));
        store.record(HistoryRecord::Sample(SampleRecord {
            at_ms: at,
            cpu_user_ms: 1,
            cpu_sys_ms: 1,
            rss_bytes: 1,
            db_bytes: 1,
            open_fds: 1,
        }));
        if round % 100 == 99 {
            store.flush();
            let st = store.status().unwrap();
            assert!(st.db_bytes <= cap, "file {} exceeds cap {cap}", st.db_bytes);
        }
    }
    store.flush();
    let st = store.status().unwrap();
    assert!(st.db_bytes <= cap, "file {} exceeds cap {cap}", st.db_bytes);
    assert!(st.last_trim_ms.is_some(), "a trim must have happened");
    assert_eq!(st.dropped_records, 0);
    let file = std::fs::metadata(dir.path().join("data/firewhen.db")).unwrap().len();
    assert!(file <= cap, "file on disk {file} exceeds cap {cap}");

    store.trim_to(cap / 10 * 8).unwrap();
    assert!(store.status().unwrap().used_bytes <= cap / 10 * 8);

    // Rollups survive trimming.
    let stats =
        store.stats(&StatsQuery { since_ms: Some(t0 - HOUR), ..Default::default() }).unwrap();
    let r = stats.iter().find(|s| s.key == "r").unwrap();
    assert_eq!(r.count, rounds as u64);

    // Trim everything that may go: only the newest probe/event per trigger remain.
    store.trim_to(0).unwrap();
    let st = store.status().unwrap();
    assert_eq!((st.runs, st.events), (0, triggers.len() as u64));
    assert_eq!(
        st.probes,
        triggers.len() as u64 + 1,
        "e keeps its newest and its newest valued probe"
    );
    assert!(store.samples(None, None).unwrap().is_empty());
    for t in triggers {
        let q = EventQuery { trigger: Some(t.into()), ..Default::default() };
        let events = store.events(&q).unwrap();
        assert_eq!(events.iter().map(|e| e.id).collect::<Vec<_>>(), vec![last_event[t]]);
        let probes = store.probes(&q).unwrap();
        assert_eq!(
            probes[0].at_ms,
            t0 + (rounds - 1) * 1000 + triggers.iter().position(|x| *x == t).unwrap() as i64
        );
    }
    let e = store.probes(&EventQuery { trigger: Some("e".into()), ..Default::default() }).unwrap();
    assert_eq!(e.len(), 2);
    assert_eq!(e[0].value, None);
    assert_eq!(e[1].value, Some(json!(rounds - 2)));
    let states = store.latest_states().unwrap();
    assert_eq!(states["a"].value, Some(json!(rounds - 1)));
    assert_eq!(states["e"].value, Some(json!(rounds - 2)));

    // Freed pages are reused; vacuum gives them back to the file system.
    let before = std::fs::metadata(dir.path().join("data/firewhen.db")).unwrap().len();
    store.vacuum().unwrap();
    let after = std::fs::metadata(dir.path().join("data/firewhen.db")).unwrap().len();
    assert!(after < before, "vacuum shrinks the file ({before} -> {after})");
}

#[test]
fn trimming_removes_about_what_is_needed_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let cap = 16u64 << 20;
    let store = open(&dir, StoreOptions { max_bytes: cap, ..Default::default() });
    let t0 = now_ms() - HOUR;
    let blob = "o".repeat(8000);
    let run = new_id();
    store.record(run_start(run, "r", 0, t0, t0));
    for n in 0..400 {
        store.record(HistoryRecord::Step(step(run, &format!("s{n:03}"), t0 + n, &blob)));
    }
    store.flush();
    let used = store.status().unwrap().used_bytes;
    assert!(used > 400 * 8000 && used < cap / 10 * 9, "{used}: below the trim mark");

    // Free about 1 MB, a third of the outputs: the oldest go, the newer ones stay.
    let target = used - (1 << 20);
    store.trim_to(target).unwrap();
    assert!(store.status().unwrap().used_bytes <= target);
    let steps = store.run(run).unwrap().unwrap().steps;
    assert_eq!(steps.len(), 400, "only outputs go");
    let kept: Vec<usize> =
        steps.iter().enumerate().filter(|(_, s)| !s.out.is_empty()).map(|(i, _)| i).collect();
    // 1 MB is ~131 outputs; allow for the size estimate and the 1 % (160 KB) least chunk.
    assert!((230..=275).contains(&kept.len()), "{} outputs kept", kept.len());
    assert_eq!(kept, (400 - kept.len()..400).collect::<Vec<_>>(), "the newest are kept");
}

#[test]
fn hitting_the_hard_limit_trims_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let cap = 1u64 << 20;
    let store = open(
        &dir,
        StoreOptions {
            max_bytes: cap,
            batch_rows: 10_000,
            batch_interval: Duration::from_secs(30),
            ..Default::default()
        },
    );
    let t0 = now_ms() - HOUR;
    let blob = "y".repeat(4000);
    let run = new_id();
    store.record(run_start(run, "big", 0, t0, t0));
    for n in 0..150 {
        store.record(HistoryRecord::Step(step(run, &format!("old{n}"), t0 + n, &blob)));
    }
    store.flush();
    assert_eq!(store.status().unwrap().last_trim_ms, None, "still below the high-water mark");
    // Batches commit at a tenth of the cap, the room above the high-water mark; one record
    // bigger than the rest of the room hits the hard limit.
    let huge = "z".repeat(450_000);
    store.record(HistoryRecord::Step(step(run, "new", t0 + 1000, &huge)));
    store.flush();
    let st = store.status().unwrap();
    assert_eq!(st.dropped_records, 0, "the retried batch was written");
    assert!(st.last_trim_ms.is_some());
    assert!(st.db_bytes <= cap);
    let detail = store.run(run).unwrap().unwrap();
    assert_eq!(detail.steps.len(), 151, "steps stay, their outputs went first");
    let (new, old) = detail.steps.split_last().unwrap();
    assert_eq!((new.step.as_str(), new.out.len()), ("new", huge.len()));
    assert!(!new.out_truncated);
    // The trim freed room for the batch (the cap less twice its size), oldest outputs first:
    // the newest old ones are still there.
    let kept = old.iter().filter(|s| !s.out.is_empty()).count();
    assert!((1..150).contains(&kept), "{kept} old outputs kept");
    assert!(old[150 - kept..].iter().all(|s| s.out == blob), "the newest are kept");
}

#[test]
fn a_batch_over_the_cap_keeps_what_fits() {
    let dir = tempfile::tempdir().unwrap();
    let cap = 1u64 << 20;
    let store = open(
        &dir,
        StoreOptions {
            max_bytes: cap,
            batch_rows: 10_000,
            batch_interval: Duration::from_secs(30),
            ..Default::default()
        },
    );
    let t0 = now_ms();
    let ev = event(new_id(), "tick", t0, Some(json!(1)), None);
    let run = new_id();
    store.record(HistoryRecord::Event(ev.clone()));
    store.record(run_start(run, "big", ev.id, t0, t0));
    store.record(run_end(run, "big", t0 + 7, RunStatus::Ok));
    // Bigger than the whole cap: nothing can make room for it, so its output is cut to fit.
    store.record(HistoryRecord::Step(step(run, "1", t0 + 1, &"w".repeat(2 << 20))));
    store.flush();
    let st = store.status().unwrap();
    assert_eq!(st.dropped_records, 0, "{st:?}");
    assert!(st.db_bytes <= cap);
    let detail = store.run(run).unwrap().unwrap();
    assert_eq!((detail.run.status, detail.event.as_ref()), (RunStatus::Ok, Some(&ev)));
    let s = &detail.steps[0];
    assert!(s.out_truncated && !s.out.is_empty() && s.out.len() < cap as usize, "{}", s.out.len());
    let stats = store.stats(&StatsQuery::default()).unwrap();
    assert_eq!(stats.iter().find(|s| s.key == "big").map(|s| s.count), Some(1));
}

#[test]
fn queued_bytes_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    // A budget smaller than any record: a record is queued only while the queue is empty.
    let store = open(&dir, StoreOptions { queue_max_bytes: 1, ..Default::default() });
    let t0 = now_ms();
    let run = new_id();
    store.record(run_start(run, "r", 0, t0, t0));
    store.flush();
    let blob = "q".repeat(30_000);
    let sent = 2000u64;
    for n in 0..sent {
        store.record(HistoryRecord::Step(step(run, &n.to_string(), t0, &blob)));
    }
    store.flush();
    let st = store.status().unwrap();
    let stored = store.run(run).unwrap().unwrap().steps.len() as u64;
    assert!(st.dropped_records > 0, "records over the byte budget must be dropped");
    assert_eq!(stored + st.dropped_records, sent);
    // One record always goes into an empty queue, however big.
    store.record(HistoryRecord::Step(step(run, "huge", t0, &"h".repeat(500_000))));
    store.flush();
    assert_eq!(store.status().unwrap().dropped_records, st.dropped_records);
}

#[test]
fn since_queries_follow_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions::default());
    let t0 = now_ms() - 10 * HOUR;
    // Ids as new_id makes them: taken at the record's time.
    for n in 0..10i64 {
        let at = t0 + n * HOUR;
        let id = min_id_at(at) + n;
        store.record(run_start(id, if n % 2 == 0 { "even" } else { "odd" }, id, at, at));
        store.record(run_end(id, if n % 2 == 0 { "even" } else { "odd" }, at + 5, RunStatus::Ok));
        store.record(HistoryRecord::Event(event(id, "tick", at, Some(json!(n)), None)));
        store.record(probe(&format!("p{}", n % 3), at, Some(json!(n)), None));
    }
    store.flush();
    let since = Some(t0 + 6 * HOUR);
    let runs = store.runs(&RunQuery { since_ms: since, ..Default::default() }).unwrap();
    assert_eq!(
        runs.iter().map(|r| r.started_ms).collect::<Vec<_>>(),
        [9, 8, 7, 6].map(|n| t0 + n * HOUR)
    );
    let even =
        store.runs(&RunQuery { since_ms: since, rule: Some("even".into()), ..Default::default() });
    assert_eq!(
        even.unwrap().iter().map(|r| r.started_ms).collect::<Vec<_>>(),
        [t0 + 8 * HOUR, t0 + 6 * HOUR]
    );
    let events = store.events(&EventQuery { since_ms: since, ..Default::default() }).unwrap();
    assert_eq!(
        events.iter().map(|e| e.at_ms).collect::<Vec<_>>(),
        [9, 8, 7, 6].map(|n| t0 + n * HOUR)
    );
    let probes = store.probes(&EventQuery { since_ms: since, ..Default::default() }).unwrap();
    assert_eq!(
        probes.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
        [9, 8, 7, 6].map(|n| t0 + n * HOUR)
    );
    assert_eq!(
        store
            .probes(&EventQuery { since_ms: since, limit: Some(2), ..Default::default() })
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn stream_events_keep_their_json() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions::default());
    // A JSON line of about 40 KB: stored once, it stays under the 64 KB data cap.
    let items: Vec<Value> = (0..2000).map(|i| json!({"i": i, "s": "abcdef"})).collect();
    let line = json!({"items": items}).to_string();
    assert!(line.len() > 30_000 && line.len() < 60_000, "{}", line.len());
    let mut ev = event(new_id(), "s", now_ms(), None, None);
    ev.kind = WakeKind::Stream;
    ev.data = json!({"line": line, "json": fw_core::event::line_json(&line), "count": 3});
    let mut plain = event(new_id(), "s", now_ms(), None, None);
    plain.kind = WakeKind::Stream;
    plain.data = json!({"line": "not json"});
    store.record(HistoryRecord::Event(ev.clone()));
    store.record(HistoryRecord::Event(plain.clone()));
    store.flush();
    let got = store.events(&EventQuery::default()).unwrap();
    assert_eq!(got, vec![plain, ev]);
}

#[test]
fn latest_states_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = now_ms() - HOUR;
    {
        let store = open(&dir, StoreOptions::default());
        // a: fired 1 -> 2, later probes still see 2.
        store.record(HistoryRecord::Event(event(
            new_id(),
            "a",
            t0 + 100,
            Some(json!(2)),
            Some(json!(1)),
        )));
        store.record(probe("a", t0 + 200, Some(json!(2)), None));
        // b: never fired, baseline probes only.
        store.record(probe("b", t0 + 100, Some(json!("x")), None));
        store.record(probe("b", t0 + 300, Some(json!("x")), None));
        // c: fired 1, then probes saw 3 (not fired yet, e.g. settling).
        store.record(HistoryRecord::Event(event(new_id(), "c", t0 + 100, Some(json!(1)), None)));
        store.record(probe("c", t0 + 200, Some(json!(3)), None));
        store.record(probe("c", t0 + 300, Some(json!(3)), None));
        // d: event-only trigger.
        store.record(HistoryRecord::Event(event(new_id(), "d", t0 + 50, None, None)));
        store.record(HistoryRecord::Event(event(
            new_id(),
            "d",
            t0 + 400,
            Some(json!({"k": 1})),
            None,
        )));
        // e: newest probe failed; the newest probe with a value counts.
        store.record(probe("e", t0 + 100, Some(json!(true)), None));
        store.record(probe("e", t0 + 200, None, None));
        // f: probe older than the newest event changes nothing.
        store.record(probe("f", t0 + 100, Some(json!(9)), None));
        store.record(HistoryRecord::Event(event(
            new_id(),
            "f",
            t0 + 200,
            Some(json!(10)),
            Some(json!(9)),
        )));
        store.shutdown();
        // Idempotent; queries after shutdown fail, records are counted as dropped.
        store.shutdown();
        assert!(store.runs(&RunQuery::default()).is_err());
        store.record(probe("z", t0, Some(json!(0)), None));
        store.flush();
        assert!(store.trim_to(0).is_err());
    }
    let store = open(&dir, StoreOptions::default());
    let states = store.latest_states().unwrap();
    assert_eq!(states.len(), 6);
    let s = &states["a"];
    assert_eq!(
        (s.value.clone(), s.prev.clone(), s.at_ms, s.fired_ms),
        (Some(json!(2)), Some(json!(1)), t0 + 100, Some(t0 + 100))
    );
    let s = &states["b"];
    assert_eq!(
        (s.value.clone(), s.prev.clone(), s.at_ms, s.fired_ms),
        (Some(json!("x")), None, t0 + 100, None)
    );
    let s = &states["c"];
    assert_eq!(
        (s.value.clone(), s.prev.clone(), s.at_ms, s.fired_ms),
        (Some(json!(3)), Some(json!(1)), t0 + 200, Some(t0 + 100))
    );
    let s = &states["d"];
    assert_eq!(
        (s.value.clone(), s.at_ms, s.fired_ms),
        (Some(json!({"k": 1})), t0 + 400, Some(t0 + 400))
    );
    let s = &states["e"];
    assert_eq!((s.value.clone(), s.at_ms, s.fired_ms), (Some(json!(true)), t0 + 100, None));
    let s = &states["f"];
    assert_eq!(
        (s.value.clone(), s.prev.clone(), s.at_ms),
        (Some(json!(10)), Some(json!(9)), t0 + 200)
    );
    let st = store.status().unwrap();
    assert_eq!((st.events, st.probes), (5, 8), "counters persist across reopen");
}

#[test]
fn config_cache_get_put_retain() {
    let dir = tempfile::tempdir().unwrap();
    let entry = |path: &str, hash: &str| CacheEntry {
        path: path.into(),
        mtime_ms: 1_700_000_000_123,
        size: 321,
        hash: hash.into(),
        parsed: json!({"every": "2m", "probe": {"exec": ["true"]}}),
        valid: true,
    };
    {
        let store = open(&dir, StoreOptions::default());
        assert_eq!(store.get("triggers/a.yaml"), None);
        store.put(entry("triggers/a.yaml", "h1"));
        store.put(entry("rules/b.yaml", "h2"));
        assert_eq!(store.get("triggers/a.yaml"), Some(entry("triggers/a.yaml", "h1")));
        let updated = CacheEntry { valid: false, size: 9, ..entry("triggers/a.yaml", "h3") };
        store.put(updated.clone());
        assert_eq!(store.get("triggers/a.yaml"), Some(updated));
        store.retain(&["rules/b.yaml".to_string()]);
        assert_eq!(store.get("triggers/a.yaml"), None);
    }
    let store = open(&dir, StoreOptions::default());
    assert_eq!(store.get("rules/b.yaml"), Some(entry("rules/b.yaml", "h2")));
    store.retain(&[]);
    assert_eq!(store.get("rules/b.yaml"), None);
}

#[test]
fn reads_run_while_the_writer_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, StoreOptions { queue_capacity: 100_000, ..Default::default() });
    let t0 = now_ms();
    let writer = {
        let store = store.clone();
        std::thread::spawn(move || {
            for i in 0..20_000i64 {
                store.record(probe("w", t0 + i, Some(json!(i)), None));
            }
            store.flush();
        })
    };
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    store.probes(&EventQuery { limit: Some(5), ..Default::default() }).unwrap();
                    store.status().unwrap();
                }
            })
        })
        .collect();
    for r in readers {
        r.join().unwrap();
    }
    writer.join().unwrap();
    assert_eq!(store.status().unwrap().probes, 20_000);
}
