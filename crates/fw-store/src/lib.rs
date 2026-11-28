//! SQLite history, metrics and config cache (SPEC.md §9, §4 "Config cache").
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.
//!
//! One writer thread owns the only read-write connection; `record()` hands it records through a
//! queue bounded by count and by bytes, and never blocks. Queries use a small pool of read-only connections, so reads
//! never block writes (WAL). Config cache writes also go through the writer and are committed
//! before `put`/`retain` return.
//!
//! Query conventions: lists are newest first, except `samples` (oldest first, for charts);
//! run `since_ms`/`until_ms` filter on the start time (`since ≤ started < until`); stats cover
//! whole hours, the hour of `until_ms` included.

mod query;
mod rollup;
mod schema;
mod writer;

use fw_core::history::*;
use fw_core::state::TriggerState;
use parking_lot::Mutex;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;
use writer::{Msg, Writer};

#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// History cap (SPEC.md §9.4). Default 5 GiB.
    pub max_bytes: u64,
    /// Commit at least this often while records are queued. Default 250 ms.
    pub batch_interval: Duration,
    /// Commit after this many records. Default 500.
    pub batch_rows: usize,
    /// Bounded queue between `record()` and the writer thread. Default 10,000.
    pub queue_capacity: usize,
    /// Most bytes of queued records (step output, event data...); past it, `record()` drops and
    /// counts, except into an empty queue. Default 32 MiB.
    pub queue_max_bytes: usize,
}

impl Default for StoreOptions {
    fn default() -> Self {
        StoreOptions {
            max_bytes: 5 << 30,
            batch_interval: Duration::from_millis(250),
            batch_rows: 500,
            queue_capacity: 10_000,
            queue_max_bytes: 32 << 20,
        }
    }
}

/// Read-only connections for queries.
const READERS: usize = 2;

/// State shared by the store handle and the writer thread.
pub(crate) struct Shared {
    pub(crate) dropped: AtomicU64,
    /// `writer::record_bytes` of the records in the queue.
    pub(crate) queued_bytes: AtomicUsize,
    pub(crate) max_bytes: AtomicU64,
    /// Row counts, mirrored from the `meta` table after each commit.
    pub(crate) runs: AtomicU64,
    pub(crate) events: AtomicU64,
    pub(crate) probes: AtomicU64,
    /// 0 when never trimmed.
    pub(crate) last_trim_ms: AtomicI64,
    pub(crate) page_size: u64,
}

pub(crate) fn db_err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

fn shut_down() -> StoreError {
    StoreError("the history store is shut down".into())
}

pub struct Store {
    path: PathBuf,
    tx: SyncSender<Msg>,
    queue_max_bytes: usize,
    shared: Arc<Shared>,
    readers: [Mutex<Option<Connection>>; READERS],
    next_reader: AtomicUsize,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Store {
    /// Open or create the database at `path` and start the writer thread.
    pub fn open(path: &Path, opts: StoreOptions) -> Result<Arc<Store>, StoreError> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .map_err(|e| StoreError(format!("creating {}: {e}", dir.display())))?;
        }
        let opened = schema::open_writer(path, opts.max_bytes)
            .map_err(|e| StoreError(format!("opening {}: {}", path.display(), e.0)))?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = opened.conn.prepare("SELECT key, value FROM meta").map_err(db_err)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(db_err)?;
            for row in rows {
                let (k, v) = row.map_err(db_err)?;
                counts.insert(k, v);
            }
        }
        let count = |k: &str| counts.get(k).copied().unwrap_or(0).max(0) as u64;
        let shared = Arc::new(Shared {
            dropped: AtomicU64::new(0),
            queued_bytes: AtomicUsize::new(0),
            max_bytes: AtomicU64::new(opts.max_bytes),
            runs: AtomicU64::new(count("runs")),
            events: AtomicU64::new(count("events")),
            probes: AtomicU64::new(count("probes")),
            last_trim_ms: AtomicI64::new(counts.get("last_trim_ms").copied().unwrap_or(0)),
            page_size: opened.page_size,
        });
        let readers = [
            Mutex::new(Some(schema::open_reader(path)?)),
            Mutex::new(Some(schema::open_reader(path)?)),
        ];
        let (tx, rx) = sync_channel(opts.queue_capacity.max(1));
        let writer = Writer::new(
            opened.conn,
            rx,
            shared.clone(),
            opts.batch_rows,
            opts.batch_interval,
            opened.max_pages,
        );
        let handle = std::thread::Builder::new()
            .name("fw-store-writer".into())
            .spawn(move || writer.run())
            .map_err(|e| StoreError(format!("starting the history writer: {e}")))?;
        Ok(Arc::new(Store {
            path: path.to_path_buf(),
            tx,
            queue_max_bytes: opts.queue_max_bytes,
            shared,
            readers,
            next_reader: AtomicUsize::new(0),
            writer: Mutex::new(Some(handle)),
        }))
    }

    /// Change the cap at runtime (applies from the next batch).
    pub fn set_max_bytes(&self, max_bytes: u64) {
        self.shared.max_bytes.store(max_bytes, Ordering::Relaxed);
    }

    /// Block until every record queued before this call is committed.
    pub fn flush(&self) {
        self.request(Msg::Flush);
    }

    /// Trim now, ignoring thresholds, until used space is below `target_bytes` (tests, CLI).
    pub fn trim_to(&self, target_bytes: u64) -> Result<(), StoreError> {
        self.request(|ack| Msg::Trim(target_bytes, ack)).unwrap_or_else(|| Err(shut_down()))
    }

    /// Rebuild the file to release free pages (`firewhen vacuum`).
    pub fn vacuum(&self) -> Result<(), StoreError> {
        self.request(Msg::Vacuum).unwrap_or_else(|| Err(shut_down()))
    }

    /// Flush, stop the writer thread and close connections.
    pub fn shutdown(&self) {
        // Readers close first so the writer's connection is the last one and checkpoints the WAL.
        for r in &self.readers {
            r.lock().take();
        }
        let handle = self.writer.lock().take();
        if let Some(handle) = handle {
            let _ = self.tx.send(Msg::Shutdown);
            if handle.join().is_err() {
                tracing::error!("history writer thread panicked");
            }
        }
    }

    /// Send a message carrying an acknowledgement channel and wait for the reply. `None` when
    /// the writer is gone.
    fn request<T>(&self, make: impl FnOnce(SyncSender<T>) -> Msg) -> Option<T> {
        let (ack, reply) = sync_channel(1);
        self.tx.send(make(ack)).ok()?;
        reply.recv().ok()
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, StoreError> {
        let guard = match self.readers.iter().find_map(|r| r.try_lock()) {
            Some(g) => g,
            None => {
                let i = self.next_reader.fetch_add(1, Ordering::Relaxed) % READERS;
                self.readers[i].lock()
            }
        };
        match guard.as_ref() {
            Some(conn) => f(conn).map_err(db_err),
            None => Err(shut_down()),
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl HistorySink for Store {
    fn record(&self, rec: HistoryRecord) {
        let bytes = writer::record_bytes(&rec);
        let queued = self.shared.queued_bytes.fetch_add(bytes, Ordering::Relaxed);
        let over = queued > 0 && queued + bytes > self.queue_max_bytes;
        if over || self.tx.try_send(Msg::Record { rec: Box::new(rec), bytes }).is_err() {
            self.shared.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl HistoryQuery for Store {
    fn runs(&self, q: &RunQuery) -> Result<Vec<RunSummary>, StoreError> {
        self.read(|c| query::runs(c, q))
    }
    fn run(&self, id: i64) -> Result<Option<RunDetail>, StoreError> {
        self.read(|c| query::run(c, id))
    }
    fn events(&self, q: &EventQuery) -> Result<Vec<EventRecord>, StoreError> {
        self.read(|c| query::events(c, q))
    }
    fn probes(&self, q: &EventQuery) -> Result<Vec<ProbeRecord>, StoreError> {
        self.read(|c| query::probes(c, q))
    }
    fn stats(&self, q: &StatsQuery) -> Result<Vec<Stats>, StoreError> {
        self.read(|c| query::stats(c, q))
    }
    fn samples(
        &self,
        since_ms: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<SampleRecord>, StoreError> {
        self.read(|c| query::samples(c, since_ms, limit))
    }
    fn status(&self) -> Result<StoreStatus, StoreError> {
        let (db_bytes, used_bytes, oldest_ms) =
            self.read(|c| query::space(c, self.shared.page_size))?;
        let s = &self.shared;
        let last_trim = s.last_trim_ms.load(Ordering::Relaxed);
        Ok(StoreStatus {
            path: self.path.display().to_string(),
            db_bytes,
            used_bytes,
            max_bytes: s.max_bytes.load(Ordering::Relaxed),
            dropped_records: s.dropped.load(Ordering::Relaxed),
            runs: s.runs.load(Ordering::Relaxed),
            events: s.events.load(Ordering::Relaxed),
            probes: s.probes.load(Ordering::Relaxed),
            oldest_ms,
            last_trim_ms: (last_trim > 0).then_some(last_trim),
        })
    }
    fn latest_states(&self) -> Result<HashMap<String, TriggerState>, StoreError> {
        self.read(query::latest_states)
    }
}

impl ConfigCache for Store {
    fn get(&self, path: &str) -> Option<CacheEntry> {
        match self.read(|c| query::cache_get(c, path)) {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!("config cache: reading {path}: {}", e.0);
                None
            }
        }
    }
    fn put(&self, entry: CacheEntry) {
        let path = entry.path.clone();
        if self.request(|ack| Msg::CachePut(Box::new(entry), ack)).is_none() {
            tracing::warn!("config cache: not storing {path}: {}", shut_down().0);
        }
    }
    fn retain(&self, paths: &[String]) {
        if self.request(|ack| Msg::CacheRetain(paths.to_vec(), ack)).is_none() {
            tracing::warn!("config cache: not pruning: {}", shut_down().0);
        }
    }
}
