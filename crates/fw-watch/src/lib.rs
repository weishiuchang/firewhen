//! Native file watching (SPEC.md §4.2, §12): the watches behind `file_watch: native`, for the
//! config folder and for file triggers.
//!
//! [`watch`] watches one path and hands what it sees to a handler as [`Report`]s, until the
//! returned [`Watch`] is dropped. Changes made after `watch` returns are reported.
//! - A watched folder reports changes at and below it (only its direct entries when not
//!   recursive), including files created in a folder right after the folder itself.
//! - A watched file reports changes to that file, including it being replaced by a rename (an
//!   atomic save) or deleted and created again. A symlink is followed to the file it names.
//!   Exception (Linux): a file in a folder that can't be listed is watched itself, so replacing
//!   or deleting it ends the watch ([`Watch::caveat`] says so).
//!
//! Platforms:
//! - **macOS:** an FSEvents stream per watch, with its callbacks on a dispatch queue (GCD), so
//!   an idle watch has no thread and never wakes. notify's FSEvents watcher instead runs a
//!   thread per watcher and wakes it every 0.5 s to check for a stop (notify 9.0.0). All of this
//!   crate's `unsafe` code is in `fsevents.rs`.
//! - **Elsewhere:** one notify watcher for the whole process (inotify on Linux: one instance and
//!   one thread, however many watches), which routes each event to the watches it concerns.
//!
//! Polling (`file_watch: poll`) is notify's poll watcher, which callers run themselves;
//! `Report::from` turns its results into reports.

#[cfg(target_os = "macos")]
mod fsevents;
#[cfg(not(target_os = "macos"))]
mod shared;

#[cfg(target_os = "macos")]
use fsevents as imp;
#[cfg(not(target_os = "macos"))]
use shared as imp;

pub use notify::RecursiveMode;
use std::fmt;
use std::path::Path;

/// What a watch reports to its handler.
#[derive(Debug, Clone)]
pub enum Report {
    /// A change at or below the watched path: notify's event, naming only paths the watch
    /// covers. An event with the rescan flag ([`notify::Event::need_rescan`]) means events were
    /// lost (the OS queue overflowed): anything at or below its path, or anywhere if it names
    /// none, may have changed.
    Event(notify::Event),
    /// The watched folder (or a watched file's folder) was removed or moved away; for a file
    /// watched itself ([`Watch::caveat`]), the file was replaced, removed or moved away. The
    /// watch reports nothing more: drop it, and watch the path again once it exists.
    Gone,
    /// Something failed that may hide changes, such as watching a new folder.
    Error(Error),
}

impl From<notify::Result<notify::Event>> for Report {
    fn from(res: notify::Result<notify::Event>) -> Self {
        match res {
            Ok(e) => Report::Event(e),
            Err(e) => Report::Error(e.into()),
        }
    }
}

/// Why a path is not watched, or not completely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The path does not exist.
    NotFound,
    /// The OS limit on file watches is reached (on Linux: inotify watches, one per folder).
    Limit,
    /// Anything else, as text.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound => f.write_str("no such file or folder"),
            Error::Limit => f.write_str(
                "the OS limit on file watches is reached (on Linux: sysctl \
                 fs.inotify.max_user_watches)",
            ),
            Error::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    fn io(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound,
            _ => Error::Other(e.to_string()),
        }
    }
}

impl From<notify::Error> for Error {
    fn from(e: notify::Error) -> Self {
        match e.kind {
            notify::ErrorKind::PathNotFound => Error::NotFound,
            notify::ErrorKind::MaxFilesWatch => Error::Limit,
            notify::ErrorKind::Io(io) => Error::io(io),
            notify::ErrorKind::Generic(s) => Error::Other(s),
            // The kind's text, without the paths (callers name the path).
            kind => Error::Other(notify::Error::new(kind).to_string()),
        }
    }
}

/// A running watch; dropping it stops it, and no handler call starts after the drop returns.
/// Never drop a watch from inside a handler: the drop waits for running handler calls.
pub struct Watch {
    imp: imp::Watch,
}

impl Watch {
    /// What this watch misses that the module docs promise, as text, if anything. On Linux, a
    /// file whose folder can't be listed (inotify needs read permission on what it watches) is
    /// watched itself, so replacing or deleting it ends the watch.
    pub fn caveat(&self) -> Option<&'static str> {
        self.imp.caveat()
    }
}

/// Watch `path` (absolute; a relative path is taken from the current directory), calling
/// `handler` with what changes, from the watcher's thread or queue, until the watch is dropped.
/// A folder is watched with its subfolders when `mode` is recursive; for a file, `mode` does
/// not matter.
pub fn watch(
    path: &Path,
    mode: RecursiveMode,
    handler: impl Fn(Report) + Send + Sync + 'static,
) -> Result<Watch, Error> {
    let root = std::path::absolute(path).map_err(Error::io)?;
    imp::watch(root, mode, Box::new(handler)).map(|imp| Watch { imp })
}

/// A watch's handler.
type Handler = Box<dyn Fn(Report) + Send + Sync>;

/// Calls `handler`; a panic must not unwind into the OS callback or the watcher's thread.
fn call(handler: &Handler, report: Report) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(report)));
}
