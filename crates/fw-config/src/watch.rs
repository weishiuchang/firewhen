//! Config directory watcher: OS events (fw-watch: FSEvents, inotify) or polling, coalesced into
//! one "reload" message per burst.
//!
//! `load()` reads `firewhen.yaml` and the `*.yaml`/`*.yml` files directly in `triggers/` and
//! `rules/`, so only changes to those count, and no watch is recursive: the config folder,
//! `triggers/` and `rules/`. Writes anywhere else (`bin/`, files a rule writes) cause no reload.
//! A folder that appears, goes or is replaced is watched again: `triggers/` or `rules/` alone,
//! the config folder together with both. While the config folder is missing nothing is watched,
//! and it is looked for every poll interval, only then.

use crate::{ConfigError, SETTINGS_FILE};
use fw_core::spec::FileWatchMode;
use fw_core::util::format_duration;
use fw_watch::Report;
use notify::event::ModifyKind;
use notify::{EventKind, EventKindMask, PollWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

/// Quiet time that ends a burst.
const DEBOUNCE: Duration = Duration::from_millis(200);
/// A burst that never goes quiet still reloads this often.
const MAX_BURST: Duration = Duration::from_secs(2);
/// The shortest poll interval.
const MIN_POLL: Duration = Duration::from_millis(10);
/// The folders of object files.
const OBJECT_DIRS: [&str; 2] = ["triggers", "rules"];

/// A folder this watcher watches.
#[derive(Clone, Copy)]
enum Folder {
    /// The config folder.
    Root,
    /// `OBJECT_DIRS[i]`.
    Objects(usize),
}

/// Which watched folder `path` is.
fn folder(root: &Path, path: &Path) -> Option<Folder> {
    match path == root {
        true => Some(Folder::Root),
        false => object_dir(root, path).map(Folder::Objects),
    }
}

/// What the watches saw (on their threads or queues), and a wake-up for the async side.
#[derive(Default)]
struct Signal {
    /// Changes that need a reload.
    changes: AtomicU64,
    /// The config folder went or was replaced: it is watched again, with both `OBJECT_DIRS`.
    root: AtomicBool,
    /// Per `OBJECT_DIRS` folder: it appeared, went or was replaced, so it is watched again.
    rearm: [AtomicBool; 2],
    notify: Notify,
}

impl Signal {
    fn count(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }

    /// The flag that has `folder` watched again.
    fn flag(&self, folder: Folder) -> &AtomicBool {
        match folder {
            Folder::Root => &self.root,
            Folder::Objects(i) => &self.rearm[i],
        }
    }

    /// Whether a folder waits to be watched again.
    fn rearm_wanted(&self) -> bool {
        self.root.load(Ordering::Relaxed) || self.rearm.iter().any(|f| f.load(Ordering::Relaxed))
    }

    fn take(&self, root: &Path, report: Report) {
        if let Report::Error(e) = &report {
            tracing::warn!("config watcher: {e}");
        }
        if let Report::Event(e) = &report
            && structural(&e.kind)
        {
            for f in e.paths.iter().filter_map(|p| folder(root, p)) {
                self.flag(f).store(true, Ordering::Relaxed);
            }
        }
        if relevant(root, &report) {
            self.changes.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_one();
        }
    }
}

/// Whether a report can change what `load()` reads.
fn relevant(root: &Path, report: &Report) -> bool {
    match report {
        // Errors (e.g. dropped events) may hide changes: rescanning is safe.
        Report::Error(_) | Report::Gone => true,
        Report::Event(e) => {
            e.need_rescan()
                || e.paths.is_empty()
                || e.paths.iter().any(|p| read_by_load(root, p, &e.kind))
        }
    }
}

/// Whether a change of `kind` at `path` changes what `load()` reads.
fn read_by_load(root: &Path, path: &Path, kind: &EventKind) -> bool {
    if path == root {
        return structural(kind);
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    match path.parent() {
        Some(dir) if dir == root => {
            name == SETTINGS_FILE || (object_dir(root, path).is_some() && structural(kind))
        }
        Some(dir) => object_dir(root, dir).is_some() && is_object_file(name),
        None => false,
    }
}

/// Which `OBJECT_DIRS` folder `path` is.
fn object_dir(root: &Path, path: &Path) -> Option<usize> {
    let name = path.file_name()?.to_str()?;
    (path.parent() == Some(root)).then(|| OBJECT_DIRS.iter().position(|d| *d == name))?
}

/// The path itself appeared, went or was renamed (not its contents or metadata changing).
fn structural(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Any
    )
}

/// A name `load()` reads in `triggers/` and `rules/`: `*.yaml` or `*.yml`, not hidden (our own
/// temp files are hidden).
fn is_object_file(name: &str) -> bool {
    !name.starts_with('.') && (name.ends_with(".yaml") || name.ends_with(".yml"))
}

/// The watches: native ones per folder, or one poll watcher for all three. None while the
/// config folder is missing.
enum Watching {
    Native { root: Option<fw_watch::Watch>, dirs: [Option<fw_watch::Watch>; 2] },
    Poll(PollWatcher),
}

impl Watching {
    fn start(
        root: &Path,
        mode: FileWatchMode,
        poll_interval: Duration,
        signal: &Arc<Signal>,
    ) -> Result<Self, ConfigError> {
        let fail = |path: &Path, e: &dyn std::fmt::Display| {
            ConfigError(format!("cannot watch {}: {e}", path.display()))
        };
        match mode {
            FileWatchMode::Native => {
                let root_watch = watch_root(root, signal).map_err(|e| fail(root, &e))?;
                let mut dirs = [None, None];
                for (i, dir) in dirs.iter_mut().enumerate() {
                    *dir = watch_dir(root, i, signal)
                        .map_err(|e| fail(&root.join(OBJECT_DIRS[i]), &e))?;
                }
                Ok(Watching::Native { root: Some(root_watch), dirs })
            }
            FileWatchMode::Poll => {
                let (r, s) = (root.to_path_buf(), Arc::clone(signal));
                let handler = move |res| s.take(&r, Report::from(res));
                let config = notify::Config::default()
                    .with_event_kinds(EventKindMask::CORE)
                    .with_poll_interval(poll_interval);
                let mut w = PollWatcher::new(handler, config).map_err(|e| fail(root, &e))?;
                w.watch(root, RecursiveMode::NonRecursive).map_err(|e| fail(root, &e))?;
                for dir in OBJECT_DIRS.map(|d| root.join(d)) {
                    poll_dir(&mut w, &dir).map_err(|e| fail(&dir, &e))?;
                }
                Ok(Watching::Poll(w))
            }
        }
    }

    /// Watches the folders `signal` asks for again. When that includes the config folder,
    /// returns whether it is watched now: an error means nothing is watched.
    fn rearm(&mut self, root: &Path, signal: &Arc<Signal>) -> Option<Result<(), fw_watch::Error>> {
        let dirs = signal.rearm.each_ref().map(|f| f.swap(false, Ordering::Relaxed));
        if signal.root.swap(false, Ordering::Relaxed) {
            return Some(self.rearm_root(root, signal));
        }
        for i in (0..OBJECT_DIRS.len()).filter(|&i| dirs[i]) {
            self.rearm_dir(root, i, signal);
        }
        None
    }

    /// Watch the config folder again, and both `OBJECT_DIRS` with it; if it cannot be watched
    /// (it went), nothing.
    fn rearm_root(&mut self, root: &Path, signal: &Arc<Signal>) -> Result<(), fw_watch::Error> {
        let res = match self {
            // The old watch stops only after the new one started.
            Watching::Native { root: watch, .. } => {
                watch_root(root, signal).map(|new| drop(watch.replace(new)))
            }
            Watching::Poll(w) => {
                // notify keeps polling a path that went, and reports it missing on every scan.
                let _ = w.unwatch(root);
                w.watch(root, RecursiveMode::NonRecursive).map_err(fw_watch::Error::from)
            }
        };
        match res {
            Ok(()) => (0..OBJECT_DIRS.len()).for_each(|i| self.rearm_dir(root, i, signal)),
            Err(_) => match self {
                Watching::Native { root: watch, dirs } => {
                    *watch = None;
                    *dirs = [None, None];
                }
                Watching::Poll(w) => {
                    for dir in OBJECT_DIRS.map(|d| root.join(d)) {
                        let _ = w.unwatch(&dir);
                    }
                }
            },
        }
        res
    }

    /// Watch `OBJECT_DIRS[i]` again: it appeared, went or was replaced.
    fn rearm_dir(&mut self, root: &Path, i: usize, signal: &Arc<Signal>) {
        let dir = root.join(OBJECT_DIRS[i]);
        let res = match self {
            Watching::Native { dirs, .. } => watch_dir(root, i, signal).map(|new| {
                // The old watch stops only after the new one started.
                let old = std::mem::replace(&mut dirs[i], new);
                drop(old);
            }),
            Watching::Poll(w) => poll_dir(w, &dir),
        };
        if let Err(e) = res {
            tracing::warn!("config watcher: cannot watch {}: {e}", dir.display());
        }
    }
}

/// A native watch's handler: the end of the watch has `folder` watched again.
fn handler(
    root: &Path,
    signal: &Arc<Signal>,
    folder: Folder,
) -> impl Fn(Report) + Send + Sync + use<> {
    let (r, s) = (root.to_path_buf(), Arc::clone(signal));
    move |report: Report| {
        if matches!(report, Report::Gone) {
            s.flag(folder).store(true, Ordering::Relaxed);
        }
        s.take(&r, report);
    }
}

/// A native watch of the config folder.
fn watch_root(root: &Path, signal: &Arc<Signal>) -> Result<fw_watch::Watch, fw_watch::Error> {
    fw_watch::watch(root, RecursiveMode::NonRecursive, handler(root, signal, Folder::Root))
}

/// A native watch of `OBJECT_DIRS[i]`; `None` while the folder does not exist.
fn watch_dir(
    root: &Path,
    i: usize,
    signal: &Arc<Signal>,
) -> Result<Option<fw_watch::Watch>, fw_watch::Error> {
    let handler = handler(root, signal, Folder::Objects(i));
    match fw_watch::watch(&root.join(OBJECT_DIRS[i]), RecursiveMode::NonRecursive, handler) {
        Ok(w) => Ok(Some(w)),
        Err(fw_watch::Error::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Poll an `OBJECT_DIRS` folder again, from a new snapshot; nothing while it does not exist.
/// notify keeps polling a path that went, and reports it missing on every scan, so its old
/// entry goes first.
fn poll_dir(w: &mut PollWatcher, dir: &Path) -> Result<(), fw_watch::Error> {
    let _ = w.unwatch(dir);
    match w.watch(dir, RecursiveMode::NonRecursive).map_err(fw_watch::Error::from) {
        Err(fw_watch::Error::NotFound) => Ok(()),
        res => res,
    }
}

pub(crate) fn watch(
    root: &Path,
    mode: FileWatchMode,
    poll_interval: Duration,
) -> Result<mpsc::Receiver<()>, ConfigError> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| ConfigError("watch() needs a tokio runtime".into()))?;
    let every = poll_interval.max(MIN_POLL);
    let signal = Arc::new(Signal::default());
    let watching = Arc::new(Mutex::new(Watching::start(root, mode, every, &signal)?));
    let root = root.to_path_buf();

    // Capacity 1: a reload that is already pending covers later changes too.
    let (tx, rx) = mpsc::channel(1);
    handle.spawn(async move {
        let mut sent = 0u64;
        // The config folder cannot be watched (it went): it is looked for every `every`, and
        // only then.
        let mut missing = false;
        'run: loop {
            tokio::select! {
                _ = tx.closed() => break 'run,
                _ = signal.notify.notified() => {}
                _ = tokio::time::sleep(every), if missing => {
                    signal.root.store(true, Ordering::Relaxed);
                }
            }
            if signal.count() != sent {
                let start = Instant::now();
                loop {
                    let seen = signal.count();
                    tokio::select! {
                        _ = tx.closed() => break 'run,
                        _ = tokio::time::sleep(DEBOUNCE) => {}
                    }
                    if signal.count() == seen || start.elapsed() >= MAX_BURST {
                        break;
                    }
                }
            } else if !signal.rearm_wanted() {
                continue; // a stored wake-up from a change already reported
            }
            // Read before re-arming: a change after this, with the re-arm it may ask for, is
            // handled in the next round.
            let seen = signal.count();
            let mut reload = seen != sent;
            sent = seen;
            // Before the reload, so it reads what a new folder holds and later changes in it
            // are reported. Off the async workers: starting and stopping watches waits.
            if signal.rearm_wanted() {
                let (w, r, s) = (Arc::clone(&watching), root.clone(), Arc::clone(&signal));
                match tokio::task::spawn_blocking(move || w.lock().rearm(&r, &s)).await {
                    Ok(Some(Ok(()))) => {
                        // Back after a while: nothing was watched meanwhile.
                        reload |= missing;
                        missing = false;
                    }
                    Ok(Some(Err(e))) => {
                        if !missing {
                            tracing::warn!(
                                "config watcher: cannot watch {}: {e} (trying again every {})",
                                root.display(),
                                format_duration(every)
                            );
                        }
                        missing = true;
                    }
                    Ok(None) | Err(_) => {}
                }
            }
            if reload && let Err(mpsc::error::TrySendError::Closed(())) = tx.try_send(()) {
                break;
            }
        }
        // The watches end with this task (the receiver was dropped).
        drop(tokio::task::spawn_blocking(move || drop(watching)));
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, MetadataKind, RemoveKind, RenameMode};
    use std::path::PathBuf;

    fn ev(kind: EventKind, paths: &[&str]) -> Report {
        Report::Event(notify::Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: Default::default(),
        })
    }

    #[test]
    fn only_what_load_reads_counts() {
        let root = Path::new("/c");
        let r = |report: Report| relevant(root, &report);
        let write = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let meta = EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime));
        assert!(r(ev(write, &["/c/triggers/a.yaml"])));
        assert!(r(ev(write, &["/c/rules/b.yml"])));
        assert!(r(ev(write, &["/c/firewhen.yaml"])));
        // Our own temp files, editors' hidden files, other names, other folders.
        assert!(!r(ev(EventKind::Create(CreateKind::File), &["/c/triggers/.a.yaml.fw-tmp-1-0"])));
        assert!(!r(ev(write, &["/c/rules/.b.yaml.swp"])));
        assert!(!r(ev(write, &["/c/triggers/notes.txt"])));
        assert!(!r(ev(write, &["/c/bin/tool.sh"])));
        assert!(!r(ev(write, &["/c/out.txt"])));
        assert!(!r(ev(write, &["/c/triggers/sub/c.yaml"])));
        assert!(!r(ev(write, &["/elsewhere/triggers/a.yaml"])));
        // A temp file renamed over an object: the object counts.
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        assert!(r(ev(rename, &["/c/triggers/.a.yaml.fw-tmp-1-0", "/c/triggers/a.yaml"])));
        // The object folders count when they appear, go or are renamed, not when their
        // modification time moves with their contents.
        assert!(r(ev(EventKind::Remove(RemoveKind::Folder), &["/c/rules"])));
        assert!(r(ev(rename, &["/c/triggers", "/c/old"])));
        assert!(!r(ev(meta, &["/c/triggers"])));
        assert!(!r(ev(EventKind::Create(CreateKind::Folder), &["/c/bin"])));
        // So does the config folder itself.
        assert!(r(ev(EventKind::Remove(RemoveKind::Folder), &["/c"])));
        assert!(r(ev(EventKind::Create(CreateKind::Any), &["/c"])));
        assert!(!r(ev(meta, &["/c"])));
        // Lost events, errors and the end of a watch may hide changes.
        assert!(r(ev(EventKind::Other, &[])));
        assert!(r(Report::Error(fw_watch::Error::Other("x".into()))));
        assert!(r(Report::Gone));
    }

    #[test]
    fn folders_that_appear_or_go_are_watched_again() {
        let root = Path::new("/c");
        let signal = Signal::default();
        // [config folder, triggers/, rules/]
        let rearm = |s: &Signal| {
            let [t, r] = s.rearm.each_ref().map(|f| f.swap(false, Ordering::Relaxed));
            [s.root.swap(false, Ordering::Relaxed), t, r]
        };
        signal.take(root, ev(EventKind::Create(CreateKind::Folder), &["/c/rules"]));
        assert_eq!(rearm(&signal), [false, false, true]);
        signal.take(root, ev(EventKind::Modify(ModifyKind::Any), &["/c/triggers"]));
        signal.take(root, ev(EventKind::Create(CreateKind::Folder), &["/c/bin"]));
        signal.take(root, ev(EventKind::Modify(ModifyKind::Any), &["/c"]));
        assert_eq!(rearm(&signal), [false, false, false]);
        signal.take(root, ev(EventKind::Remove(RemoveKind::Any), &["/c/triggers"]));
        assert_eq!(rearm(&signal), [false, true, false]);
        // Polling reports the config folder going; FSEvents reports one put in its place.
        signal.take(root, ev(EventKind::Remove(RemoveKind::Folder), &["/c"]));
        assert_eq!(rearm(&signal), [true, false, false]);
        signal.take(root, ev(EventKind::Create(CreateKind::Any), &["/c"]));
        assert_eq!(rearm(&signal), [true, false, false]);
        // A native watch's end has its folder watched again.
        let signal = Arc::new(signal);
        let before = signal.count();
        handler(root, &signal, Folder::Root)(Report::Gone);
        handler(root, &signal, Folder::Objects(1))(Report::Gone);
        assert_eq!(rearm(&signal), [true, false, true]);
        assert_eq!(signal.count(), before + 2, "each end reloads");
    }
}
