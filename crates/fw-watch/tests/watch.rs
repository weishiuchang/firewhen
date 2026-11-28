//! The native watches of this platform (FSEvents on macOS, inotify on Linux) as firewhen uses
//! them.

use fw_watch::{Error, RecursiveMode, Report, Watch};
use notify::event::{EventKind, ModifyKind};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

fn watch(path: &Path, mode: RecursiveMode) -> (Watch, mpsc::Receiver<Report>) {
    let (tx, rx) = mpsc::channel();
    let w = fw_watch::watch(path, mode, move |r| drop(tx.send(r))).unwrap();
    (w, rx)
}

/// Waits for a report matching `pred`, skipping others; panics after `WAIT`.
fn expect(rx: &mpsc::Receiver<Report>, what: &str, pred: impl Fn(&Report) -> bool) {
    let end = Instant::now() + WAIT;
    let mut seen = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(r) if pred(&r) => return,
            Ok(r) => seen.push(r),
            Err(_) => break,
        }
    }
    panic!("no report for {what}; saw {seen:#?}");
}

/// Everything that arrives within `quiet`.
fn drain(rx: &mpsc::Receiver<Report>, quiet: Duration) -> Vec<Report> {
    let mut out = Vec::new();
    while let Ok(r) = rx.recv_timeout(quiet) {
        out.push(r);
    }
    out
}

/// An event naming `path`, of a kind matching `kind`.
fn event_about(r: &Report, path: &Path, kind: impl Fn(&EventKind) -> bool) -> bool {
    matches!(r, Report::Event(e) if kind(&e.kind) && e.paths.iter().any(|p| p == path))
}

fn about(r: &Report, path: &Path) -> bool {
    event_about(r, path, |_| true)
}

#[test]
fn changes_are_reported_under_the_registered_path() {
    // On macOS the temp folder is under /var, a symlink to /private/var: events still name
    // the path as registered.
    let dir = tempfile::tempdir().unwrap();
    let (_w, rx) = watch(dir.path(), RecursiveMode::Recursive);

    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let file = sub.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    expect(&rx, "the new file", |r| event_about(r, &file, |k| matches!(k, EventKind::Create(_))));

    std::fs::write(&file, "two").unwrap();
    expect(&rx, "the write", |r| {
        event_about(r, &file, |k| matches!(k, EventKind::Modify(ModifyKind::Data(_))))
    });

    std::fs::remove_file(&file).unwrap();
    expect(&rx, "the removal", |r| event_about(r, &file, |k| matches!(k, EventKind::Remove(_))));
}

// inotify watches a new folder only once it sees it, so what is created in it before then
// gets no event of its own: such files are found by listing the folder.
#[test]
fn files_created_right_after_their_folder_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (_w, rx) = watch(dir.path(), RecursiveMode::Recursive);
    let mut want = BTreeSet::new();
    for batch in 0..5 {
        let deep = dir.path().join(format!("new{batch}/a/b"));
        std::fs::create_dir_all(&deep).unwrap();
        for i in 0..20 {
            let file = deep.join(format!("f{i}"));
            std::fs::write(&file, "x").unwrap();
            want.insert(file);
        }
    }
    let end = Instant::now() + WAIT;
    while !want.is_empty() {
        let Some(left) = end.checked_duration_since(Instant::now()) else { break };
        let Ok(r) = rx.recv_timeout(left) else { break };
        if let Report::Event(e) = r {
            for p in &e.paths {
                want.remove(p);
            }
        }
    }
    assert!(want.is_empty(), "never reported: {want:#?}");
}

#[test]
fn removing_the_watched_folder_ends_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("watched");
    std::fs::create_dir(&root).unwrap();
    let (_w, rx) = watch(&root, RecursiveMode::Recursive);
    std::fs::remove_dir(&root).unwrap();
    expect(&rx, "the end of the watch", |r| matches!(r, Report::Gone));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("x"), "x").unwrap();
    let late = drain(&rx, Duration::from_millis(300));
    assert!(late.is_empty(), "reports after the end: {late:#?}");
}

#[test]
fn renaming_the_watched_folder_away_ends_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("watched");
    std::fs::create_dir(&root).unwrap();
    let (_w, rx) = watch(&root, RecursiveMode::Recursive);
    let moved = dir.path().join("moved");
    std::fs::rename(&root, &moved).unwrap();
    expect(&rx, "the end of the watch", |r| matches!(r, Report::Gone));
    // inotify still watches the folder at its new place; that is not reported, under either
    // name.
    std::fs::write(moved.join("x"), "x").unwrap();
    let late = drain(&rx, Duration::from_millis(300));
    assert!(late.is_empty(), "reports after the end: {late:#?}");
}

#[test]
fn a_watched_file_survives_atomic_saves_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("watched.txt");
    std::fs::write(&file, "0").unwrap();
    let (_w, rx) = watch(&file, RecursiveMode::Recursive);
    for i in 1..=3 {
        // How editors and `sed -i` save: a temp file renamed over the watched one.
        let tmp = dir.path().join(".watched.txt.tmp");
        std::fs::write(&tmp, i.to_string()).unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        expect(&rx, &format!("atomic save {i}"), |r| about(r, &file));
        drain(&rx, Duration::from_millis(100));
    }
    std::fs::remove_file(&file).unwrap();
    expect(&rx, "the delete", |r| event_about(r, &file, |k| matches!(k, EventKind::Remove(_))));
    drain(&rx, Duration::from_millis(100));
    std::fs::write(&file, "back").unwrap();
    expect(&rx, "the file created again", |r| about(r, &file));
    drain(&rx, Duration::from_millis(100));

    // A sibling whose name starts with the file's is not the file.
    std::fs::write(dir.path().join("watched.txt.bak"), "x").unwrap();
    std::fs::write(&file, "last").unwrap();
    expect(&rx, "a write after all that", |r| about(r, &file));
    let rest = drain(&rx, Duration::from_millis(300));
    let all: Vec<&PathBuf> = rest
        .iter()
        .filter_map(|r| if let Report::Event(e) = r { Some(&e.paths) } else { None })
        .flatten()
        .collect();
    assert!(all.iter().all(|p| **p == file), "only the file is reported: {all:?}");
    assert!(!rest.iter().any(|r| matches!(r, Report::Gone)), "{rest:#?}");
}

#[test]
fn a_missing_path_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let res = fw_watch::watch(&dir.path().join("nope"), RecursiveMode::Recursive, |_| {});
    assert_eq!(res.err(), Some(Error::NotFound));
}

#[test]
fn a_non_recursive_watch_skips_nested_changes() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (_w, rx) = watch(dir.path(), RecursiveMode::NonRecursive);
    let nested = sub.join("deep.txt");
    std::fs::write(&nested, "x").unwrap();
    let top = dir.path().join("top.txt");
    std::fs::write(&top, "x").unwrap();
    expect(&rx, "the top-level file", |r| about(r, &top));
    let late = drain(&rx, Duration::from_millis(300));
    assert!(!late.iter().any(|r| about(r, &nested)), "{late:#?}");
}

#[test]
fn watches_of_one_path_are_independent_and_never_hang() {
    let dir = tempfile::tempdir().unwrap();
    // notify's FSEvents watcher could hang in quick watch/unwatch sequences (notify #1013).
    let start = Instant::now();
    for _ in 0..10 {
        drop(watch(dir.path(), RecursiveMode::Recursive));
    }
    let (kept, kept_rx) = watch(dir.path(), RecursiveMode::Recursive);
    let (dropped, dropped_rx) = watch(dir.path(), RecursiveMode::NonRecursive);
    // A hang never ends, so the bound is generous: it allows slow hosts. (On one Mac, binaries
    // run from cargo's target/debug/deps took ~250 ms per FSEvents stream start and stop, and the
    // same binary copied elsewhere ~0.5 ms; the service is unaffected.)
    assert!(start.elapsed() < 6 * WAIT, "12 watches took {:?}", start.elapsed());

    let first = dir.path().join("first.txt");
    std::fs::write(&first, "x").unwrap();
    expect(&kept_rx, "the change, by one watch", |r| about(r, &first));
    expect(&dropped_rx, "and by the other", |r| about(r, &first));

    drop(dropped);
    let second = dir.path().join("second.txt");
    std::fs::write(&second, "x").unwrap();
    expect(&kept_rx, "a change after the other watch stopped", |r| about(r, &second));
    let after = drain(&dropped_rx, Duration::from_millis(300));
    assert!(!after.iter().any(|r| about(r, &second)), "a dropped watch reports: {after:#?}");
    drop(kept);
}

#[test]
fn dropping_a_watch_ends_its_reports() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let paths: Vec<PathBuf> = (0..5).map(|i| dir.path().join(format!("d{i}"))).collect();
    let watches: Vec<Watch> = paths
        .iter()
        .map(|p| {
            std::fs::create_dir(p).unwrap();
            let (tx, dropped) = (tx.clone(), Arc::clone(&dropped));
            let handler = move |r| drop(tx.send((dropped.load(Ordering::SeqCst), r)));
            fw_watch::watch(p, RecursiveMode::Recursive, handler).unwrap()
        })
        .collect();
    drop(tx);
    drop(watches);
    dropped.store(true, Ordering::SeqCst);
    // No handler call starts after the drops returned (a running one finishes first), so none
    // sees `dropped`; reports sent before may still be queued. The handlers (and their senders)
    // are freed, on macOS shortly after (FSEvents frees a stream's context asynchronously).
    std::fs::write(paths[0].join("x"), "x").unwrap();
    let end = Instant::now() + Duration::from_millis(500);
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok((false, _)) => {}
            Ok((true, r)) => panic!("handler called after the drop: {r:?}"),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < end => {}
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("a handler outlived its watch"),
        }
    }
}

/// Gives a folder its permissions back when dropped, so its temp folder can be removed.
#[cfg(target_os = "linux")]
struct Unlock(PathBuf);

#[cfg(target_os = "linux")]
impl Drop for Unlock {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

// inotify needs read permission on what it watches. A file in a folder that can be entered but
// not listed (such as Debian's /etc/ssl/private) is watched itself: its changes are reported,
// and replacing or deleting it ends the watch.
#[cfg(target_os = "linux")]
#[test]
fn a_file_in_a_folder_that_cant_be_listed_is_watched_itself() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let file = locked.join("f");
    std::fs::write(&file, "0").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o311)).unwrap();
    let _unlock = Unlock(locked.clone());
    if std::fs::read_dir(&locked).is_ok() {
        return; // root can list any folder: nothing to fall back from
    }

    let (w, rx) = watch(&file, RecursiveMode::NonRecursive);
    assert!(w.caveat().is_some_and(|c| c.contains("can't be listed")), "{:?}", w.caveat());
    std::fs::write(&file, "1").unwrap();
    expect(&rx, "a write", |r| about(r, &file));
    std::fs::remove_file(&file).unwrap();
    expect(&rx, "the end of the watch", |r| matches!(r, Report::Gone));

    // A file whose folder can be listed is watched through it, as usual.
    let open = dir.path().join("open.txt");
    std::fs::write(&open, "0").unwrap();
    let (w, _rx) = watch(&open, RecursiveMode::NonRecursive);
    assert_eq!(w.caveat(), None);
}

/// inotify instances this process has open, and its threads named `notify-rs inotify loop`
/// and `fw-watch lister` (Linux keeps 15 bytes of a thread's name).
#[cfg(target_os = "linux")]
fn inotify_use() -> (usize, usize, usize) {
    let instances = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter(|target| target.as_os_str() == "anon_inode:inotify")
        .count();
    let names: Vec<String> = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .collect();
    let threads = |name: &str| names.iter().filter(|n| n.trim_end() == name).count();
    (instances, threads("notify-rs inoti"), threads("fw-watch lister"))
}

// The default per-user limit is 128 instances (fs.inotify.max_user_instances), shared with
// every other program: firewhen uses one, and two threads, however many watches.
#[cfg(target_os = "linux")]
#[test]
fn all_watches_share_one_inotify_instance() {
    let dir = tempfile::tempdir().unwrap();
    let watches: Vec<Watch> = (0..50)
        .map(|i| {
            let p = dir.path().join(format!("d{i}"));
            std::fs::create_dir(&p).unwrap();
            fw_watch::watch(&p, RecursiveMode::Recursive, |_| {}).unwrap()
        })
        .collect();
    // Another test's watcher that just stopped may end a moment later.
    let end = Instant::now() + WAIT;
    while inotify_use() != (1, 1, 1) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(inotify_use(), (1, 1, 1), "(instances, inotify threads, listers)");
    drop(watches);
}
