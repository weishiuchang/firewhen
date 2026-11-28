//! Read queries (run on the read-only connections).

use crate::rollup::{HOUR_MS, bucket_sums, percentile};
use crate::schema::BUCKETS;
use fw_core::event::{WakeKind, line_json};
use fw_core::history::*;
use fw_core::state::TriggerState;
use fw_core::util::{min_id_at, now_ms};
use rusqlite::types::{Type, Value as Sql};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

const RUNS_LIMIT: (u32, u32) = (50, 500);
const EVENTS_LIMIT: (u32, u32) = (50, 500);
const SAMPLES_LIMIT: (u32, u32) = (10_000, 100_000);

fn limit(given: Option<u32>, (default, max): (u32, u32)) -> i64 {
    given.unwrap_or(default).min(max) as i64
}

fn bad_value(idx: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(StoreError(msg)))
}

fn json_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<Value> {
    let text: String = row.get(idx)?;
    serde_json::from_str(&text).map_err(|e| bad_value(idx, format!("invalid JSON: {e}")))
}

fn opt_json_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<Value>> {
    match row.get::<_, Option<String>>(idx)? {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| bad_value(idx, format!("invalid JSON: {e}"))),
    }
}

fn u64_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, i64>(idx)?.max(0) as u64)
}

fn kind_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<WakeKind> {
    let s: String = row.get(idx)?;
    WakeKind::parse(&s).ok_or_else(|| bad_value(idx, format!("unknown event kind `{s}`")))
}

fn status_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<RunStatus> {
    let s: String = row.get(idx)?;
    RunStatus::parse(&s).ok_or_else(|| bad_value(idx, format!("unknown run status `{s}`")))
}

/// Distinct trigger names of `probes` or `events`, via index skip-scan (O(k log n)).
pub(crate) fn distinct_triggers(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let sql = format!(
        "WITH RECURSIVE t(name) AS (
           SELECT (SELECT min(trigger_name) FROM {table})
           UNION ALL
           SELECT (SELECT min(trigger_name) FROM {table} WHERE trigger_name > t.name)
           FROM t WHERE t.name IS NOT NULL
         )
         SELECT name FROM t WHERE name IS NOT NULL"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    rows.collect()
}

const RUN_COLS: &str =
    "id, rule, rule_hash, trigger_name, event_id, queued_ms, started_ms, ended_ms, status, reason";

fn run_row(row: &Row<'_>) -> rusqlite::Result<RunSummary> {
    let queued_ms: i64 = row.get(5)?;
    let started_ms: i64 = row.get(6)?;
    let ended_ms: Option<i64> = row.get(7)?;
    Ok(RunSummary {
        id: row.get(0)?,
        rule: row.get(1)?,
        rule_hash: row.get(2)?,
        trigger: row.get(3)?,
        event_id: row.get(4)?,
        queued_ms,
        started_ms,
        ended_ms,
        status: status_col(row, 8)?,
        reason: row.get(9)?,
        duration_ms: ended_ms.map(|e| (e - started_ms).max(0) as u64),
        queue_ms: (started_ms - queued_ms).max(0) as u64,
    })
}

/// Slack for the id bound of `since` queries: a record's id is taken just after its time, so
/// only a backward clock step between the two readings can make its id smaller.
const ID_SLACK_MS: i64 = 1000;

/// The id bound that turns `since_ms` on runs and events into a range of the id index (ids are
/// time-based, `fw_core::util::new_id`). `until` gets none: after the clock steps back, ids run
/// ahead of time.
fn min_id(since_ms: i64) -> i64 {
    min_id_at(since_ms.saturating_sub(ID_SLACK_MS))
}

/// Newest first. `since_ms`/`until_ms` filter on the start time (`since ≤ started < until`).
pub(crate) fn runs(conn: &Connection, q: &RunQuery) -> rusqlite::Result<Vec<RunSummary>> {
    let (sql, args) = runs_sql(q);
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), run_row)?;
    rows.collect()
}

fn runs_sql(q: &RunQuery) -> (String, Vec<Sql>) {
    let mut sql = format!("SELECT {RUN_COLS} FROM runs WHERE 1 = 1");
    let mut args: Vec<Sql> = Vec::new();
    if let Some(rule) = &q.rule {
        sql.push_str(" AND rule = ?");
        args.push(Sql::Text(rule.clone()));
    }
    if let Some(status) = q.status {
        sql.push_str(" AND status = ?");
        args.push(Sql::Text(status.as_str().into()));
    }
    if let Some(since) = q.since_ms {
        sql.push_str(" AND id >= ? AND started_ms >= ?");
        args.extend([Sql::Integer(min_id(since)), Sql::Integer(since)]);
    }
    if let Some(until) = q.until_ms {
        sql.push_str(" AND started_ms < ?");
        args.push(Sql::Integer(until));
    }
    if let Some(before) = q.before_id {
        sql.push_str(" AND id < ?");
        args.push(Sql::Integer(before));
    }
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    args.push(Sql::Integer(limit(q.limit, RUNS_LIMIT)));
    (sql, args)
}

pub(crate) fn run(conn: &Connection, id: i64) -> rusqlite::Result<Option<RunDetail>> {
    let Some(run) = conn
        .prepare_cached(&format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1"))?
        .query_row([id], run_row)
        .optional()?
    else {
        return Ok(None);
    };
    let event = conn
        .prepare_cached(&format!("SELECT {EVENT_COLS} FROM events WHERE id = ?1"))?
        .query_row([run.event_id], event_row)
        .optional()?;
    let mut stmt = conn.prepare_cached(
        "SELECT s.run_id, s.step, s.attempt, s.kind, s.started_ms, s.duration_ms, s.wait_ms, s.ok,
                s.skipped, s.exit, s.status, s.error, o.out, o.err, s.out_truncated, s.err_truncated
         FROM steps s LEFT JOIN outputs o ON o.step_id = s.id
         WHERE s.run_id = ?1 ORDER BY s.started_ms, s.id",
    )?;
    let steps = stmt
        .query_map([id], |r| {
            Ok(StepRecord {
                run_id: r.get(0)?,
                step: r.get(1)?,
                attempt: r.get(2)?,
                kind: r.get(3)?,
                started_ms: r.get(4)?,
                duration_ms: u64_col(r, 5)?,
                wait_ms: u64_col(r, 6)?,
                ok: r.get(7)?,
                skipped: r.get(8)?,
                exit: r.get(9)?,
                status: r.get(10)?,
                error: r.get(11)?,
                out: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
                err: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
                out_truncated: r.get(14)?,
                err_truncated: r.get(15)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let rule_text = conn
        .prepare_cached("SELECT text FROM snapshots WHERE hash = ?1")?
        .query_row([&run.rule_hash], |r| r.get(0))
        .optional()?;
    Ok(Some(RunDetail { run, event, steps, rule_text }))
}

const EVENT_COLS: &str = "id, trigger_name, at_ms, kind, value, prev, data";

fn event_row(row: &Row<'_>) -> rusqlite::Result<EventRecord> {
    let kind = kind_col(row, 3)?;
    let mut data = json_col(row, 6)?;
    if kind == WakeKind::Stream {
        add_line_json(&mut data);
    }
    Ok(EventRecord {
        id: row.get(0)?,
        trigger: row.get(1)?,
        at_ms: row.get(2)?,
        kind,
        value: opt_json_col(row, 4)?,
        prev: opt_json_col(row, 5)?,
        data,
    })
}

/// Stream event data is stored without its `json`, which is the line parsed: put it back.
fn add_line_json(data: &mut Value) {
    let Value::Object(m) = data else { return };
    if m.contains_key("json") {
        return;
    }
    if let Some(json) = m.get("line").and_then(Value::as_str).and_then(line_json) {
        m.insert("json".into(), json);
    }
}

const EVENTS_OF_TRIGGER: &str =
    "WHERE trigger_name = ?1 AND at_ms >= ?2 ORDER BY at_ms DESC, id DESC LIMIT ?3";
const EVENTS_SINCE: &str = "WHERE id >= ?1 AND at_ms >= ?2 ORDER BY id DESC LIMIT ?3";

/// Newest first.
pub(crate) fn events(conn: &Connection, q: &EventQuery) -> rusqlite::Result<Vec<EventRecord>> {
    let since = q.since_ms.unwrap_or(i64::MIN);
    let n = limit(q.limit, EVENTS_LIMIT);
    match &q.trigger {
        Some(t) => conn
            .prepare_cached(&format!("SELECT {EVENT_COLS} FROM events {EVENTS_OF_TRIGGER}"))?
            .query_map(params![t, since, n], event_row)?
            .collect(),
        None => conn
            .prepare_cached(&format!("SELECT {EVENT_COLS} FROM events {EVENTS_SINCE}"))?
            .query_map(params![min_id(since), since, n], event_row)?
            .collect(),
    }
}

const PROBE_COLS: &str = "trigger_name, at_ms, duration_ms, ok, value, changed, error, output";
const PROBES_OF_TRIGGER: &str =
    "WHERE trigger_name = ?1 AND at_ms >= ?2 ORDER BY at_ms DESC, id DESC LIMIT ?3";
const PROBES_SINCE: &str = "WHERE at_ms >= ?1 ORDER BY at_ms DESC, id DESC LIMIT ?2";

fn probe_row(row: &Row<'_>) -> rusqlite::Result<ProbeRecord> {
    Ok(ProbeRecord {
        trigger: row.get(0)?,
        at_ms: row.get(1)?,
        duration_ms: u64_col(row, 2)?,
        ok: row.get(3)?,
        value: opt_json_col(row, 4)?,
        changed: row.get(5)?,
        error: row.get(6)?,
        output: row.get(7)?,
    })
}

/// Newest first.
pub(crate) fn probes(conn: &Connection, q: &EventQuery) -> rusqlite::Result<Vec<ProbeRecord>> {
    let since = q.since_ms.unwrap_or(i64::MIN);
    let n = limit(q.limit, EVENTS_LIMIT);
    match &q.trigger {
        Some(t) => conn
            .prepare_cached(&format!("SELECT {PROBE_COLS} FROM probes {PROBES_OF_TRIGGER}"))?
            .query_map(params![t, since, n], probe_row)?
            .collect(),
        None => conn
            .prepare_cached(&format!("SELECT {PROBE_COLS} FROM probes {PROBES_SINCE}"))?
            .query_map(params![since, n], probe_row)?
            .collect(),
    }
}

/// Per rule and per trigger over whole hours from `since` to `until` (default: the last 24 h).
/// With `rule` and/or `trigger` set, only those rows.
pub(crate) fn stats(conn: &Connection, q: &StatsQuery) -> rusqlite::Result<Vec<Stats>> {
    let until = q.until_ms.unwrap_or_else(now_ms);
    let since = q.since_ms.unwrap_or(until - 24 * HOUR_MS);
    let mut sql = format!(
        "SELECT kind, key, sum(count), sum(failures), sum(total_ms), max(max_ms), sum(queue_ms){}
         FROM rollups WHERE hour >= ?1 AND hour <= ?2",
        bucket_sums()
    );
    let filtered = q.rule.is_some() || q.trigger.is_some();
    if filtered {
        sql.push_str(" AND ((kind = 'rule' AND key = ?3) OR (kind = 'trigger' AND key = ?4))");
    }
    sql.push_str(" GROUP BY kind, key ORDER BY kind, key");
    let mut args =
        vec![Sql::Integer(since.div_euclid(HOUR_MS)), Sql::Integer(until.div_euclid(HOUR_MS))];
    if filtered {
        let text = |s: &Option<String>| s.clone().map(Sql::Text).unwrap_or(Sql::Null);
        args.push(text(&q.rule));
        args.push(text(&q.trigger));
    }
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| {
        let kind: String = r.get(0)?;
        let count = u64_col(r, 2)?;
        let total = u64_col(r, 4)?;
        let max_ms = u64_col(r, 5)?;
        let queue = u64_col(r, 6)?;
        let mut buckets = [0u64; BUCKETS];
        for (i, b) in buckets.iter_mut().enumerate() {
            *b = u64_col(r, 7 + i)?;
        }
        let mean = |sum: u64| sum.checked_div(count).unwrap_or(0);
        Ok(Stats {
            kind: if kind == "rule" { StatsKind::Rule } else { StatsKind::Trigger },
            key: r.get(1)?,
            count,
            failures: u64_col(r, 3)?,
            p50_ms: percentile(&buckets, 0.50, max_ms),
            p95_ms: percentile(&buckets, 0.95, max_ms),
            max_ms,
            mean_ms: mean(total),
            mean_queue_ms: mean(queue),
        })
    })?;
    rows.collect()
}

/// The newest `limit` samples at or after `since_ms`, oldest first (chart order).
pub(crate) fn samples(
    conn: &Connection,
    since_ms: Option<i64>,
    n: Option<u32>,
) -> rusqlite::Result<Vec<SampleRecord>> {
    conn.prepare_cached(
        "SELECT at_ms, cpu_user_ms, cpu_sys_ms, rss_bytes, db_bytes, open_fds FROM
           (SELECT * FROM samples WHERE at_ms >= ?1 ORDER BY at_ms DESC, id DESC LIMIT ?2)
         ORDER BY at_ms, id",
    )?
    .query_map(params![since_ms.unwrap_or(i64::MIN), limit(n, SAMPLES_LIMIT)], |r| {
        Ok(SampleRecord {
            at_ms: r.get(0)?,
            cpu_user_ms: u64_col(r, 1)?,
            cpu_sys_ms: u64_col(r, 2)?,
            rss_bytes: u64_col(r, 3)?,
            db_bytes: u64_col(r, 4)?,
            open_fds: u64_col(r, 5)?,
        })
    })?
    .collect()
}

/// `(db_bytes, used_bytes, oldest_ms)`.
pub(crate) fn space(
    conn: &Connection,
    page_size: u64,
) -> rusqlite::Result<(u64, u64, Option<i64>)> {
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let mut oldest: Option<i64> = None;
    for sql in [
        "SELECT queued_ms FROM runs ORDER BY id LIMIT 1",
        "SELECT at_ms FROM events ORDER BY id LIMIT 1",
        "SELECT at_ms FROM probes ORDER BY id LIMIT 1",
        "SELECT started_ms FROM steps ORDER BY id LIMIT 1",
        "SELECT at_ms FROM samples ORDER BY id LIMIT 1",
    ] {
        let t: Option<i64> = conn.prepare_cached(sql)?.query_row([], |r| r.get(0)).optional()?;
        oldest = match (oldest, t) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    Ok((pages.max(0) as u64 * page_size, (pages - free).max(0) as u64 * page_size, oldest))
}

/// Per trigger: value, prev and time from its newest event; a newer probe with a different value
/// overrides them (SPEC.md §9.3).
pub(crate) fn latest_states(conn: &Connection) -> rusqlite::Result<HashMap<String, TriggerState>> {
    let names: BTreeSet<String> = distinct_triggers(conn, "events")?
        .into_iter()
        .chain(distinct_triggers(conn, "probes")?)
        .collect();
    let mut newest_event = conn.prepare_cached(
        "SELECT at_ms, value, prev FROM events WHERE trigger_name = ?1
         ORDER BY at_ms DESC, id DESC LIMIT 1",
    )?;
    let mut newest_probe = conn.prepare_cached(
        "SELECT at_ms, value FROM probes WHERE trigger_name = ?1 AND value IS NOT NULL
         ORDER BY at_ms DESC, id DESC LIMIT 1",
    )?;
    let mut first_probe_after = conn.prepare_cached(
        "SELECT at_ms, value FROM probes WHERE trigger_name = ?1 AND at_ms > ?2 AND value IS NOT NULL
         ORDER BY at_ms, id LIMIT 1",
    )?;
    let mut out = HashMap::with_capacity(names.len());
    for name in names {
        let mut st = TriggerState::default();
        let event: Option<(i64, Option<Value>, Option<Value>)> = newest_event
            .query_row([&name], |r| Ok((r.get(0)?, opt_json_col(r, 1)?, opt_json_col(r, 2)?)))
            .optional()?;
        if let Some((at, value, prev)) = event {
            st = TriggerState { value, prev, at_ms: at, fired_ms: Some(at) };
        }
        let probe: Option<(i64, Value)> =
            newest_probe.query_row([&name], |r| Ok((r.get(0)?, json_col(r, 1)?))).optional()?;
        if let Some((at, value)) = probe {
            let newer = st.fired_ms.is_none_or(|fired| at > fired);
            if newer && st.value.as_ref() != Some(&value) {
                // The value has held since the first probe after the event when that probe already
                // saw it; otherwise the newest probe's time is the best known.
                let after = st.fired_ms.unwrap_or(i64::MIN);
                let first: Option<(i64, Value)> = first_probe_after
                    .query_row(params![&name, after], |r| Ok((r.get(0)?, json_col(r, 1)?)))
                    .optional()?;
                let since = match first {
                    Some((first_at, first_value)) if first_value == value => first_at,
                    _ => at,
                };
                st.prev = st.value.take();
                st.value = Some(value);
                st.at_ms = since;
            }
        }
        out.insert(name, st);
    }
    Ok(out)
}

pub(crate) fn cache_get(conn: &Connection, path: &str) -> rusqlite::Result<Option<CacheEntry>> {
    conn.prepare_cached(
        "SELECT mtime_ms, size, hash, parsed, valid FROM config_cache WHERE path = ?1",
    )?
    .query_row([path], |r| {
        Ok(CacheEntry {
            path: path.to_string(),
            mtime_ms: r.get(0)?,
            size: u64_col(r, 1)?,
            hash: r.get(2)?,
            parsed: json_col(r, 3)?,
            valid: r.get(4)?,
        })
    })
    .optional()
}

#[cfg(test)]
mod tests {
    use crate::schema;
    use fw_core::history::{RunQuery, RunStatus};

    fn plan(conn: &rusqlite::Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
        let rows =
            stmt.query_map(rusqlite::params_from_iter(nulls), |r| r.get::<_, String>(3)).unwrap();
        rows.map(|r| r.unwrap()).collect::<Vec<_>>().join("; ")
    }

    #[test]
    fn queries_use_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let conn = schema::open_writer(&dir.path().join("t.db"), 1 << 30).unwrap().conn;
        let runs = |q: RunQuery| super::runs_sql(&q).0;
        let (rule, status) = (Some("r".to_string()), Some(RunStatus::Failed));
        let cases = [
            (runs(RunQuery { rule: rule.clone(), ..Default::default() }), "runs_rule_id (rule=?)"),
            (runs(RunQuery { status, before_id: Some(9), ..Default::default() }), "runs_status_id (status=? AND id<?)"),
            (runs(RunQuery { before_id: Some(9), ..Default::default() }), "INTEGER PRIMARY KEY (rowid<?)"),
            // `since` is a range of the id index, also with a filter.
            (runs(RunQuery { since_ms: Some(5), until_ms: Some(9), ..Default::default() }), "INTEGER PRIMARY KEY (rowid>?)"),
            (runs(RunQuery { rule, since_ms: Some(5), ..Default::default() }), "runs_rule_id (rule=? AND id>?)"),
            (runs(RunQuery { status, since_ms: Some(5), ..Default::default() }), "runs_status_id (status=? AND id>?)"),
            (format!("SELECT {} FROM events {}", super::EVENT_COLS, super::EVENTS_OF_TRIGGER), "events_trigger_at (trigger_name=? AND at_ms>?)"),
            (format!("SELECT {} FROM events {}", super::EVENT_COLS, super::EVENTS_SINCE), "INTEGER PRIMARY KEY (rowid>?)"),
            (format!("SELECT {} FROM probes {}", super::PROBE_COLS, super::PROBES_OF_TRIGGER), "probes_trigger_at (trigger_name=? AND at_ms>?)"),
            (format!("SELECT {} FROM probes {}", super::PROBE_COLS, super::PROBES_SINCE), "probes_at (at_ms>?)"),
            ("SELECT s.id FROM steps s LEFT JOIN outputs o ON o.step_id = s.id WHERE s.run_id = ?1 ORDER BY s.started_ms, s.id".into(), "steps_run"),
            ("SELECT * FROM samples WHERE at_ms >= ?1 ORDER BY at_ms DESC, id DESC LIMIT 10".into(), "samples_at"),
            ("SELECT min(trigger_name) FROM probes WHERE trigger_name > ?1".into(), "probes_trigger_at"),
            ("SELECT kind, key, sum(count) FROM rollups WHERE hour >= ?1 AND hour <= ?2 GROUP BY kind, key".into(), "rollups"),
        ];
        for (sql, want) in cases {
            let p = plan(&conn, &sql);
            assert!(p.contains(want), "{sql}\n  plan: {p}");
            // Sorting is fine only for one run's steps and for grouped rollups (small sets).
            let small = sql.contains("GROUP BY") || sql.contains("FROM steps");
            assert!(small || !p.contains("TEMP B-TREE"), "{sql}\n  plan: {p}");
        }
    }
}
