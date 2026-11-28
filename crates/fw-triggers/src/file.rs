//! File wake source: OS file events (fw-watch) or polling, recursive, batched (SPEC.md §4.2).
//!
//! Native mode watches each path with its own fw-watch watch. A path missing at start, or whose
//! watch ended (removed or moved away), is watched once it exists, checked on the clock checks'
//! ticks (every minute). A path over the OS watch limit (inotify: one watch per folder) is
//! polled instead, until the trigger restarts. Poll mode polls every path with one notify poll
//! watcher. A polled path that is missing (at start, or gone since) isn't polled: it is looked
//! for every poll interval, by a timer that runs only while one is missing, and a polled path
//! that went and is back is reported as changed.

use crate::TriggerSettings;
use crate::clock::{Need, Signals, WallClock};
use crate::task::CellRef;
use fw_core::event::{Wake, WakeKind};
use fw_core::spec::FileWatchMode;
use fw_core::util::format_duration;
use fw_watch::Report;
use notify::{EventKindMask, PollWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

/// Events arriving within this window after the first one become one wake.
pub(crate) const BATCH: Duration = Duration::from_millis(100);
/// Paths kept per wake; more set `truncated: true`.
pub(crate) const MAX_PATHS: usize = 1_000;

/// A native watch's path and number: a report from a watch that was replaced since is ignored.
#[derive(Clone)]
struct Origin {
    path: PathBuf,
    n: u64,
}

#[derive(Default)]
struct Pending {
    paths: BTreeSet<PathBuf>,
    truncated: bool,
    error: Option<String>,
    /// Native watches that ended: their path was removed or moved away.
    gone: Vec<Origin>,
    /// Native watches that hit the OS watch limit.
    over_limit: Vec<Origin>,
    /// Paths the poll watcher found missing.
    vanished: BTreeSet<PathBuf>,
}

impl Pending {
    /// Adds a changed path; past `MAX_PATHS`, the wake is marked truncated instead.
    fn add(&mut self, path: PathBuf) {
        if self.paths.len() < MAX_PATHS {
            self.paths.insert(path);
        } else if !self.paths.contains(&path) {
            self.truncated = true;
        }
    }
}

/// Filled by the watchers (on their threads or queues), drained by the trigger task.
#[derive(Default)]
struct Inbox {
    pending: Mutex<Pending>,
    notify: Notify,
}

impl Inbox {
    /// A report from the native watch `from`, or from the poll watcher (`None`).
    fn push(&self, from: Option<&Origin>, report: Report) {
        {
            let mut p = self.pending.lock();
            match (report, from) {
                (Report::Event(ev), _) => {
                    // Events were lost: what changed is not known.
                    if ev.need_rescan() {
                        p.truncated = true;
                    }
                    for path in ev.paths {
                        p.add(path);
                    }
                }
                (Report::Gone, Some(from)) => p.gone.push(from.clone()),
                (Report::Error(fw_watch::Error::Limit), Some(from)) => {
                    p.over_limit.push(from.clone());
                }
                (Report::Error(e), _) => p.error = Some(e.to_string()),
                (Report::Gone, None) => return,
            }
        }
        self.notify.notify_one();
    }

    /// A result from the poll watcher. notify keeps polling a path that went, and reports it
    /// missing on every scan (and logs a warning) until it is unwatched.
    fn push_polled(&self, res: notify::Result<notify::Event>) {
        if let Err(e) = &res
            && let Some(path) = not_found(e)
        {
            if self.pending.lock().vanished.insert(path.to_path_buf()) {
                self.notify.notify_one();
            }
            return;
        }
        self.push(None, Report::from(res));
    }

    /// Paths that changed with no event to say so: polled paths that came back.
    fn push_back(&self, paths: Vec<PathBuf>) {
        {
            let mut p = self.pending.lock();
            for path in paths {
                p.add(path);
            }
        }
        self.notify.notify_one();
    }
}

/// The path a notify error says does not exist, when it names one.
fn not_found(e: &notify::Error) -> Option<&Path> {
    let missing = match &e.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io) => io.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    };
    match e.paths.as_slice() {
        [path] if missing => Some(path),
        _ => None,
    }
}

/// The trigger's watches.
#[derive(Default)]
struct Watchers {
    /// One per natively watched path, with its number.
    native: Mutex<HashMap<PathBuf, (u64, fw_watch::Watch)>>,
    /// One for every polled path (it runs a thread).
    poll: Mutex<Option<PollWatcher>>,
    /// Numbers native watches.
    next: AtomicU64,
}

/// Drops `value` on the blocking pool when there is one: stopping a watch waits (for FSEvents'
/// queue, the inotify thread or the poll thread).
fn drop_off_thread<T: Send + 'static>(value: T) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => drop(h.spawn_blocking(move || drop(value))),
        Err(_) => drop(value),
    }
}

pub(crate) struct FileSource {
    /// The trigger's paths.
    paths: Vec<PathBuf>,
    /// Paths not watched: missing, or their watch ended.
    missing: Vec<PathBuf>,
    /// Paths polled although native events are on: they hit the OS watch limit.
    over_limit: Vec<PathBuf>,
    /// Polled paths that went and aren't back: their return is reported as a change.
    went: Vec<PathBuf>,
    inbox: Arc<Inbox>,
    watchers: Arc<Watchers>,
    /// Native events (`file_watch: native` and no `poll`); else every path is polled.
    native: bool,
    /// How often polled paths are polled.
    every: Duration,
    ticks: watch::Receiver<u64>,
    ticks_closed: bool,
    signals: Arc<Signals>,
    /// Held while a natively watched path is missing: the clock checks' ticks retry it.
    need: Option<Need>,
    /// When to look for missing polled paths again; set only while one is missing.
    retry_at: Option<Instant>,
    clock: Arc<dyn WallClock>,
    cell: CellRef,
}

impl Drop for FileSource {
    fn drop(&mut self) {
        drop_off_thread((
            std::mem::take(&mut *self.watchers.native.lock()),
            self.watchers.poll.lock().take(),
        ));
    }
}

impl FileSource {
    pub async fn start(
        paths: Vec<PathBuf>,
        poll: Option<Duration>,
        settings: &TriggerSettings,
        signals: &Arc<Signals>,
        clock: Arc<dyn WallClock>,
        cell: CellRef,
    ) -> Self {
        let (native, every) = match (poll, settings.file_watch) {
            (Some(p), _) => (false, p),
            (None, FileWatchMode::Poll) => (false, settings.file_poll_interval),
            (None, FileWatchMode::Native) => (true, settings.file_poll_interval),
        };
        let mut src = FileSource {
            missing: paths.clone(),
            paths,
            over_limit: Vec::new(),
            went: Vec::new(),
            inbox: Arc::default(),
            watchers: Arc::default(),
            native,
            every,
            ticks: signals.ticks.subscribe(),
            ticks_closed: false,
            signals: Arc::clone(signals),
            need: None,
            retry_at: None,
            clock,
            cell,
        };
        src.arm().await;
        src
    }

    /// Whether `path` is polled (when it exists).
    fn polled(&self, path: &Path) -> bool {
        !self.native || self.over_limit.iter().any(|p| p == path)
    }

    /// Watch every missing path, off the async workers (recursive watches walk the tree). A
    /// polled path that went and is watched again is reported as changed.
    /// Cancel-safe: `missing` changes only after the blocking part finished, and watching a
    /// path again replaces its watch.
    async fn arm(&mut self) {
        let (mut poll, native): (Vec<PathBuf>, Vec<PathBuf>) =
            self.missing.iter().cloned().partition(|p| self.polled(p));
        let (inbox, watchers, every) =
            (Arc::clone(&self.inbox), Arc::clone(&self.watchers), self.every);
        let res = tokio::task::spawn_blocking(move || {
            let mut armed = Armed::default();
            for path in native {
                watch_native(path, &inbox, &watchers, &mut armed, &mut poll);
            }
            if !poll.is_empty() {
                watch_polled(poll, &inbox, &watchers, every, &mut armed);
            }
            armed
        })
        .await;
        let armed = res.unwrap_or_else(|e| {
            let mut armed = Armed { missing: self.missing.clone(), ..Armed::default() };
            let errors = if self.native { &mut armed.errors } else { &mut armed.poll_errors };
            errors.push(format!("file watcher: {e}"));
            armed
        });
        self.missing = armed.missing;
        self.over_limit.extend(armed.over_limit);
        let back: Vec<PathBuf> = self.went.extract_if(.., |p| !self.missing.contains(p)).collect();
        if !back.is_empty() {
            self.inbox.push_back(back);
        }
        self.cell.lock().source_error = self.status(&armed.errors, &armed.poll_errors);
        self.track_missing();
    }

    /// The status line: why paths are not watched (natively watched ones, then polled ones),
    /// what their watches miss, and which are polled for the watch limit.
    fn status(&self, errors: &[String], poll_errors: &[String]) -> Option<String> {
        let mut parts = Vec::new();
        let poll_retry = format!("every {}", format_duration(self.every));
        for (errors, retry) in [(errors, "every minute"), (poll_errors, poll_retry.as_str())] {
            if !errors.is_empty() {
                parts.push(format!("cannot watch {} (retrying {retry})", errors.join("; ")));
            }
        }
        let mut caveats: Vec<String> = (self.watchers.native.lock().iter())
            .filter_map(|(path, (_, w))| {
                let caveat = w.caveat()?;
                Some(format!("{}: {caveat} until the next minute check", path.display()))
            })
            .collect();
        caveats.sort();
        parts.extend(caveats);
        if !self.over_limit.is_empty() {
            let paths: Vec<_> = self.over_limit.iter().map(|p| p.display().to_string()).collect();
            parts.push(format!(
                "{}: {}; polled every {} instead",
                paths.join(", "),
                fw_watch::Error::Limit,
                format_duration(self.every)
            ));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Holds a claim on the clock checks while a natively watched path is missing, and a
    /// retry time while a polled one is: only then.
    fn track_missing(&mut self) {
        let polled = self.missing.iter().filter(|p| self.polled(p)).count();
        if polled == self.missing.len() {
            self.need = None;
        } else if self.need.is_none() {
            self.need = Some(self.signals.need());
        }
        self.retry_at =
            (polled > 0).then(|| self.retry_at.unwrap_or_else(|| Instant::now() + self.every));
    }

    /// Stop native watches that ended or hit the limit (unless replaced since): an ended one's
    /// path is watched again once it exists, one over the limit is polled. Returns whether any
    /// hit the limit.
    fn retire(&mut self, gone: Vec<Origin>, over_limit: Vec<Origin>) -> bool {
        if gone.is_empty() && over_limit.is_empty() {
            return false;
        }
        let mut stopped = Vec::new();
        let mut limited = false;
        {
            let mut native = self.watchers.native.lock();
            let reports = gone.into_iter().map(|o| (o, false));
            for (o, limit) in reports.chain(over_limit.into_iter().map(|o| (o, true))) {
                if native.get(&o.path).is_none_or(|(n, _)| *n != o.n) {
                    continue;
                }
                stopped.extend(native.remove(&o.path).map(|(_, w)| w));
                if limit {
                    limited = true;
                    self.over_limit.push(o.path.clone());
                } else {
                    self.cell.lock().source_error = Some(format!(
                        "{} was removed or moved (watched again once back, checked every minute)",
                        o.path.display()
                    ));
                }
                if !self.missing.contains(&o.path) {
                    self.missing.push(o.path);
                }
            }
        }
        if !stopped.is_empty() {
            drop_off_thread(stopped);
        }
        limited
    }

    /// Polled paths the poll watcher found missing wait with the missing ones (the next `arm`
    /// stops polling them), and their return is reported. Returns whether any did.
    fn unpoll(&mut self, vanished: BTreeSet<PathBuf>) -> bool {
        let before = self.missing.len();
        for path in vanished {
            // Not a path of this trigger: something below one, gone during a scan.
            if self.polled(&path) && self.paths.contains(&path) && !self.missing.contains(&path) {
                self.went.push(path.clone());
                self.missing.push(path);
            }
        }
        self.missing.len() > before
    }

    /// Cancel-safe: pending paths stay in the inbox until a wake is returned.
    pub async fn next(&mut self) -> Wake {
        loop {
            let (ready, gone, over_limit, vanished) = {
                let mut p = self.inbox.pending.lock();
                if let Some(e) = p.error.take() {
                    self.cell.lock().source_error = Some(format!("file watcher: {e}"));
                }
                let ready = !p.paths.is_empty() || p.truncated;
                let gone = std::mem::take(&mut p.gone);
                (ready, gone, std::mem::take(&mut p.over_limit), std::mem::take(&mut p.vanished))
            };
            let limited = self.retire(gone, over_limit);
            if self.unpoll(vanished) || limited {
                // Polled from now on, or no longer.
                self.arm().await;
            }
            self.track_missing();
            if ready {
                tokio::time::sleep(BATCH).await;
                let (paths, truncated) = {
                    let mut p = self.inbox.pending.lock();
                    (std::mem::take(&mut p.paths), std::mem::take(&mut p.truncated))
                };
                let paths: Vec<Value> =
                    paths.iter().map(|p| Value::String(p.to_string_lossy().into_owned())).collect();
                let mut data = json!({ "paths": paths });
                if truncated {
                    data["truncated"] = Value::Bool(true);
                }
                return Wake { kind: WakeKind::File, at_ms: self.clock.now_ms(), data, depth: 0 };
            }
            let ticks = self.need.is_some() && !self.ticks_closed;
            let retry_at = self.retry_at;
            tokio::select! {
                _ = self.inbox.notify.notified() => {}
                changed = self.ticks.changed(), if ticks => match changed {
                    Ok(()) => self.arm().await,
                    Err(_) => self.ticks_closed = true,
                },
                _ = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)),
                    if retry_at.is_some() => {
                    self.retry_at = None;
                    self.arm().await;
                }
            }
        }
    }
}

/// What one `arm` did.
#[derive(Default)]
struct Armed {
    /// Paths still not watched.
    missing: Vec<PathBuf>,
    /// Paths that hit the OS watch limit just now (polled instead).
    over_limit: Vec<PathBuf>,
    /// Why natively watched paths are not watched.
    errors: Vec<String>,
    /// Why polled paths are not polled.
    poll_errors: Vec<String>,
}

/// Watch `path` natively; over the OS watch limit, it goes to `poll` instead.
fn watch_native(
    path: PathBuf,
    inbox: &Arc<Inbox>,
    watchers: &Watchers,
    armed: &mut Armed,
    poll: &mut Vec<PathBuf>,
) {
    let origin = Origin { path: path.clone(), n: watchers.next.fetch_add(1, Ordering::Relaxed) };
    let n = origin.n;
    let inbox = Arc::clone(inbox);
    let handler = move |r| inbox.push(Some(&origin), r);
    match fw_watch::watch(&path, RecursiveMode::Recursive, handler) {
        Ok(w) => {
            // A watch this replaces stops only now, after the new one started.
            let replaced = watchers.native.lock().insert(path, (n, w));
            drop(replaced);
        }
        Err(fw_watch::Error::Limit) => {
            armed.over_limit.push(path.clone());
            poll.push(path);
        }
        Err(e) => {
            armed.errors.push(format!("{}: {e}", path.display()));
            armed.missing.push(path);
        }
    }
}

/// Poll `paths` with the trigger's poll watcher (started if needed).
fn watch_polled(
    paths: Vec<PathBuf>,
    inbox: &Arc<Inbox>,
    watchers: &Watchers,
    every: Duration,
    armed: &mut Armed,
) {
    let mut guard = watchers.poll.lock();
    if guard.is_none() {
        let inbox = Arc::clone(inbox);
        let handler = move |res| inbox.push_polled(res);
        let config = notify::Config::default()
            .with_event_kinds(EventKindMask::CORE)
            .with_poll_interval(every);
        match PollWatcher::new(handler, config) {
            Ok(w) => *guard = Some(w),
            Err(e) => {
                armed.poll_errors.push(format!("cannot start the poll watcher: {e}"));
                armed.missing.extend(paths);
                return;
            }
        }
    }
    let w = guard.as_mut().expect("started above");
    for path in paths {
        // Watched only while missing: watching takes a new snapshot. A path that went keeps
        // its old entry, reported missing on every scan, so that goes first.
        let _ = w.unwatch(&path);
        if let Err(e) = w.watch(&path, RecursiveMode::Recursive) {
            armed.poll_errors.push(format!("{}: {}", path.display(), fw_watch::Error::from(e)));
            armed.missing.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TestClock, ms};
    use notify::event::{Event, EventKind, Flag};
    use std::path::Path;

    fn settings(file_watch: FileWatchMode) -> TriggerSettings {
        TriggerSettings {
            file_watch,
            file_poll_interval: ms(100),
            command_path: Default::default(),
            command_cwd: std::env::temp_dir(),
        }
    }

    /// A source with no clock checks running: only its own timers retry missing paths.
    async fn source(root: &Path, mode: FileWatchMode) -> (FileSource, CellRef) {
        let cell = CellRef::default();
        let src = FileSource::start(
            vec![root.to_path_buf()],
            None,
            &settings(mode),
            &Signals::new(),
            Arc::new(TestClock::default()),
            Arc::clone(&cell),
        )
        .await;
        (src, cell)
    }

    /// The origin of the native watch of `root`.
    fn origin(src: &FileSource, root: &Path) -> Origin {
        let n = src.watchers.native.lock()[root].0;
        Origin { path: root.to_path_buf(), n }
    }

    /// How many paths the poll watcher scans.
    fn polled(src: &FileSource) -> usize {
        src.watchers.poll.lock().as_ref().unwrap().watched_paths().unwrap().len()
    }

    fn paths(wake: &Wake) -> &Vec<Value> {
        wake.data["paths"].as_array().unwrap()
    }

    // inotify reports a queue overflow as a rescan without paths: the wake says it is
    // incomplete.
    #[tokio::test]
    async fn lost_events_wake_as_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut src, _cell) = source(&root, FileWatchMode::Native).await;
        let from = origin(&src, &root);
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        src.inbox.push(Some(&from), Report::Event(rescan));
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("a wake");
        // (The paths hold whatever the real watch saw meanwhile, if anything.)
        assert_eq!(wake.data["truncated"], json!(true), "{}", wake.data);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_path_over_the_watch_limit_is_polled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut src, cell) = source(&root, FileWatchMode::Native).await;
        let from = origin(&src, &root);
        // A stale report (from a watch replaced since) changes nothing.
        let stale = Origin { n: from.n + 100, ..from.clone() };
        src.inbox.push(Some(&stale), Report::Error(fw_watch::Error::Limit));
        src.inbox.push(Some(&from), Report::Error(fw_watch::Error::Limit));
        let file = root.join("x.txt");
        let writer = {
            let (cell, file) = (Arc::clone(&cell), file.clone());
            tokio::spawn(async move {
                while !cell.lock().source_error.as_deref().unwrap_or("").contains("polled") {
                    tokio::time::sleep(ms(10)).await;
                }
                tokio::time::sleep(ms(200)).await;
                std::fs::write(&file, "1").unwrap();
            })
        };
        let wake = tokio::time::timeout(ms(5000), src.next()).await.expect("a wake from polling");
        writer.await.unwrap();
        assert!(paths(&wake).contains(&json!(file.to_string_lossy())), "{}", wake.data);
        let error = cell.lock().source_error.clone().unwrap();
        assert!(
            error.contains("fs.inotify.max_user_watches") && error.contains("100ms"),
            "{error}"
        );
        assert!(src.watchers.native.lock().is_empty(), "the native watch stopped");
        assert!(src.watchers.poll.lock().is_some());
        assert!(src.missing.is_empty() && src.need.is_none(), "nothing left to retry");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_path_polled_for_the_watch_limit_that_goes_waits_until_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("w");
        std::fs::create_dir(&root).unwrap();
        let (mut src, cell) = source(&root, FileWatchMode::Native).await;
        let from = origin(&src, &root);
        src.inbox.push(Some(&from), Report::Error(fw_watch::Error::Limit));
        // Handles the report (the path is polled from now on), then waits for changes.
        let _ = tokio::time::timeout(ms(300), src.next()).await;
        assert!(src.watchers.poll.lock().is_some() && src.missing.is_empty());
        assert_eq!(polled(&src), 1);

        // The scan that finds it gone reports it missing before the removal: by the time the
        // removal wakes, it is missing.
        std::fs::remove_dir(&root).unwrap();
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("a wake");
        assert!(paths(&wake).contains(&json!(root.to_string_lossy())), "{}", wake.data);
        assert_eq!(src.missing, std::slice::from_ref(&root), "waits with the missing paths");
        assert_eq!(polled(&src), 0, "no longer polled");
        assert!(src.retry_at.is_some() && src.need.is_none(), "looked for every poll interval");
        let error = cell.lock().source_error.clone().unwrap();
        assert!(error.contains("no such file or folder (retrying every 100ms)"), "{error}");

        // Back: reported, and polled again, as it is still over the limit.
        std::fs::create_dir(&root).unwrap();
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("its return");
        assert_eq!(paths(&wake), &[json!(root.to_string_lossy())]);
        assert!(src.missing.is_empty() && src.over_limit == std::slice::from_ref(&root));
        assert!(src.retry_at.is_none() && src.went.is_empty());
        assert_eq!(polled(&src), 1);
    }

    // Poll mode: a path that goes is looked for every poll interval, by a timer of its own (no
    // clock checks run here), so it is back within a few intervals, and its return is reported.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_polled_path_that_goes_is_reported_back_within_a_few_polls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("w");
        std::fs::create_dir(&root).unwrap();
        let (mut src, cell) = source(&root, FileWatchMode::Poll).await;
        assert_eq!(polled(&src), 1);
        assert!(src.missing.is_empty() && src.retry_at.is_none() && src.need.is_none());

        std::fs::remove_dir(&root).unwrap();
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("a wake");
        assert!(paths(&wake).contains(&json!(root.to_string_lossy())), "{}", wake.data);
        assert_eq!(src.missing, std::slice::from_ref(&root));
        assert_eq!(polled(&src), 0, "no longer polled");
        assert!(src.retry_at.is_some() && src.need.is_none(), "a timer, not the clock checks");
        let error = cell.lock().source_error.clone().unwrap();
        assert_eq!(
            error,
            format!(
                "cannot watch {}: no such file or folder (retrying every 100ms)",
                root.display()
            )
        );

        // Retried a few times while missing, with no wake.
        assert!(tokio::time::timeout(ms(350), src.next()).await.is_err(), "no wake while missing");
        let back = {
            let root = root.clone();
            tokio::spawn(async move {
                tokio::time::sleep(ms(150)).await;
                std::fs::create_dir(&root).unwrap();
            })
        };
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("its return");
        back.await.unwrap();
        assert_eq!(paths(&wake), &[json!(root.to_string_lossy())]);
        assert!(src.missing.is_empty() && src.went.is_empty() && src.retry_at.is_none());
        assert_eq!(polled(&src), 1);
        assert_eq!(cell.lock().source_error, None);

        // Polled again.
        let file = root.join("x.txt");
        std::fs::write(&file, "1").unwrap();
        let wake = tokio::time::timeout(ms(3000), src.next()).await.expect("a wake");
        assert!(paths(&wake).contains(&json!(file.to_string_lossy())), "{}", wake.data);
    }
}
