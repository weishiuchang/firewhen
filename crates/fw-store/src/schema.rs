//! Database schema, connection set-up and migrations.

use crate::db_err;
use fw_core::history::StoreError;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// Schema version stored in `PRAGMA user_version`.
pub(crate) const VERSION: i64 = 2;

/// Number of log-scale duration buckets per rollup row (SPEC.md §9.1).
pub(crate) const BUCKETS: usize = 32;

/// The current schema, for a new database.
const SCHEMA: &str = "
CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
) WITHOUT ROWID;
INSERT INTO meta (key, value) VALUES ('runs', 0), ('events', 0), ('probes', 0), ('last_trim_ms', 0);

CREATE TABLE config_cache (
    path TEXT PRIMARY KEY,
    mtime_ms INTEGER NOT NULL,
    size INTEGER NOT NULL,
    hash TEXT NOT NULL,
    parsed TEXT NOT NULL,
    valid INTEGER NOT NULL
);

CREATE TABLE probes (
    id INTEGER PRIMARY KEY,
    trigger_name TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    ok INTEGER NOT NULL,
    value TEXT,
    changed INTEGER NOT NULL,
    error TEXT,
    output TEXT
);
CREATE INDEX probes_trigger_at ON probes (trigger_name, at_ms);
CREATE INDEX probes_at ON probes (at_ms);

CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    trigger_name TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    value TEXT,
    prev TEXT,
    data TEXT NOT NULL
);
CREATE INDEX events_trigger_at ON events (trigger_name, at_ms);

CREATE TABLE runs (
    id INTEGER PRIMARY KEY,
    rule TEXT NOT NULL,
    rule_hash TEXT NOT NULL,
    trigger_name TEXT NOT NULL,
    event_id INTEGER NOT NULL,
    queued_ms INTEGER NOT NULL,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    status TEXT NOT NULL,
    reason TEXT
);
CREATE INDEX runs_rule_id ON runs (rule, id);
CREATE INDEX runs_status_id ON runs (status, id);

CREATE TABLE steps (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL,
    step TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    kind TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    wait_ms INTEGER NOT NULL,
    ok INTEGER NOT NULL,
    skipped INTEGER NOT NULL,
    exit INTEGER,
    status INTEGER,
    error TEXT,
    out_truncated INTEGER NOT NULL,
    err_truncated INTEGER NOT NULL
);
CREATE INDEX steps_run ON steps (run_id);

-- stdout/stderr per step attempt, keyed by steps.id; trimmed before anything else.
CREATE TABLE outputs (
    step_id INTEGER PRIMARY KEY,
    out TEXT NOT NULL,
    err TEXT NOT NULL
);

CREATE TABLE samples (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    cpu_user_ms INTEGER NOT NULL,
    cpu_sys_ms INTEGER NOT NULL,
    rss_bytes INTEGER NOT NULL,
    db_bytes INTEGER NOT NULL,
    open_fds INTEGER NOT NULL
);
CREATE INDEX samples_at ON samples (at_ms);

CREATE TABLE snapshots (
    hash TEXT PRIMARY KEY,
    text TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);
";

/// Upgrades of an existing database: `UPGRADES[v - 1]` takes version `v` to `v + 1`.
const UPGRADES: [&str; 1] = [
    // 2: probes by time, for `since` across triggers (probe ids are plain rowids, not time-based).
    "CREATE INDEX probes_at ON probes (at_ms);",
];

fn rollups_sql() -> String {
    let buckets: String =
        (0..BUCKETS).map(|i| format!(",\n    b{i} INTEGER NOT NULL DEFAULT 0")).collect();
    format!(
        "CREATE TABLE rollups (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    hour INTEGER NOT NULL,
    count INTEGER NOT NULL,
    failures INTEGER NOT NULL,
    total_ms INTEGER NOT NULL,
    max_ms INTEGER NOT NULL,
    queue_ms INTEGER NOT NULL{buckets},
    PRIMARY KEY (kind, key, hour)
) WITHOUT ROWID;
CREATE INDEX rollups_hour ON rollups (hour);"
    )
}

/// The single read-write connection, after pragmas and migration.
pub(crate) struct Opened {
    pub(crate) conn: Connection,
    pub(crate) page_size: u64,
    pub(crate) max_pages: i64,
}

/// Open the single read-write connection, apply pragmas and migrate the schema.
pub(crate) fn open_writer(path: &Path, max_bytes: u64) -> Result<Opened, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(db_err)?;
    // The writer only waits on readers during `wal_checkpoint(TRUNCATE)`.
    conn.busy_timeout(Duration::from_secs(1)).map_err(db_err)?;
    conn.set_prepared_statement_cache_capacity(64);
    let mode: String =
        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0)).map_err(db_err)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError(format!("journal_mode is {mode}, not wal")));
    }
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = OFF;
         PRAGMA journal_size_limit = 67108864;",
    )
    .map_err(db_err)?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).map_err(db_err)?;
    let page_size = page_size.max(512) as u64;
    let max_pages = (max_bytes / page_size) as i64;
    set_max_pages(&conn, max_pages).map_err(db_err)?;
    migrate(&conn)?;
    Ok(Opened { conn, page_size, max_pages })
}

/// Open a read-only connection to an existing database.
pub(crate) fn open_reader(path: &Path) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(db_err)?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(db_err)?;
    conn.set_prepared_statement_cache_capacity(32);
    Ok(conn)
}

/// Hard size limit: SQLite fails with `SQLITE_FULL` instead of growing past it. SQLite never
/// sets it below the current page count.
pub(crate) fn set_max_pages(conn: &Connection, pages: i64) -> rusqlite::Result<i64> {
    conn.query_row(&format!("PRAGMA max_page_count = {}", pages.max(1)), [], |r| r.get(0))
}

fn migrate(conn: &Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(db_err)?;
    let sql = match version {
        0 => format!("{SCHEMA}\n{}", rollups_sql()),
        VERSION => return Ok(()),
        v if (1..VERSION).contains(&v) => {
            tracing::info!("history: upgrading the database from schema {v} to {VERSION}");
            UPGRADES[(v - 1) as usize..].concat()
        }
        v => {
            return Err(StoreError(format!(
                "database schema version {v} is newer than this build supports ({VERSION})"
            )));
        }
    };
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    tx.execute_batch(&format!("{sql}\nPRAGMA user_version = {VERSION};")).map_err(db_err)?;
    tx.commit().map_err(db_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_an_older_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let has_index = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'probes_at'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
                == 1
        };
        {
            let conn = open_writer(&path, 1 << 30).unwrap().conn;
            assert!(has_index(&conn));
            // As a version 1 database was.
            conn.execute_batch("DROP INDEX probes_at; PRAGMA user_version = 1;").unwrap();
        }
        let conn = open_writer(&path, 1 << 30).unwrap().conn;
        assert!(has_index(&conn));
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, VERSION);
        conn.execute_batch(&format!("PRAGMA user_version = {};", VERSION + 1)).unwrap();
        drop(conn);
        assert!(open_writer(&path, 1 << 30).is_err(), "a newer schema is refused");
    }
}
