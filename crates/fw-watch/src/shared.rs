//! One notify watcher for the whole process (inotify on Linux), shared by every watch.
//!
//! notify keeps one OS watch per path it watches (and per folder below a recursive one); this
//! module registers each watch's path with it and hands every event to the watches it concerns,
//! by path:
//! - a folder watch gets the paths at and below its folder (its direct entries only, when not
//!   recursive);
//! - a file watch has notify watch the file's folder (not recursive) and gets only the file's
//!   own events. inotify watches inodes: watching the file itself would follow the old file
//!   after an atomic save (a rename over it), and lose it after a delete. inotify also needs
//!   read permission on what it watches, so a file in a folder that can be entered but not
//!   listed (such as Debian's `/etc/ssl/private`) is watched itself, and its replacement or
//!   removal ends the watch.
//!
//! notify reports nothing about files created in a new folder before it watched that folder.
//! So a new folder below a recursive watch is listed, by the lister thread, once notify watches
//! it: the lister first makes a round trip through notify's event loop, which watches a new
//! folder in the same turn that reports it.
//!
//! notify's watcher and the lister start with the first watch and stop after the last one.
//!
//! Locks: `routes` is held while delivering, so a dropped watch's handler is never called
//! afterwards. Nothing holding it calls into notify or takes `registry`: notify's thread may be
//! waiting for `routes` (to deliver) while the holder of `registry` waits for notify's thread.

use crate::{Error, Handler, Report, call};
use notify::event::{CreateKind, Flag, ModifyKind, RenameMode};
use notify::{Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};

/// Entries reported per new folder; past this, a rescan is reported for the folder.
const LIST_MAX: usize = 1_000;
/// New folders waiting for the lister; past this, a rescan is reported for the folder.
const LIST_QUEUE: usize = 256;

static SHARED: Shared = Shared {
    registry: Mutex::new(Registry { watcher: None, generation: 0, users: BTreeMap::new() }),
    routes: Mutex::new(Routes { generation: 0, next_id: 0, list: Vec::new() }),
};

struct Shared {
    registry: Mutex<Registry>,
    routes: Mutex<Routes>,
}

/// notify's watcher, and the watches using each path it watches.
struct Registry {
    watcher: Option<RecommendedWatcher>,
    /// Counts watcher starts: events from an earlier watcher are dropped.
    generation: u64,
    /// Path registered with notify → the watches using it, each with whether it needs it
    /// recursive.
    users: BTreeMap<PathBuf, Vec<(u64, bool)>>,
}

/// The watches, as event routes.
struct Routes {
    /// The running watcher's generation.
    generation: u64,
    next_id: u64,
    list: Vec<Route>,
}

struct Route {
    id: u64,
    /// The watched path, as events name it.
    root: PathBuf,
    scope: Scope,
    handler: Handler,
    /// Reported `Gone`: delivers nothing more.
    gone: bool,
}

enum Scope {
    /// A folder and everything below it.
    Tree,
    /// A folder and its direct entries.
    Dir,
    /// A file, as `name` in `dir` (for a symlink: the file it names), reported as the root.
    File { dir: PathBuf, name: OsString },
    /// A file watched itself, because its folder can't be listed (for a symlink: the file it
    /// names), reported as the root. inotify follows the file's inode: replacing, removing or
    /// moving the file ends the watch.
    Itself { file: PathBuf },
}

/// A watch: its route, and the path it registered with notify.
pub(crate) struct Watch {
    id: u64,
    watched: PathBuf,
    /// A file watched itself (`Scope::Itself`).
    itself: bool,
}

impl Watch {
    pub(crate) fn caveat(&self) -> Option<&'static str> {
        self.itself.then_some(
            "its folder can't be listed, so the file itself is watched: replacing or deleting \
             it ends the watch",
        )
    }
}

pub(crate) fn watch(root: PathBuf, mode: RecursiveMode, handler: Handler) -> Result<Watch, Error> {
    let scope = match std::fs::metadata(&root).map_err(Error::io)?.is_dir() {
        true if mode == RecursiveMode::Recursive => Scope::Tree,
        true => Scope::Dir,
        false => {
            let file = match std::fs::symlink_metadata(&root).map_err(Error::io)?.is_symlink() {
                true => std::fs::canonicalize(&root).map_err(Error::io)?,
                false => root.clone(),
            };
            match (file.parent(), file.file_name()) {
                (Some(dir), Some(name)) => {
                    Scope::File { dir: dir.to_path_buf(), name: name.to_os_string() }
                }
                _ => return Err(Error::Other(format!("{} has no folder", file.display()))),
            }
        }
    };
    let route = Route { id: 0, root, scope, handler, gone: false };
    let (e, mut route) = match add(route)? {
        Ok(w) => return Ok(w),
        Err(refused) => refused,
    };
    let file = match &route.scope {
        Scope::File { dir, name } if denied(&e) => dir.join(name),
        _ => return Err(e.into()),
    };
    route.scope = Scope::Itself { file };
    add(route)?.map_err(|(e, _)| e.into())
}

/// Registers `route` with notify, starting notify's watcher if needed. The outer error: the
/// watcher could not start; the inner one: notify refused the path, with the route back.
fn add(route: Route) -> Result<Result<Watch, (notify::Error, Route)>, Error> {
    let watched = route.watched().to_path_buf();
    let recursive = matches!(route.scope, Scope::Tree);
    let itself = matches!(route.scope, Scope::Itself { .. });

    let mut registry = SHARED.registry.lock();
    registry.start()?;
    let id = SHARED.routes.lock().add(route);
    let users = registry.users.entry(watched.clone()).or_default();
    users.push((id, recursive));
    let mode = mode_of(users);
    // Always registered again: a folder that was removed and is back gets a new OS watch, and
    // the walk adds the subfolders an earlier one could not watch.
    let res = registry.watcher.as_mut().expect("started above").watch(&watched, mode);
    drop(registry);
    Ok(match res {
        Ok(()) => Ok(Watch { id, watched, itself }),
        // Unregistering it releases what a failed walk watched.
        Err(e) => Err((e, remove(id, &watched).expect("added above"))),
    })
}

/// notify was refused permission (inotify: no read permission on the path).
fn denied(e: &notify::Error) -> bool {
    matches!(&e.kind, notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Recursive if any user needs it.
fn mode_of(users: &[(u64, bool)]) -> RecursiveMode {
    match users.iter().any(|&(_, recursive)| recursive) {
        true => RecursiveMode::Recursive,
        false => RecursiveMode::NonRecursive,
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        drop(remove(self.id, &self.watched));
    }
}

/// Unregisters the watch `id` of the path `watched`, and returns its route.
fn remove(id: u64, watched: &Path) -> Option<Route> {
    // From here on its handler is never called (delivering holds this lock).
    let route = {
        let mut routes = SHARED.routes.lock();
        let i = routes.list.iter().position(|r| r.id == id);
        i.map(|i| routes.list.remove(i))
    };
    let mut guard = SHARED.registry.lock();
    let registry = &mut *guard;
    let Some(users) = registry.users.get_mut(watched) else { return route };
    let before = mode_of(users);
    users.retain(|&(user, _)| user != id);
    let Some(watcher) = registry.watcher.as_mut() else { return route };
    // Errors are ignored: notify has already dropped the OS watch of a path that went.
    if users.is_empty() {
        registry.users.remove(watched);
        let _ = watcher.unwatch(watched);
    } else if mode_of(users) != before {
        let _ = watcher.watch(watched, mode_of(users));
    }
    if registry.users.is_empty() {
        // notify's thread stops, and with it the lister.
        registry.watcher = None;
    }
    route
}

impl Registry {
    /// Starts notify's watcher and the lister, unless they run.
    fn start(&mut self) -> Result<(), Error> {
        if self.watcher.is_some() {
            return Ok(());
        }
        let generation = self.generation + 1;
        let (to_lister, folders) = mpsc::sync_channel(LIST_QUEUE);
        let config = notify::Config::default().with_event_kinds(EventKindMask::CORE);
        let watcher =
            RecommendedWatcher::new(move |res| SHARED.deliver(generation, res, &to_lister), config)
                .map_err(start_error)?;
        std::thread::Builder::new()
            .name("fw-watch lister".into())
            .spawn(move || list_new_folders(generation, folders))
            .map_err(|e| Error::Other(format!("cannot start the folder lister: {e}")))?;
        self.generation = generation;
        SHARED.routes.lock().generation = generation;
        self.watcher = Some(watcher);
        Ok(())
    }
}

/// notify's watcher could not start: on Linux, almost always the inotify instance limit.
fn start_error(e: notify::Error) -> Error {
    let hint = match cfg!(target_os = "linux") {
        true => " (per-user limit: sysctl fs.inotify.max_user_instances)",
        false => "",
    };
    Error::Other(format!("cannot start the file watcher: {}{hint}", Error::from(e)))
}

impl Shared {
    /// notify's handler, on its thread.
    fn deliver(&self, generation: u64, res: notify::Result<Event>, lister: &SyncSender<PathBuf>) {
        let mut routes = self.routes.lock();
        if routes.generation != generation {
            return;
        }
        let Some(folder) = routes.deliver(res) else { return };
        if let Err(TrySendError::Full(folder)) = lister.try_send(folder) {
            routes.rescan(&folder);
        }
    }
}

/// The lister thread: lists each new folder once notify watches it. Ends when notify's watcher
/// stops (its thread drops the sender).
fn list_new_folders(generation: u64, folders: Receiver<PathBuf>) {
    for folder in folders {
        {
            let registry = SHARED.registry.lock();
            let Some(watcher) = registry.watcher.as_ref() else { return };
            if registry.generation != generation {
                return;
            }
            // A round trip through notify's event loop, which answers only after the turn that
            // reported `folder`, in which it watched `folder`: from now on, what is created in
            // it is reported as usual, and what was created before is listed below.
            let _ = watcher.watched_paths();
        }
        let (entries, more) = list(&folder);
        let routes = SHARED.routes.lock();
        if routes.generation != generation {
            return;
        }
        routes.listed(&folder, &entries, more);
    }
}

/// A folder's entries (at most `LIST_MAX`), and whether there were more.
fn list(folder: &Path) -> (Vec<(PathBuf, CreateKind)>, bool) {
    let Ok(dir) = std::fs::read_dir(folder) else { return (Vec::new(), false) };
    let mut entries = Vec::new();
    for entry in dir.flatten() {
        if entries.len() == LIST_MAX {
            return (entries, true);
        }
        let kind = match entry.file_type() {
            Ok(t) if t.is_dir() => CreateKind::Folder,
            Ok(t) if t.is_file() => CreateKind::File,
            _ => CreateKind::Other,
        };
        entries.push((entry.path(), kind));
    }
    (entries, false)
}

impl Routes {
    fn add(&mut self, mut route: Route) -> u64 {
        self.next_id += 1;
        route.id = self.next_id;
        self.list.push(route);
        self.next_id
    }

    fn live(&self) -> impl Iterator<Item = &Route> {
        self.list.iter().filter(|r| !r.gone)
    }

    /// Hands an event or error to the watches it concerns. Returns a new folder to list.
    fn deliver(&mut self, res: notify::Result<Event>) -> Option<PathBuf> {
        let event = match res {
            Ok(event) => event,
            Err(mut e) => {
                let paths = std::mem::take(&mut e.paths);
                let error = Error::from(e);
                for r in
                    self.live().filter(|r| paths.is_empty() || paths.iter().any(|p| r.concerns(p)))
                {
                    call(&r.handler, Report::Error(error.clone()));
                }
                return None;
            }
        };
        for r in self.list.iter_mut().filter(|r| !r.gone) {
            if r.ended_by(&event) {
                r.gone = true;
                call(&r.handler, Report::Gone);
                continue;
            }
            // No paths (lost events): it may concern every watch.
            if event.paths.is_empty() {
                call(&r.handler, Report::Event(event.clone()));
                continue;
            }
            let mut paths: Vec<PathBuf> = Vec::new();
            for p in event.paths.iter().filter_map(|p| r.reported(p)) {
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
            if !paths.is_empty() {
                let attrs = event.attrs.clone();
                call(&r.handler, Report::Event(Event { kind: event.kind, paths, attrs }));
            }
        }
        match (event.kind, event.paths.as_slice()) {
            (EventKind::Create(CreateKind::Folder), [folder])
                if self.live().any(|r| r.lists(folder)) =>
            {
                Some(folder.clone())
            }
            _ => None,
        }
    }

    /// Reports what the lister found in a new folder.
    fn listed(&self, folder: &Path, entries: &[(PathBuf, CreateKind)], more: bool) {
        for r in self.live().filter(|r| r.lists(folder)) {
            for (path, kind) in entries {
                let event = Event::new(EventKind::Create(*kind)).add_path(path.clone());
                call(&r.handler, Report::Event(event));
            }
        }
        if more {
            self.rescan(folder);
        }
    }

    /// Tells the watches that list `folder` that what it holds is not known.
    fn rescan(&self, folder: &Path) {
        let event =
            Event::new(EventKind::Other).add_path(folder.to_path_buf()).set_flag(Flag::Rescan);
        for r in self.live().filter(|r| r.lists(folder)) {
            call(&r.handler, Report::Event(event.clone()));
        }
    }
}

impl Route {
    /// The path registered with notify.
    fn watched(&self) -> &Path {
        match &self.scope {
            Scope::File { dir, .. } => dir,
            Scope::Itself { file } => file,
            Scope::Tree | Scope::Dir => &self.root,
        }
    }

    /// `path` as this watch reports it, if it covers it.
    fn reported(&self, path: &Path) -> Option<PathBuf> {
        match &self.scope {
            Scope::Tree => path.starts_with(&self.root).then(|| path.to_path_buf()),
            Scope::Dir => (path == self.root || path.parent() == Some(self.root.as_path()))
                .then(|| path.to_path_buf()),
            Scope::File { dir, name } => (path.parent() == Some(dir.as_path())
                && path.file_name() == Some(name.as_os_str()))
            .then(|| self.root.clone()),
            Scope::Itself { file } => (path == file).then(|| self.root.clone()),
        }
    }

    /// Whether an error about `path` concerns this watch.
    fn concerns(&self, path: &Path) -> bool {
        path == self.watched() || self.reported(path).is_some()
    }

    /// Whether `event` ends the watch: its folder (or the file watched itself) removed, or
    /// renamed away (inotify would go on watching it at its new place, under the old name).
    fn ended_by(&self, event: &Event) -> bool {
        let away = matches!(
            event.kind,
            EventKind::Remove(_)
                | EventKind::Modify(ModifyKind::Name(
                    RenameMode::From | RenameMode::Both | RenameMode::Any
                ))
        );
        away && event.paths.first().is_some_and(|p| p == self.watched())
    }

    /// Whether a new folder at `folder` is listed for this watch.
    fn lists(&self, folder: &Path) -> bool {
        matches!(self.scope, Scope::Tree) && folder != self.root && folder.starts_with(&self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Log = Arc<Mutex<Vec<Report>>>;

    fn route(root: &str, scope: Scope) -> (Route, Log) {
        let log = Log::default();
        let to = Arc::clone(&log);
        let handler: Handler = Box::new(move |r| to.lock().push(r));
        (Route { id: 0, root: PathBuf::from(root), scope, handler, gone: false }, log)
    }

    fn file(dir: &str, name: &str) -> Scope {
        Scope::File { dir: PathBuf::from(dir), name: name.into() }
    }

    fn routes(list: Vec<Route>) -> Routes {
        let mut routes = Routes { generation: 1, next_id: 0, list: Vec::new() };
        for r in list {
            routes.add(r);
        }
        routes
    }

    fn ev(kind: EventKind, paths: &[&str]) -> notify::Result<Event> {
        Ok(Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: Default::default(),
        })
    }

    /// One line per report since the last call: its paths, `gone`, `rescan <paths>` or
    /// `error: <text>`.
    fn seen(log: &Log) -> Vec<String> {
        let reports = std::mem::take(&mut *log.lock());
        reports
            .iter()
            .map(|r| match r {
                Report::Event(e) => {
                    let paths: Vec<_> = e.paths.iter().map(|p| p.display().to_string()).collect();
                    match e.need_rescan() {
                        true => format!("rescan {}", paths.join(" ")),
                        false => paths.join(" "),
                    }
                }
                Report::Gone => "gone".into(),
                Report::Error(e) => format!("error: {e}"),
            })
            .collect()
    }

    const CREATE: EventKind = EventKind::Create(CreateKind::File);
    const RENAME: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::Both));

    #[test]
    fn events_go_to_the_watches_covering_their_paths() {
        let (tree, tree_log) = route("/w", Scope::Tree);
        let (dir, dir_log) = route("/w", Scope::Dir);
        let (f, file_log) = route("/w/f.txt", file("/w", "f.txt"));
        // A symlink: the file it names, reported under the link.
        let (link, link_log) = route("/home/f.txt", file("/w", "real.txt"));
        let (other, other_log) = route("/other", Scope::Tree);
        let mut r = routes(vec![tree, dir, f, link, other]);

        r.deliver(ev(CREATE, &["/w/a"]));
        r.deliver(ev(CREATE, &["/w/sub/b"]));
        assert_eq!(seen(&tree_log), ["/w/a", "/w/sub/b"]);
        assert_eq!(seen(&dir_log), ["/w/a"], "direct entries only");
        assert!(seen(&file_log).is_empty() && seen(&other_log).is_empty());

        // An atomic save: a temp file renamed over the watched one.
        r.deliver(ev(RENAME, &["/w/.f.txt.tmp", "/w/f.txt"]));
        assert_eq!(seen(&file_log), ["/w/f.txt"]);
        assert_eq!(seen(&tree_log), ["/w/.f.txt.tmp /w/f.txt"]);
        r.deliver(ev(EventKind::Remove(notify::event::RemoveKind::File), &["/w/f.txt"]));
        r.deliver(ev(CREATE, &["/w/f.txt"]));
        assert_eq!(seen(&file_log), ["/w/f.txt", "/w/f.txt"], "deleted and back: still watched");
        r.deliver(ev(EventKind::Modify(ModifyKind::Any), &["/w/real.txt"]));
        assert_eq!(seen(&link_log), ["/home/f.txt"]);
        // The folder's own metadata is not the file's.
        r.deliver(ev(EventKind::Modify(ModifyKind::Any), &["/w"]));
        assert!(seen(&file_log).is_empty());
    }

    #[test]
    fn removing_or_renaming_the_watched_folder_ends_the_watch() {
        let (tree, tree_log) = route("/w", Scope::Tree);
        let (f, file_log) = route("/v/f.txt", file("/v", "f.txt"));
        let (dir, dir_log) = route("/u", Scope::Dir);
        let mut r = routes(vec![tree, f, dir]);
        r.deliver(ev(EventKind::Remove(notify::event::RemoveKind::Folder), &["/w"]));
        r.deliver(ev(CREATE, &["/w/x"]));
        assert_eq!(seen(&tree_log), ["gone"], "nothing after gone");
        r.deliver(ev(EventKind::Modify(ModifyKind::Name(RenameMode::From)), &["/v"]));
        assert_eq!(seen(&file_log), ["gone"], "a file watch ends with its folder");
        r.deliver(ev(RENAME, &["/elsewhere", "/u"]));
        assert_eq!(seen(&dir_log), ["/u"], "renamed onto: still watched");
        r.deliver(ev(RENAME, &["/u", "/t"]));
        assert_eq!(seen(&dir_log), ["gone"]);
    }

    #[test]
    fn a_file_watched_itself_ends_with_the_file() {
        let itself = |file: &str| Scope::Itself { file: PathBuf::from(file) };
        // A symlink: the file it names, reported under the link.
        let (a, a_log) = route("/home/a", itself("/d/a"));
        let (b, b_log) = route("/d/b", itself("/d/b"));
        let mut r = routes(vec![a, b]);
        r.deliver(ev(EventKind::Modify(ModifyKind::Any), &["/d/a"]));
        r.deliver(ev(CREATE, &["/d/ab"]));
        assert_eq!(seen(&a_log), ["/home/a"]);
        // inotify reports the file's own removal (the last link gone) and move.
        r.deliver(ev(EventKind::Remove(notify::event::RemoveKind::File), &["/d/a"]));
        r.deliver(ev(EventKind::Modify(ModifyKind::Name(RenameMode::From)), &["/d/b"]));
        r.deliver(ev(EventKind::Modify(ModifyKind::Any), &["/d/a"]));
        assert_eq!(seen(&a_log), ["gone"]);
        assert_eq!(seen(&b_log), ["gone"]);
    }

    #[test]
    fn lost_events_reach_every_live_watch() {
        let (a, a_log) = route("/a", Scope::Tree);
        let (b, b_log) = route("/b/f", file("/b", "f"));
        let (c, c_log) = route("/c", Scope::Dir);
        let mut r = routes(vec![a, b, c]);
        r.deliver(ev(EventKind::Remove(notify::event::RemoveKind::Folder), &["/c"]));
        seen(&c_log);
        r.deliver(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
        assert_eq!(seen(&a_log), ["rescan "]);
        assert_eq!(seen(&b_log), ["rescan "]);
        assert!(seen(&c_log).is_empty());
    }

    #[test]
    fn new_folders_below_a_recursive_watch_are_listed() {
        let folder = EventKind::Create(CreateKind::Folder);
        let (tree, tree_log) = route("/w", Scope::Tree);
        let (dir, dir_log) = route("/d", Scope::Dir);
        let mut r = routes(vec![tree, dir]);
        assert_eq!(r.deliver(ev(folder, &["/w/new"])), Some(PathBuf::from("/w/new")));
        assert_eq!(r.deliver(ev(folder, &["/d/new"])), None, "not recursive: nothing to list");
        assert_eq!(r.deliver(ev(folder, &["/w"])), None, "the root itself");
        seen(&tree_log);
        let entries = [(PathBuf::from("/w/new/a"), CreateKind::File)];
        r.listed(Path::new("/w/new"), &entries, true);
        assert_eq!(seen(&tree_log), ["/w/new/a", "rescan /w/new"]);
        assert!(seen(&dir_log).iter().all(|l| l == "/d/new"));
    }

    #[test]
    fn errors_go_to_the_watches_they_concern() {
        let (a, a_log) = route("/a", Scope::Tree);
        let (b, b_log) = route("/b", Scope::Tree);
        let mut r = routes(vec![a, b]);
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path("/a/sub".into());
        r.deliver(Err(limit));
        assert_eq!(seen(&a_log), [format!("error: {}", Error::Limit)]);
        assert!(seen(&b_log).is_empty());
        r.deliver(Err(notify::Error::generic("broken")));
        assert_eq!(seen(&a_log), ["error: broken"]);
        assert_eq!(seen(&b_log), ["error: broken"]);
    }
}
