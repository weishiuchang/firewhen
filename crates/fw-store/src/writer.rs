//! The single writer thread: batched history writes, rollups, config cache writes and trimming
//! (SPEC.md §9.2, §9.4).

use crate::query::distinct_triggers;
use crate::rollup::{RollKind, RollupAcc};
use crate::{Shared, db_err, schema};
use fw_core::event::WakeKind;
use fw_core::history::{CacheEntry, EventRecord, HistoryRecord, StepRecord, StoreError};
use fw_core::util::{id_time_ms, json_len, now_ms, truncated_json};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, params};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

/// Messages to the writer. Records are boxed so the preallocated queue slots stay small.
pub(crate) enum Msg {
    /// A record and its [`record_bytes`], counted in `Shared::queued_bytes` until taken.
    Record {
        rec: Box<HistoryRecord>,
        bytes: usize,
    },
    Flush(SyncSender<()>),
    Trim(u64, SyncSender<Result<(), StoreError>>),
    Vacuum(SyncSender<Result<(), StoreError>>),
    CachePut(Box<CacheEntry>, SyncSender<()>),
    CacheRetain(Vec<String>, SyncSender<()>),
    Shutdown,
}

/// Most rows one trim transaction deletes (SPEC.md §9.4 "small batches"). A chunk takes the
/// oldest rows that together hold about the bytes still to free, and at least
/// `1 / TRIM_MIN_PART` of the cap, so a small cap doesn't lose every step output at once and
/// the last few kilobytes don't take a transaction per row.
const TRIM_CHUNK: i64 = 1000;
const TRIM_MIN_PART: u64 = 100;
/// Estimated bytes of a row besides its text: integers, the record header and index entries.
const ROW_BYTES: i64 = 64;

/// Largest stored event `data` (SPEC.md §9.1).
const EVENT_DATA_MAX: usize = 64 * 1024;

/// A batch commits once its records' [`record_bytes`] pass this or a tenth of the cap (the room
/// between the 90 % trim mark and the hard limit), whichever is less.
const BATCH_BYTES: u64 = 8 << 20;

/// Trim order (SPEC.md §9.4): step outputs first, then probes, steps, runs, events, samples.
#[derive(Clone, Copy, Debug)]
enum Phase {
    Outputs,
    Probes,
    Steps,
    Runs,
    Events,
    Samples,
}

const PHASES: [Phase; 6] =
    [Phase::Outputs, Phase::Probes, Phase::Steps, Phase::Runs, Phase::Events, Phase::Samples];

impl Phase {
    /// The phase's table, its id column, and the bytes of a row's text columns.
    fn table(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Phase::Outputs => ("outputs", "step_id", "octet_length(out) + octet_length(err)"),
            Phase::Probes => (
                "probes",
                "id",
                "octet_length(trigger_name) + ifnull(octet_length(value), 0)
                 + ifnull(octet_length(error), 0) + ifnull(octet_length(output), 0)",
            ),
            Phase::Steps => (
                "steps",
                "id",
                "octet_length(step) + octet_length(kind) + ifnull(octet_length(error), 0)",
            ),
            Phase::Runs => (
                "runs",
                "id",
                "octet_length(rule) + octet_length(rule_hash) + octet_length(trigger_name)
                 + octet_length(status) + ifnull(octet_length(reason), 0)",
            ),
            Phase::Events => (
                "events",
                "id",
                "octet_length(trigger_name) + octet_length(kind) + ifnull(octet_length(value), 0)
                 + ifnull(octet_length(prev), 0) + octet_length(data)",
            ),
            Phase::Samples => ("samples", "id", "0"),
        }
    }
}

/// A trim in progress. It runs one chunk at a time, between batches, so writes keep flowing.
struct TrimJob {
    target: u64,
    phase: usize,
    deleted: u64,
    /// Rule hashes of deleted runs: their snapshots go once no remaining run refers to them.
    run_hashes: HashSet<String>,
}

/// Row-count changes, applied to the `meta` counters in the same transaction and to the
/// in-memory mirrors after commit.
#[derive(Default)]
struct Deltas {
    runs: i64,
    events: i64,
    probes: i64,
}

impl Deltas {
    fn write(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let mut stmt = tx.prepare_cached("UPDATE meta SET value = value + ?2 WHERE key = ?1")?;
        for (key, d) in [("runs", self.runs), ("events", self.events), ("probes", self.probes)] {
            if d != 0 {
                stmt.execute(params![key, d])?;
            }
        }
        Ok(())
    }

    fn apply(&self, shared: &Shared) {
        for (counter, d) in [
            (&shared.runs, self.runs),
            (&shared.events, self.events),
            (&shared.probes, self.probes),
        ] {
            if d > 0 {
                counter.fetch_add(d as u64, Ordering::Relaxed);
            } else if d < 0 {
                let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                    Some(c.saturating_sub(d.unsigned_abs()))
                });
            }
        }
    }
}

pub(crate) struct Writer {
    conn: Connection,
    rx: Receiver<Msg>,
    shared: Arc<Shared>,
    batch_rows: usize,
    batch_interval: Duration,
    batch: Vec<HistoryRecord>,
    /// [`record_bytes`] of `batch`.
    batch_bytes: u64,
    deadline: Instant,
    max_pages: i64,
    trim: Option<TrimJob>,
}

impl Writer {
    pub(crate) fn new(
        conn: Connection,
        rx: Receiver<Msg>,
        shared: Arc<Shared>,
        batch_rows: usize,
        batch_interval: Duration,
        max_pages: i64,
    ) -> Self {
        let batch_rows = batch_rows.max(1);
        Writer {
            conn,
            rx,
            shared,
            batch_rows,
            batch_interval,
            batch: Vec::with_capacity(batch_rows.min(4096)),
            batch_bytes: 0,
            deadline: Instant::now(),
            max_pages,
            trim: None,
        }
    }

    /// Thread body. Blocks on the queue while idle (no timers); with records pending it waits at
    /// most until the batch deadline.
    pub(crate) fn run(mut self) {
        loop {
            if self.trim.is_some() {
                if let Err(e) = self.trim_step() {
                    tracing::warn!("history trim failed: {e}");
                    self.trim = None;
                }
                // Serve everything that queued up during the chunk before the next one.
                loop {
                    match self.rx.try_recv() {
                        Ok(msg) => {
                            if !self.handle(msg) {
                                return self.finish();
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return self.finish(),
                    }
                }
                if !self.batch.is_empty() && Instant::now() >= self.deadline {
                    self.commit();
                }
                continue;
            }
            let msg = if self.batch.is_empty() {
                match self.rx.recv() {
                    Ok(msg) => msg,
                    Err(_) => return self.finish(),
                }
            } else {
                let wait = self.deadline.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(wait) {
                    Ok(msg) => msg,
                    Err(RecvTimeoutError::Timeout) => {
                        self.commit();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return self.finish(),
                }
            };
            if !self.handle(msg) {
                return self.finish();
            }
        }
    }

    /// Returns false on shutdown.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Record { rec, bytes } => {
                self.shared.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
                if self.batch.is_empty() {
                    self.deadline = Instant::now() + self.batch_interval;
                }
                self.batch.push(*rec);
                self.batch_bytes += bytes as u64;
                let max = self.shared.max_bytes.load(Ordering::Relaxed);
                if self.batch.len() >= self.batch_rows
                    || self.batch_bytes >= (max / 10).min(BATCH_BYTES)
                {
                    self.commit();
                }
            }
            Msg::Flush(ack) => {
                self.commit();
                let _ = ack.send(());
            }
            Msg::Trim(target, ack) => {
                self.commit();
                let _ = ack.send(self.trim_now(target));
            }
            Msg::Vacuum(ack) => {
                self.commit();
                let _ = ack.send(self.vacuum());
            }
            Msg::CachePut(entry, ack) => {
                if let Err(e) = cache_put(&self.conn, &entry) {
                    tracing::warn!("config cache: storing {}: {e}", entry.path);
                }
                let _ = ack.send(());
            }
            Msg::CacheRetain(paths, ack) => {
                if let Err(e) = cache_retain(&self.conn, &paths) {
                    tracing::warn!("config cache: removing stale entries: {e}");
                }
                let _ = ack.send(());
            }
            Msg::Shutdown => return false,
        }
        true
    }

    fn finish(mut self) {
        self.commit();
        // Dropping the connection (the last one: readers close first) checkpoints the WAL.
    }

    fn high_water(&self) -> u64 {
        self.shared.max_bytes.load(Ordering::Relaxed) / 10 * 9
    }

    fn low_water(&self) -> u64 {
        self.shared.max_bytes.load(Ordering::Relaxed) / 10 * 8
    }

    fn apply_cap(&mut self) {
        let pages = (self.shared.max_bytes.load(Ordering::Relaxed) / self.shared.page_size) as i64;
        if pages != self.max_pages {
            match schema::set_max_pages(&self.conn, pages) {
                Ok(_) => self.max_pages = pages,
                Err(e) => tracing::warn!("history: setting max_page_count: {e}"),
            }
        }
    }

    fn used_bytes(&self) -> rusqlite::Result<u64> {
        used_bytes(&self.conn, self.shared.page_size)
    }

    /// Write the pending batch in one transaction. On `SQLITE_FULL`, trim until the batch fits
    /// (below 80 %, lower when the batch is bigger than the headroom) and retry once; when that
    /// fails too, write what fits ([`Self::write_piecewise`]). Records that fail otherwise are
    /// dropped and counted.
    fn commit(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        self.apply_cap();
        let mut batch = std::mem::take(&mut self.batch);
        let mut result = write_batch(&mut self.conn, &batch);
        if let Err(e) = &result
            && is_full(e)
        {
            tracing::warn!("history database is full; trimming and retrying the batch");
            let room = self.batch_bytes.saturating_mul(2);
            let max = self.shared.max_bytes.load(Ordering::Relaxed);
            if let Err(e) = self.trim_now(self.low_water().min(max.saturating_sub(room))) {
                tracing::warn!("history trim failed: {e}");
            }
            result = write_batch(&mut self.conn, &batch);
        }
        match result {
            Ok(d) => d.apply(&self.shared),
            Err(e) if is_full(&e) => self.write_piecewise(&mut batch),
            Err(e) => {
                tracing::error!("history: dropping a batch of {} records: {e}", batch.len());
                self.shared.dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
            }
        }
        batch.clear();
        self.batch = batch;
        self.batch_bytes = 0;
        if self.trim.is_none() {
            match self.used_bytes() {
                Ok(used) if used > self.high_water() => self.start_trim(self.low_water()),
                Ok(_) => {}
                Err(e) => tracing::warn!("history: measuring used space: {e}"),
            }
        }
    }

    /// A batch that does not fit even after trimming: write everything but the step records in
    /// one transaction, then each step record alone, halving its output until it fits. Only
    /// what still does not fit is dropped (and counted).
    fn write_piecewise(&mut self, batch: &mut Vec<HistoryRecord>) {
        let mut steps = Vec::new();
        let mut rest = Vec::with_capacity(batch.len());
        for rec in batch.drain(..) {
            match rec {
                HistoryRecord::Step(s) => steps.push(s),
                other => rest.push(other),
            }
        }
        let mut dropped = 0u64;
        match write_batch(&mut self.conn, &rest) {
            Ok(d) => d.apply(&self.shared),
            Err(e) => {
                tracing::error!("history: dropping {} records: {e}", rest.len());
                dropped += rest.len() as u64;
            }
        }
        let (mut cut, mut full) = (0u64, false);
        for mut step in steps {
            // Once an empty output did not fit, no other step does.
            let mut halved = false;
            let stored = !full
                && loop {
                    match write_step(&mut self.conn, &step) {
                        Ok(()) => break true,
                        Err(e) if is_full(&e) && halve_output(&mut step) => halved = true,
                        Err(e) => {
                            full |= is_full(&e);
                            break false;
                        }
                    }
                };
            if !stored {
                dropped += 1;
            } else if halved {
                cut += 1;
            }
        }
        tracing::warn!(
            "history database is full: {cut} step outputs cut to fit, {dropped} records dropped"
        );
        self.shared.dropped.fetch_add(dropped, Ordering::Relaxed);
    }

    fn start_trim(&mut self, target: u64) {
        match &mut self.trim {
            Some(job) => {
                job.target = job.target.min(target);
                job.phase = 0;
            }
            None => {
                self.trim =
                    Some(TrimJob { target, phase: 0, deleted: 0, run_hashes: HashSet::new() })
            }
        }
    }

    /// Trim to `target` right away (blocking the queue meanwhile).
    fn trim_now(&mut self, target: u64) -> Result<(), StoreError> {
        self.apply_cap();
        self.start_trim(target);
        while self.trim.is_some() {
            if let Err(e) = self.trim_step() {
                self.trim = None;
                return Err(db_err(e));
            }
        }
        Ok(())
    }

    /// Delete one chunk, or finish the job when below target or nothing is left to delete.
    fn trim_step(&mut self) -> rusqlite::Result<()> {
        let Some(mut job) = self.trim.take() else { return Ok(()) };
        loop {
            let used = self.used_bytes()?;
            if job.phase >= PHASES.len() || used <= job.target {
                return self.finish_trim(job);
            }
            let least = self.shared.max_bytes.load(Ordering::Relaxed) / TRIM_MIN_PART;
            let bytes = (used - job.target).max(least);
            let (n, deltas) =
                delete_chunk(&mut self.conn, PHASES[job.phase], bytes, &mut job.run_hashes)?;
            deltas.apply(&self.shared);
            if n == 0 {
                job.phase += 1;
                continue;
            }
            job.deleted += n;
            self.trim = Some(job);
            return Ok(());
        }
    }

    fn finish_trim(&mut self, job: TrimJob) -> rusqlite::Result<()> {
        if job.deleted == 0 {
            return Ok(());
        }
        if !job.run_hashes.is_empty() {
            let hashes: Vec<&String> = job.run_hashes.iter().collect();
            self.conn.execute(
                "DELETE FROM snapshots WHERE hash IN (SELECT value FROM json_each(?1))
                   AND hash NOT IN (SELECT rule_hash FROM runs)",
                [serde_json::to_string(&hashes).unwrap_or_default()],
            )?;
        }
        let now = now_ms();
        self.conn.execute("UPDATE meta SET value = ?1 WHERE key = 'last_trim_ms'", [now])?;
        self.shared.last_trim_ms.store(now, Ordering::Relaxed);
        checkpoint(&self.conn);
        tracing::info!(
            "history trimmed: {} rows deleted, {} bytes used",
            job.deleted,
            self.used_bytes().unwrap_or(0)
        );
        Ok(())
    }

    fn vacuum(&mut self) -> Result<(), StoreError> {
        self.conn.execute_batch("VACUUM").map_err(db_err)?;
        checkpoint(&self.conn);
        Ok(())
    }
}

fn is_full(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::DiskFull)
}

pub(crate) fn used_bytes(conn: &Connection, page_size: u64) -> rusqlite::Result<u64> {
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    Ok((pages - free).max(0) as u64 * page_size)
}

fn checkpoint(conn: &Connection) {
    let res: rusqlite::Result<i64> =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0));
    match res {
        Ok(0) => {}
        Ok(_) => tracing::debug!("history: WAL checkpoint was busy (readers active)"),
        Err(e) => tracing::warn!("history: WAL checkpoint: {e}"),
    }
}

/// Halve what is kept of a step's output, marking what was cut as truncated. False when there
/// is no output left.
fn halve_output(s: &mut StepRecord) -> bool {
    if s.out.is_empty() && s.err.is_empty() {
        return false;
    }
    for (text, truncated) in
        [(&mut s.out, &mut s.out_truncated), (&mut s.err, &mut s.err_truncated)]
    {
        if !text.is_empty() {
            text.truncate(text.floor_char_boundary(text.len() / 2));
            *truncated = true;
        }
    }
    true
}

fn json_text(v: &Value) -> String {
    v.to_string()
}

fn opt_json_text(v: &Option<Value>) -> Option<String> {
    v.as_ref().map(json_text)
}

/// A JSON object without one of its keys, serialized without copying the rest.
struct Without<'a>(&'a Map<String, Value>, &'a str);

impl Serialize for Without<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        for (k, v) in self.0.iter().filter(|(k, _)| k.as_str() != self.1) {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

/// Event data as stored: a stream event's without its `json` (the line parsed, rebuilt when
/// read); as is up to 64 KB, else a marker with the size and the text's start.
fn event_data_text(e: &EventRecord) -> String {
    let text = match &e.data {
        Value::Object(m)
            if e.kind == WakeKind::Stream && m.get("line").is_some_and(Value::is_string) =>
        {
            serde_json::to_string(&Without(m, "json")).unwrap_or_default()
        }
        v => json_text(v),
    };
    if text.len() <= EVENT_DATA_MAX {
        return text;
    }
    truncated_json(&text, EVENT_DATA_MAX).to_string()
}

/// About how many bytes a record takes, payload plus row overhead, for the queue and batch
/// budgets and for making room after `SQLITE_FULL`. Cheap: nothing is serialized.
pub(crate) fn record_bytes(rec: &HistoryRecord) -> usize {
    let json = |v: &Option<Value>| v.as_ref().map_or(0, json_len);
    let opt = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    let payload = match rec {
        HistoryRecord::Probe(p) => {
            p.trigger.len() + json(&p.value) + opt(&p.error) + opt(&p.output)
        }
        HistoryRecord::Event(e) => {
            e.trigger.len() + json(&e.value) + json(&e.prev) + json_len(&e.data)
        }
        HistoryRecord::RunStart(r) => r.rule.len() + r.rule_hash.len() + r.trigger.len(),
        HistoryRecord::RunEnd(r) => opt(&r.reason),
        HistoryRecord::Step(s) => {
            s.step.len() + s.kind.len() + opt(&s.error) + s.out.len() + s.err.len()
        }
        HistoryRecord::Sample(_) => 0,
        HistoryRecord::Snapshot { hash, text } => hash.len() + text.len(),
    };
    payload + 64
}

fn i(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn write_batch(conn: &mut Connection, batch: &[HistoryRecord]) -> rusqlite::Result<Deltas> {
    let tx = conn.transaction()?;
    let mut d = Deltas::default();
    let mut roll = RollupAcc::default();
    for rec in batch {
        match rec {
            HistoryRecord::Probe(p) => {
                tx.prepare_cached(
                    "INSERT INTO probes (trigger_name, at_ms, duration_ms, ok, value, changed, error, output)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute(params![
                    p.trigger,
                    p.at_ms,
                    i(p.duration_ms),
                    p.ok,
                    opt_json_text(&p.value),
                    p.changed,
                    p.error,
                    p.output
                ])?;
                d.probes += 1;
                roll.add(RollKind::Trigger, &p.trigger, p.at_ms, p.duration_ms, 0, !p.ok);
            }
            HistoryRecord::Event(e) => {
                let n = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO events (id, trigger_name, at_ms, kind, value, prev, data)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )?
                    .execute(params![
                        e.id,
                        e.trigger,
                        e.at_ms,
                        e.kind.as_str(),
                        opt_json_text(&e.value),
                        opt_json_text(&e.prev),
                        event_data_text(e)
                    ])?;
                d.events += n as i64;
            }
            HistoryRecord::RunStart(r) => {
                let n = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO runs
                           (id, rule, rule_hash, trigger_name, event_id, queued_ms, started_ms, status)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running')",
                    )?
                    .execute(params![
                        r.id,
                        r.rule,
                        r.rule_hash,
                        r.trigger,
                        r.event_id,
                        r.queued_ms,
                        r.started_ms
                    ])?;
                d.runs += n as i64;
            }
            HistoryRecord::RunEnd(r) => {
                let times: Option<(i64, i64)> = tx
                    .prepare_cached(
                        "UPDATE runs SET ended_ms = ?2, status = ?3, reason = ?4 WHERE id = ?1
                         RETURNING queued_ms, started_ms",
                    )?
                    .query_row(params![r.id, r.ended_ms, r.status.as_str(), r.reason], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .optional()?;
                let (queued, started) = match times {
                    Some(t) => t,
                    None => {
                        // The start record was dropped: keep the run with what is known. Its
                        // id was taken as it started.
                        let started = id_time_ms(r.id);
                        tx.prepare_cached(
                            "INSERT INTO runs (id, rule, rule_hash, trigger_name, event_id, queued_ms,
                                               started_ms, ended_ms, status, reason)
                             VALUES (?1, ?2, '', '', 0, ?3, ?3, ?4, ?5, ?6)",
                        )?
                        .execute(params![
                            r.id,
                            r.rule,
                            started,
                            r.ended_ms,
                            r.status.as_str(),
                            r.reason
                        ])?;
                        d.runs += 1;
                        (started, started)
                    }
                };
                roll.add(
                    RollKind::Rule,
                    &r.rule,
                    started,
                    (r.ended_ms - started).max(0) as u64,
                    (started - queued).max(0) as u64,
                    r.status.is_failure(),
                );
            }
            HistoryRecord::Step(s) => insert_step(&tx, s)?,
            HistoryRecord::Sample(s) => {
                tx.prepare_cached(
                    "INSERT INTO samples (at_ms, cpu_user_ms, cpu_sys_ms, rss_bytes, db_bytes, open_fds)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    s.at_ms,
                    i(s.cpu_user_ms),
                    i(s.cpu_sys_ms),
                    i(s.rss_bytes),
                    i(s.db_bytes),
                    i(s.open_fds)
                ])?;
            }
            HistoryRecord::Snapshot { hash, text } => {
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO snapshots (hash, text, at_ms) VALUES (?1, ?2, ?3)",
                )?
                .execute(params![hash, text, now_ms()])?;
            }
        }
    }
    roll.write(&tx)?;
    d.write(&tx)?;
    tx.commit()?;
    Ok(d)
}

/// One step record in its own transaction.
fn write_step(conn: &mut Connection, s: &StepRecord) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    insert_step(&tx, s)?;
    tx.commit()
}

fn insert_step(tx: &Transaction<'_>, s: &StepRecord) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO steps (run_id, step, attempt, kind, started_ms, duration_ms, wait_ms, ok,
                            skipped, exit, status, error, out_truncated, err_truncated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?
    .execute(params![
        s.run_id,
        s.step,
        s.attempt,
        s.kind,
        s.started_ms,
        i(s.duration_ms),
        i(s.wait_ms),
        s.ok,
        s.skipped,
        s.exit,
        s.status,
        s.error,
        s.out_truncated,
        s.err_truncated
    ])?;
    if !s.out.is_empty() || !s.err.is_empty() {
        let step_id = tx.last_insert_rowid();
        tx.prepare_cached(
            "INSERT OR REPLACE INTO outputs (step_id, out, err) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![step_id, s.out, s.err])?;
    }
    Ok(())
}

/// Ids never trimmed: per trigger, the newest probe and the newest probe with a value
/// (`probes`), or the newest event (`events`) (SPEC.md §9.3).
fn keep_ids(conn: &Connection, table: &str) -> rusqlite::Result<String> {
    let mut ids: Vec<i64> = Vec::new();
    for name in distinct_triggers(conn, table)? {
        let newest: Option<i64> = conn
            .prepare_cached(&format!(
                "SELECT id FROM {table} WHERE trigger_name = ?1 ORDER BY at_ms DESC, id DESC LIMIT 1"
            ))?
            .query_row([&name], |r| r.get(0))
            .optional()?;
        ids.extend(newest);
        if table == "probes" {
            let with_value: Option<i64> = conn
                .prepare_cached(
                    "SELECT id FROM probes WHERE trigger_name = ?1 AND value IS NOT NULL
                     ORDER BY at_ms DESC, id DESC LIMIT 1",
                )?
                .query_row([&name], |r| r.get(0))
                .optional()?;
            ids.extend(with_value);
        }
    }
    Ok(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into()))
}

/// Delete the oldest rows of one phase that hold about `bytes` (at least one row, at most
/// `TRIM_CHUNK`) in one transaction.
fn delete_chunk(
    conn: &mut Connection,
    phase: Phase,
    bytes: u64,
    run_hashes: &mut HashSet<String>,
) -> rusqlite::Result<(u64, Deltas)> {
    let keep = match phase {
        Phase::Probes => keep_ids(conn, "probes")?,
        Phase::Events => keep_ids(conn, "events")?,
        _ => "[]".to_string(),
    };
    let tx = conn.transaction()?;
    let mut d = Deltas::default();
    let Some(last) = chunk_end(&tx, phase, &keep, bytes)? else {
        return Ok((0, d));
    };
    let n = match phase {
        Phase::Outputs => tx.execute("DELETE FROM outputs WHERE step_id <= ?1", [last])?,
        Phase::Probes => {
            let n = tx.execute(
                "DELETE FROM probes WHERE id <= ?1 AND id NOT IN (SELECT value FROM json_each(?2))",
                params![last, keep],
            )?;
            d.probes -= n as i64;
            n
        }
        Phase::Steps => {
            tx.execute("DELETE FROM outputs WHERE step_id <= ?1", [last])?;
            tx.execute("DELETE FROM steps WHERE id <= ?1", [last])?
        }
        Phase::Runs => {
            let mut ids: Vec<i64> = Vec::new();
            {
                let mut stmt =
                    tx.prepare("DELETE FROM runs WHERE id <= ?1 RETURNING id, rule_hash")?;
                let mut rows = stmt.query([last])?;
                while let Some(row) = rows.next()? {
                    ids.push(row.get(0)?);
                    run_hashes.insert(row.get(1)?);
                }
            }
            if !ids.is_empty() {
                // Steps of these runs normally went in the steps phase; catch late arrivals.
                let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "DELETE FROM outputs WHERE step_id IN
                       (SELECT id FROM steps WHERE run_id IN (SELECT value FROM json_each(?1)))",
                    [&ids_json],
                )?;
                tx.execute(
                    "DELETE FROM steps WHERE run_id IN (SELECT value FROM json_each(?1))",
                    [&ids_json],
                )?;
            }
            d.runs -= ids.len() as i64;
            ids.len()
        }
        Phase::Events => {
            let n = tx.execute(
                "DELETE FROM events WHERE id <= ?1 AND id NOT IN (SELECT value FROM json_each(?2))",
                params![last, keep],
            )?;
            d.events -= n as i64;
            n
        }
        Phase::Samples => tx.execute("DELETE FROM samples WHERE id <= ?1", [last])?,
    };
    d.write(&tx)?;
    tx.commit()?;
    Ok((n as u64, d))
}

/// The id of the last of the oldest rows of `phase` (`keep` ids aside) that together hold about
/// `bytes`: the row that reaches it is included, so there is at least one. None when the phase
/// has no rows left.
fn chunk_end(
    tx: &Transaction<'_>,
    phase: Phase,
    keep: &str,
    bytes: u64,
) -> rusqlite::Result<Option<i64>> {
    let (table, id, text) = phase.table();
    // octet_length reads only the size of a value, not the value.
    tx.prepare_cached(&format!(
        "SELECT max(id) FROM (
           SELECT id, sum(size) OVER (ORDER BY id) - size AS before FROM (
             SELECT {id} AS id, {ROW_BYTES} + {text} AS size FROM {table}
             WHERE {id} NOT IN (SELECT value FROM json_each(?1))
             ORDER BY {id} LIMIT ?2))
         WHERE before < ?3"
    ))?
    .query_row(params![keep, TRIM_CHUNK, bytes.max(1) as i64], |r| r.get(0))
}

fn cache_put(conn: &Connection, e: &CacheEntry) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO config_cache (path, mtime_ms, size, hash, parsed, valid)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (path) DO UPDATE SET mtime_ms = excluded.mtime_ms, size = excluded.size,
           hash = excluded.hash, parsed = excluded.parsed, valid = excluded.valid",
    )?
    .execute(params![e.path, e.mtime_ms, i(e.size), e.hash, json_text(&e.parsed), e.valid])?;
    Ok(())
}

fn cache_retain(conn: &Connection, paths: &[String]) -> rusqlite::Result<()> {
    let keep = serde_json::to_string(paths).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "DELETE FROM config_cache WHERE path NOT IN (SELECT value FROM json_each(?1))",
        [keep],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queue_slots_stay_small() {
        // The bounded queue preallocates `queue_capacity` slots (10,000 by default).
        assert!(std::mem::size_of::<Msg>() <= 48, "{}", std::mem::size_of::<Msg>());
    }

    fn event(kind: WakeKind, data: Value) -> EventRecord {
        EventRecord { id: 1, trigger: "t".into(), at_ms: 1, kind, value: None, prev: None, data }
    }

    #[test]
    fn event_data_is_capped() {
        let small = event(WakeKind::Manual, json!({"a": 1}));
        assert_eq!(event_data_text(&small), r#"{"a":1}"#);
        let big = event(WakeKind::Stream, json!({"line": "\"".repeat(100_000)}));
        let text = event_data_text(&big);
        assert!(text.len() <= EVENT_DATA_MAX, "{}", text.len());
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["truncated"], true);
        assert!(v["bytes"].as_u64().unwrap() > EVENT_DATA_MAX as u64);
    }

    #[test]
    fn stream_events_are_stored_without_json() {
        let line = r#"{"level": "error", "n": [1, 2]}"#;
        let data = json!({"line": line, "json": fw_core::event::line_json(line), "count": 2});
        assert_eq!(
            event_data_text(&event(WakeKind::Stream, data.clone())),
            json!({"line": line, "count": 2}).to_string()
        );
        // Other kinds keep a `json` field: it is not derived from anything.
        assert_eq!(event_data_text(&event(WakeKind::Manual, data.clone())), data.to_string());
    }

    #[test]
    fn halving_output_ends() {
        let mut s = StepRecord {
            run_id: 1,
            step: "1".into(),
            attempt: 1,
            kind: "exec".into(),
            started_ms: 0,
            duration_ms: 0,
            wait_ms: 0,
            ok: true,
            skipped: false,
            exit: None,
            status: None,
            error: None,
            out: "é".repeat(1000),
            err: String::new(),
            out_truncated: false,
            err_truncated: false,
        };
        let mut n = 0;
        while halve_output(&mut s) {
            n += 1;
            assert!(s.out_truncated && !s.err_truncated);
        }
        assert!(s.out.is_empty() && (10..=12).contains(&n), "{n}");
    }
}
