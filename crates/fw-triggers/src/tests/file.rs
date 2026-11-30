//! File triggers: native events, polling, batching, paths that appear later.

use super::*;
use fw_core::event::WakeKind;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn paths(e: &Event) -> Vec<String> {
    e.data["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect()
}

fn names(events: &[Event]) -> BTreeSet<String> {
    events
        .iter()
        .flat_map(paths)
        .filter_map(|p| Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect()
}

fn file_trigger(root: &Path, poll: Option<Duration>) -> Arc<CompiledTrigger> {
    Arc::new(trig("inbox", WakeSource::File { paths: vec![root.to_path_buf()], poll }))
}

/// Makes probe folders until the trigger reports one, then waits for the wake that names the
/// last: `apply` returns before the trigger's task has started its watch, and a watch reports
/// only changes made after it starts. A watch that reported one probe reports every later one,
/// in order, so once the last is reported, no probe wake is still to come. (A folder, not a
/// file: making one is a single change.)
async fn until_watching(h: &mut H, root: &Path) {
    for i in 0..50 {
        let probe = format!("probe-{i}");
        std::fs::create_dir(root.join(&probe)).unwrap();
        if let Some(e) = h.event(ms(200)).await {
            if !names(std::slice::from_ref(&e)).contains(&probe) {
                until_wake_naming(h, &probe).await;
            }
            return;
        }
    }
    panic!("the watch on {} never started", root.display());
}

async fn writes_become_batched_wakes(mut h: H, root: PathBuf, poll: Option<Duration>) {
    h.host.apply(vec![file_trigger(&root, poll)]);
    until_watching(&mut h, &root).await;
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("a.txt"), "1").unwrap();
    std::fs::write(root.join("sub/b.txt"), "2").unwrap();
    let first = h.event(ms(3000)).await.expect("file wake");
    let mut got = vec![first];
    got.extend(h.events_for(ms(400)).await);
    assert!(got.iter().all(|e| e.kind == WakeKind::File));
    for e in &got {
        let p = paths(e);
        let mut sorted = p.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(p, sorted, "paths sorted and deduplicated");
    }
    let n = names(&got);
    assert!(n.contains("a.txt") && n.contains("b.txt"), "recursive, both files reported: {n:?}");
    assert!(got.len() <= 2, "writes in one burst are batched, got {} wakes", got.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_events() {
    let (_dir, root) = temp_root();
    writes_become_batched_wakes(harness(), root, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_per_trigger() {
    let (_dir, root) = temp_root();
    writes_become_batched_wakes(harness(), root, Some(ms(100))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_from_settings() {
    let (_dir, root) = temp_root();
    let settings = TriggerSettings { file_watch: FileWatchMode::Poll, ..native() };
    writes_become_batched_wakes(harness_with(settings, StateStore::default()), root, None).await;
}

/// Waits up to 3 s for a wake that names a file called `name`, skipping others.
async fn until_wake_naming(h: &mut H, name: &str) {
    let deadline = tokio::time::Instant::now() + ms(3000);
    let mut others = Vec::new();
    while let Ok(Some(e)) = tokio::time::timeout_at(deadline, h.events.recv()).await {
        if names(std::slice::from_ref(&e)).contains(name) {
            return;
        }
        others.push(paths(&e));
    }
    panic!("no wake naming {name}; other wakes: {others:?}");
}

/// A path missing at start is looked for on the clock checks (every minute in production, 50 ms
/// here), or every poll interval when polled. FSEvents can report the path's own creation after
/// the watch started, as a wake of its own (FSEvents numbers a change a moment after it is made,
/// which can be after the watch took its starting point).
async fn missing_path_is_watched_once_it_exists(poll: Option<Duration>) {
    let (_dir, root) = temp_root();
    let later = root.join("later");
    let mut h = harness();
    h.host.apply(vec![file_trigger(&later, poll)]);
    tokio::time::sleep(ms(200)).await;
    let err = h.status_of("inbox").error.expect("missing path reported");
    let retry = match poll {
        Some(_) => "(retrying every 100ms)",
        None => "(retrying every minute)",
    };
    assert!(err.contains("cannot watch") && err.contains("later") && err.contains(retry), "{err}");
    std::fs::create_dir(&later).unwrap();
    let deadline = tokio::time::Instant::now() + ms(3000);
    while h.status_of("inbox").error.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "path never armed");
        tokio::time::sleep(ms(20)).await;
    }
    tokio::time::sleep(ms(200)).await;
    std::fs::write(later.join("x.txt"), "1").unwrap();
    until_wake_naming(&mut h, "x.txt").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_native_path_is_watched_once_it_exists() {
    missing_path_is_watched_once_it_exists(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_polled_path_is_polled_once_it_exists() {
    missing_path_is_watched_once_it_exists(Some(ms(100))).await;
}

// Editors and `sed -i` save by renaming a temp file over the old one. inotify watches inodes,
// so a watched file is watched through its folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_saves_of_a_watched_file_keep_waking() {
    let (_dir, root) = temp_root();
    let file = root.join("watched.txt");
    std::fs::write(&file, "0").unwrap();
    let mut h = harness();
    h.host.apply(vec![file_trigger(&file, None)]);
    let mut watching = false;
    for _ in 0..50 {
        std::fs::write(&file, "probe").unwrap();
        if h.event(ms(200)).await.is_some() {
            watching = true;
            break;
        }
    }
    assert!(watching, "the watch on {} never started", file.display());
    let _ = h.events_for(ms(300)).await;
    for i in 1..=3 {
        let tmp = root.join(".watched.txt.tmp");
        std::fs::write(&tmp, i.to_string()).unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        let e = h.event(ms(3000)).await.unwrap_or_else(|| panic!("no wake for save {i}"));
        assert_eq!(paths(&e), [file.to_string_lossy()]);
        let _ = h.events_for(ms(300)).await;
    }
    assert_eq!(h.status_of("inbox").error, None);
}

/// Waits until the trigger's status satisfies `want`.
async fn until_status(h: &H, what: &str, want: impl Fn(Option<&str>) -> bool) {
    let deadline = tokio::time::Instant::now() + ms(3000);
    loop {
        let error = h.status_of("inbox").error;
        if want(error.as_deref()) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}; status: {error:?}");
        tokio::time::sleep(ms(20)).await;
    }
}

// notify's poll watcher keeps polling a path that went, and reports it missing on every scan:
// such a path stops being polled, is looked for every poll interval, and is polled again once
// back, its return reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_polled_path_that_goes_is_watched_again_once_back() {
    let (_dir, root) = temp_root();
    let watched = root.join("w");
    std::fs::create_dir(&watched).unwrap();
    let mut h = harness();
    h.host.apply(vec![file_trigger(&watched, Some(ms(50)))]);
    until_watching(&mut h, &watched).await;
    std::fs::remove_dir_all(&watched).unwrap();
    let gone = |e: Option<&str>| {
        e.is_some_and(|e| e.contains("cannot watch") && e.contains("no such file or folder"))
    };
    until_status(&h, "the path is missing", gone).await;
    let _ = h.events_for(ms(200)).await;
    std::fs::create_dir(&watched).unwrap();
    let back = h.events_for(ms(1000)).await;
    let root = [watched.to_string_lossy()];
    assert!(back.iter().any(|e| paths(e) == root), "its return is reported: {back:?}");
    until_status(&h, "the path is watched again", |e| e.is_none()).await;
    tokio::time::sleep(ms(200)).await;
    std::fs::write(watched.join("y.txt"), "1").unwrap();
    let mut got = h.events_for(ms(1500)).await;
    got.retain(|e| names(std::slice::from_ref(e)).contains("y.txt"));
    assert!(!got.is_empty(), "no wake after the path came back");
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

// inotify needs read permission on what it watches: a file in a folder that can be entered but
// not listed (such as Debian's /etc/ssl/private) is watched itself, and the status says what
// that misses.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_in_a_folder_that_cant_be_listed_wakes() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, root) = temp_root();
    let locked = root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let file = locked.join("cert.pem");
    std::fs::write(&file, "0").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o311)).unwrap();
    let _unlock = Unlock(locked.clone());
    if std::fs::read_dir(&locked).is_ok() {
        return; // root can list any folder: nothing to fall back from
    }
    let mut h = harness();
    h.host.apply(vec![file_trigger(&file, None)]);
    let mut woke = false;
    for _ in 0..50 {
        std::fs::write(&file, "probe").unwrap();
        if h.event(ms(200)).await.is_some() {
            woke = true;
            break;
        }
    }
    assert!(woke, "no wake for writes to {}", file.display());
    let error = h.status_of("inbox").error.unwrap_or_default();
    assert!(error.contains("can't be listed") && error.contains("cert.pem"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_root_is_watched_again_once_recreated() {
    let (_dir, root) = temp_root();
    let watched = root.join("w");
    std::fs::create_dir(&watched).unwrap();
    let mut h = harness();
    h.host.apply(vec![file_trigger(&watched, None)]);
    until_watching(&mut h, &watched).await;
    std::fs::remove_dir_all(&watched).unwrap();
    let _ = h.events_for(ms(400)).await;
    std::fs::create_dir(&watched).unwrap();
    let deadline = tokio::time::Instant::now() + ms(3000);
    while h.status_of("inbox").error.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "root never re-armed");
        tokio::time::sleep(ms(20)).await;
    }
    tokio::time::sleep(ms(300)).await;
    let _ = h.events_for(ms(200)).await;
    std::fs::write(watched.join("y.txt"), "1").unwrap();
    let mut got = h.events_for(ms(1500)).await;
    got.retain(|e| names(std::slice::from_ref(e)).contains("y.txt"));
    assert!(!got.is_empty(), "no wake after the root was recreated");
}
