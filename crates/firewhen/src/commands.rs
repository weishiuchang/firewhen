//! CLI commands that work on the files directly, without the service.

use crate::DB_FILE;
use crate::lock::{DataLock, Locked};
use anyhow::{Context, Result, bail};
use fw_config::ConfigManager;
use fw_core::control::Kind;
use fw_store::{Store, StoreOptions};
use std::io::Write;
use std::path::Path;

/// Load every file in `config_dir` and print one line per object (and its error). Returns the
/// number of files with errors. Warnings are logged (stderr).
pub fn validate(config_dir: &Path, out: &mut impl Write) -> Result<usize> {
    if !config_dir.is_dir() {
        bail!("no config directory at {}", config_dir.display());
    }
    let config = ConfigManager::open(config_dir, None)?;
    let report = config.load();
    if let Some(e) = &report.settings_error {
        writeln!(out, "error    settings  {e}")?;
    }
    for o in &report.objects {
        let kind = match o.kind {
            Kind::Trigger => "trigger",
            Kind::Rule => "rule",
        };
        match &o.error {
            None => {
                let disabled = if o.enabled { "" } else { " (disabled)" };
                writeln!(out, "ok       {kind:<8}  {}{disabled}", o.name)?;
            }
            Some(e) => {
                let keeps = if o.running_hash.is_some() {
                    " (keeps running its last valid version)"
                } else {
                    ""
                };
                writeln!(out, "error    {kind:<8}  {}{keeps}\n         {e}", o.name)?;
            }
        }
    }
    let (triggers, rules) = (report.triggers.len(), report.rules.len());
    writeln!(out, "{triggers} triggers, {rules} rules, {} errors", report.errors)?;
    Ok(report.errors)
}

/// Database file sizes around a vacuum.
#[derive(Debug, Clone, Copy)]
pub struct Vacuumed {
    pub before_bytes: u64,
    pub after_bytes: u64,
}

/// The database file plus its write-ahead log.
fn db_size(db: &Path) -> u64 {
    let wal = db.with_file_name(format!("{DB_FILE}-wal"));
    [db, wal.as_path()].iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
}

/// Rebuild `<data_dir>/firewhen.db` to release free pages. Refuses while the service runs.
/// Blocking.
pub fn vacuum(data_dir: &Path) -> Result<Vacuumed> {
    let db = data_dir.join(DB_FILE);
    if !db.is_file() {
        bail!("no history database at {}", db.display());
    }
    let running = || {
        anyhow::anyhow!(
            "firewhen is running on {}; stop it first (vacuum only works while the service is \
             stopped)",
            data_dir.display()
        )
    };
    let _lock = match DataLock::try_acquire(data_dir)
        .with_context(|| format!("locking {}", data_dir.display()))?
    {
        Locked::Acquired(l) => Some(l),
        Locked::Busy => return Err(running()),
        Locked::Unsupported(e) => {
            tracing::warn!(
                "cannot lock {} ({e}); relying on the database lock",
                data_dir.display()
            );
            None
        }
    };
    let before_bytes = db_size(&db);
    // A cap far above any real file: opening for a vacuum must never trim history.
    let store = Store::open(&db, StoreOptions { max_bytes: 1 << 50, ..Default::default() })?;
    let result = store.vacuum();
    store.shutdown();
    if let Err(e) = result {
        if e.0.contains("locked") || e.0.contains("busy") {
            return Err(running()).context(e.0);
        }
        return Err(e.into());
    }
    Ok(Vacuumed { before_bytes, after_bytes: db_size(&db) })
}
