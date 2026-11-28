//! One FSEvents stream per watch, with its callbacks on the watch's own serial dispatch queue
//! (see the crate docs for why).
//!
//! A stream starts from the FSEvents event id taken before it was set up, so changes made in
//! between are reported too. Events are reported under the path the caller registered:
//! FSEvents reports resolved paths (`/private/var/…` for `/var/…`).
//!
//! The `unsafe` code is the FSEvents calls, which the bindings can't check, and reading the
//! arrays FSEvents passes to the callback. A stream's context is reference-counted by FSEvents
//! itself (retain and release callbacks), so it lives exactly as long as the stream; stopping a
//! stream runs on its queue, so it never overlaps a callback.

#![allow(unsafe_code)]

use crate::{Error, Handler, Report, call};
use dispatch2::{DispatchQueue, DispatchRetained};
use notify::Event;
use notify::RecursiveMode;
use notify::event::{
    CreateKind, DataChange, EventKind, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services as fs;
use std::ffi::{CStr, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Seconds FSEvents may hold events back to batch them: none.
const LATENCY: f64 = 0.0;

/// A watch: its stream.
pub(crate) struct Watch {
    _stream: Stream,
}

impl Watch {
    /// FSEvents follows paths: every watch reports what the module docs promise.
    pub(crate) fn caveat(&self) -> Option<&'static str> {
        None
    }
}

pub(crate) fn watch(root: PathBuf, mode: RecursiveMode, handler: Handler) -> Result<Watch, Error> {
    // First: the stream starts from this event, so what changes while it is set up is reported.
    // SAFETY: takes no arguments; returns the id of the latest FSEvents event.
    let since = unsafe { fs::FSEventsGetCurrentEventId() };
    let real = std::fs::canonicalize(&root).map_err(Error::io)?;
    let is_dir = std::fs::metadata(&real).map_err(Error::io)?.is_dir();
    let ctx = Ctx {
        handler,
        root,
        real,
        recursive: mode == RecursiveMode::Recursive,
        is_dir,
        gone: AtomicBool::new(false),
    };
    let queue = DispatchQueue::new("firewhen.fsevents", None);
    Ok(Watch { _stream: Stream::start(ctx, &queue, since)? })
}

/// A stream's callback context.
struct Ctx {
    handler: Handler,
    /// As the caller registered it.
    root: PathBuf,
    /// `root` resolved, as FSEvents reports it.
    real: PathBuf,
    recursive: bool,
    /// The root was a folder (else a file) when the watch started.
    is_dir: bool,
    /// Reported `Gone`: reports nothing more.
    gone: AtomicBool,
}

/// A stream handle (never null), to move onto its queue for stopping.
#[derive(Clone, Copy)]
struct RawStream(fs::FSEventStreamRef);

impl RawStream {
    // A method, so closures capture the whole (`Send`) handle, not the bare pointer.
    fn ptr(self) -> fs::FSEventStreamRef {
        self.0
    }
}

// SAFETY: a stream is a reference-counted FSEvents object; this crate uses it from one thread
// at a time: created and started by the watch's owner, stopped on the stream's own queue while
// the owner waits, then released by the owner.
unsafe impl Send for RawStream {}

/// A stream scheduled on a queue; dropping it stops and frees it.
struct Stream {
    raw: RawStream,
    queue: DispatchRetained<DispatchQueue>,
    started: bool,
}

impl Stream {
    fn start(
        ctx: Ctx,
        queue: &DispatchRetained<DispatchQueue>,
        since: fs::FSEventStreamEventId,
    ) -> Result<Self, Error> {
        let Some(real) = ctx.real.to_str() else {
            return Err(Error::Other("FSEvents needs a UTF-8 path".into()));
        };
        let paths = CFArray::from_retained_objects(&[CFString::from_str(real)]);
        let info = Arc::into_raw(Arc::new(ctx));
        let mut context = fs::FSEventStreamContext {
            version: 0,
            info: info.cast_mut().cast(),
            retain: Some(retain_ctx),
            release: Some(release_ctx),
            copyDescription: None,
        };
        let flags = fs::kFSEventStreamCreateFlagFileEvents
            | fs::kFSEventStreamCreateFlagNoDefer
            | fs::kFSEventStreamCreateFlagWatchRoot;
        // SAFETY: `callback` has the FSEventStreamCallback signature and reads what FSEvents
        // passes for these flags (no `UseCFTypes`: paths are C strings). `context` is valid for
        // the call, which copies it; FSEvents keeps `info` alive while the stream exists through
        // `retain_ctx`/`release_ctx`. `paths` is an array of CFStrings.
        let raw = unsafe {
            fs::FSEventStreamCreate(
                None,
                Some(callback),
                &mut context,
                paths.as_opaque(),
                since,
                LATENCY,
                flags,
            )
        };
        // SAFETY: `info` is from `Arc::into_raw` above; this gives that reference back. The
        // stream holds its own (or none, if it was not created).
        drop(unsafe { Arc::from_raw(info) });
        if raw.is_null() {
            return Err(Error::Other("FSEvents could not create a stream".into()));
        }
        let mut stream = Stream { raw: RawStream(raw), queue: queue.clone(), started: false };
        // SAFETY: a stream just created, scheduled once, on a queue it keeps a reference to.
        stream.started = unsafe {
            fs::FSEventStreamSetDispatchQueue(raw, Some(queue));
            fs::FSEventStreamStart(raw)
        };
        match stream.started {
            true => Ok(stream),
            false => Err(Error::Other("FSEvents could not start the stream".into())),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let (raw, started) = (self.raw, self.started);
        // On the stream's queue: a callback in progress finishes first, and none runs after.
        // (Never dropped from a callback, which runs on this queue and would wait for itself.)
        self.queue.exec_sync(move || {
            // SAFETY: `raw` is a live stream scheduled on this queue; stopped only if started.
            unsafe {
                if started {
                    fs::FSEventStreamStop(raw.ptr());
                }
                fs::FSEventStreamInvalidate(raw.ptr());
            }
        });
        // SAFETY: gives back the reference from FSEventStreamCreate, once.
        unsafe { fs::FSEventStreamRelease(raw.ptr()) };
    }
}

/// FSEvents takes a reference to a stream's context when it creates the stream…
unsafe extern "C-unwind" fn retain_ctx(info: *const c_void) -> *const c_void {
    // SAFETY: `info` is an `Arc<Ctx>` with a live reference: the one `Stream::start` holds
    // during FSEventStreamCreate, or one FSEvents took before.
    unsafe { Arc::increment_strong_count(info.cast::<Ctx>()) };
    info
}

/// …and gives it back when it frees the stream.
unsafe extern "C-unwind" fn release_ctx(info: *const c_void) {
    // SAFETY: gives back a reference `retain_ctx` took.
    unsafe { Arc::decrement_strong_count(info.cast::<Ctx>()) };
}

/// A batch of events, on the stream's queue.
unsafe extern "C-unwind" fn callback(
    _stream: fs::ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: NonNull<c_void>,
    flags: NonNull<fs::FSEventStreamEventFlags>,
    _ids: NonNull<fs::FSEventStreamEventId>,
) {
    // SAFETY: `info` is this stream's context, alive while the stream is (`retain_ctx`);
    // `paths` holds `count` NUL-terminated C strings and `flags` `count` flags, all valid for
    // the duration of this call.
    let (ctx, batch) = unsafe {
        let paths = std::slice::from_raw_parts(paths.as_ptr().cast::<*const c_char>(), count);
        let flags = std::slice::from_raw_parts(flags.as_ptr(), count);
        let batch: Vec<(&[u8], u32)> =
            paths.iter().zip(flags).map(|(p, f)| (CStr::from_ptr(*p).to_bytes(), *f)).collect();
        (&*info.cast::<Ctx>(), batch)
    };
    // A panic must not unwind into FSEvents (the handler's own are caught in `call`).
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.deliver(&batch)));
}

impl Ctx {
    fn deliver(&self, batch: &[(&[u8], u32)]) {
        // Callbacks run one at a time, on the stream's queue.
        if self.gone.load(Ordering::Relaxed) {
            return;
        }
        let mut reports = Vec::new();
        for &(path, flags) in batch {
            let path = self.reported(Path::new(OsStr::from_bytes(path)));
            if self.covers(&path) {
                translate(flags, path, &self.root, self.is_dir, &mut reports);
            }
        }
        for report in reports {
            let gone = matches!(report, Report::Gone);
            call(&self.handler, report);
            if gone {
                self.gone.store(true, Ordering::Relaxed);
                return;
            }
        }
    }

    /// Whether the watch reports `path` (as `reported` gives it).
    fn covers(&self, path: &Path) -> bool {
        match (self.is_dir, self.recursive) {
            (false, _) => path == self.root,
            (true, true) => path.starts_with(&self.root),
            (true, false) => path == self.root || path.parent() == Some(self.root.as_path()),
        }
    }

    /// `path` under the registered root rather than the resolved one.
    fn reported(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.real) {
            Ok(rest) if rest.as_os_str().is_empty() => self.root.clone(),
            Ok(rest) => self.root.join(rest),
            Err(_) => path.to_path_buf(),
        }
    }
}

/// Reports for one FSEvents event (several flags can arrive coalesced in one).
fn translate(flags: u32, path: PathBuf, root: &Path, root_is_dir: bool, out: &mut Vec<Report>) {
    let has = |f: u32| flags & f != 0;
    if has(fs::kFSEventStreamEventFlagHistoryDone) {
        return;
    }
    let first = out.len();
    let event = |kind| Event::new(kind).add_path(path.clone());
    let mut push = |e: Event| out.push(Report::Event(e));
    if has(fs::kFSEventStreamEventFlagMustScanSubDirs) {
        let e = event(EventKind::Other).set_flag(Flag::Rescan);
        push(if has(fs::kFSEventStreamEventFlagUserDropped) {
            e.set_info("rescan: user dropped")
        } else if has(fs::kFSEventStreamEventFlagKernelDropped) {
            e.set_info("rescan: kernel dropped")
        } else {
            e
        });
    }
    if has(fs::kFSEventStreamEventFlagRootChanged) {
        out.push(root_changed(root, root_is_dir));
        return;
    }
    let dir = has(fs::kFSEventStreamEventFlagItemIsDir);
    let file = has(fs::kFSEventStreamEventFlagItemIsFile);
    if has(fs::kFSEventStreamEventFlagMount) {
        push(event(EventKind::Create(CreateKind::Other)).set_info("mount"));
    }
    if has(fs::kFSEventStreamEventFlagUnmount) {
        push(event(EventKind::Remove(RemoveKind::Other)).set_info("unmount"));
    }
    if has(fs::kFSEventStreamEventFlagItemCreated) {
        push(event(EventKind::Create(match (dir, file) {
            (true, _) => CreateKind::Folder,
            (_, true) => CreateKind::File,
            _ => CreateKind::Other,
        })));
    }
    if has(fs::kFSEventStreamEventFlagItemRenamed) {
        push(event(EventKind::Modify(ModifyKind::Name(RenameMode::Any))));
    }
    if has(fs::kFSEventStreamEventFlagItemModified) {
        push(event(EventKind::Modify(ModifyKind::Data(DataChange::Content))));
    }
    if has(fs::kFSEventStreamEventFlagItemInodeMetaMod) {
        push(event(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any))));
    }
    if has(fs::kFSEventStreamEventFlagItemFinderInfoMod)
        || has(fs::kFSEventStreamEventFlagItemXattrMod)
    {
        push(event(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Extended))));
    }
    if has(fs::kFSEventStreamEventFlagItemChangeOwner) {
        push(event(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Ownership))));
    }
    if has(fs::kFSEventStreamEventFlagItemRemoved) {
        push(event(EventKind::Remove(match (dir, file) {
            (true, _) => RemoveKind::Folder,
            (_, true) => RemoveKind::File,
            _ => RemoveKind::Other,
        })));
    }
    if out.len() == first {
        out.push(Report::Event(event(EventKind::Any)));
    }
}

/// The watched path itself, or a folder above it, was created, moved or removed. FSEvents
/// follows the path, not what it named: a file there now (after an atomic save) is still
/// watched, and so is a watched file's path after a delete. A watched folder (or a watched
/// file's folder) that went ends the watch, as on other platforms.
fn root_changed(root: &Path, root_is_dir: bool) -> Report {
    let event = |kind| {
        Report::Event(Event::new(kind).add_path(root.to_path_buf()).set_info("root changed"))
    };
    if root.exists() {
        event(EventKind::Create(CreateKind::Any))
    } else if !root_is_dir && root.parent().is_some_and(Path::is_dir) {
        event(EventKind::Remove(RemoveKind::Any))
    } else {
        Report::Gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits up to 2 s for `probe` to have `n` references.
    fn settles(probe: &Arc<()>, n: usize) -> usize {
        for _ in 0..200 {
            if Arc::strong_count(probe) == n {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Arc::strong_count(probe)
    }

    // FSEvents must hold the context for as long as the stream: if it did not retain it, the
    // context would be freed while callbacks could still run. It gives it back shortly after
    // the stream is freed (asynchronously: within milliseconds here), and must not leak it.
    #[test]
    fn a_stream_holds_its_context_until_it_is_freed() {
        let dir = tempfile::tempdir().unwrap();
        // The handler holds a reference to `probe`, so `probe` counts live contexts.
        let probe = Arc::new(());
        let queue = DispatchQueue::new("firewhen.fsevents.test", None);
        let start = || {
            let held = Arc::clone(&probe);
            let ctx = Ctx {
                handler: Box::new(move |_| drop(Arc::clone(&held))),
                root: dir.path().to_path_buf(),
                real: std::fs::canonicalize(dir.path()).unwrap(),
                recursive: true,
                is_dir: true,
                gone: AtomicBool::new(false),
            };
            // SAFETY: as in `watch`.
            Stream::start(ctx, &queue, unsafe { fs::FSEventsGetCurrentEventId() }).unwrap()
        };
        let stream = start();
        assert_eq!(Arc::strong_count(&probe), 2, "the stream's context is alive");
        drop(stream);
        assert_eq!(settles(&probe, 1), 1, "and freed after the stream");

        let streams: Vec<_> = (0..5).map(|_| start()).collect();
        assert_eq!(Arc::strong_count(&probe), 6);
        drop(streams);
        assert_eq!(settles(&probe, 1), 1);
    }

    #[test]
    fn flags_translate_to_reports() {
        let root = Path::new("/w");
        let reports = |flags: u32, path: &str, root_is_dir: bool| {
            let mut out = Vec::new();
            translate(flags, PathBuf::from(path), root, root_is_dir, &mut out);
            out.into_iter()
                .map(|r| match r {
                    Report::Event(e) => Some((e.kind, e.paths)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let ev = |kind, s: &str| Some((kind, vec![PathBuf::from(s)]));
        assert_eq!(
            reports(
                fs::kFSEventStreamEventFlagItemCreated
                    | fs::kFSEventStreamEventFlagItemModified
                    | fs::kFSEventStreamEventFlagItemIsFile,
                "/w/a",
                true
            ),
            vec![
                ev(EventKind::Create(CreateKind::File), "/w/a"),
                ev(EventKind::Modify(ModifyKind::Data(DataChange::Content)), "/w/a"),
            ]
        );
        assert_eq!(
            reports(
                fs::kFSEventStreamEventFlagItemRemoved | fs::kFSEventStreamEventFlagItemIsDir,
                "/w/d",
                true
            ),
            vec![ev(EventKind::Remove(RemoveKind::Folder), "/w/d")]
        );
        // `/w` does not exist here: a watched folder that went ends the watch, and so does a
        // watched file whose folder went (`/` exists, so for a file at `/w`, only the file went).
        assert_eq!(reports(fs::kFSEventStreamEventFlagRootChanged, "/w", true), vec![None]);
        assert_eq!(
            reports(fs::kFSEventStreamEventFlagRootChanged, "/w", false),
            vec![ev(EventKind::Remove(RemoveKind::Any), "/w")]
        );
        assert_eq!(reports(fs::kFSEventStreamEventFlagHistoryDone, "/w", true), vec![]);
        assert_eq!(reports(0, "/w/x", true), vec![ev(EventKind::Any, "/w/x")]);
        let mut rescan = Vec::new();
        translate(
            fs::kFSEventStreamEventFlagMustScanSubDirs,
            PathBuf::from("/w"),
            root,
            true,
            &mut rescan,
        );
        assert!(matches!(&rescan[..], [Report::Event(e)] if e.need_rescan()));
    }
}
