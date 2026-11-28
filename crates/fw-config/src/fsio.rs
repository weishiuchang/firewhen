//! Directory scans, file reads and atomic writes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// Marker in the names of temp files created by `atomic_write` (`.<file>.fw-tmp-<pid>-<n>`).
/// The names are hidden, so `scan` and the watcher ignore them.
const TMP_MARK: &str = ".fw-tmp-";

/// A config file found by `scan`.
#[derive(Debug, Clone)]
pub(crate) struct Found {
    /// File stem (the object name; may be invalid).
    pub stem: String,
    pub path: PathBuf,
    /// Relative to the config root, `/`-separated (`triggers/x.yaml`).
    pub rel: String,
}

/// `*.yaml` and `*.yml` regular files in `dir` (not hidden), sorted by file name.
pub(crate) fn scan(root: &Path, sub: &str) -> Vec<Found> {
    let dir = root.join(sub);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<Found> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with('.') {
                return None;
            }
            let stem = name.strip_suffix(".yaml").or_else(|| name.strip_suffix(".yml"))?;
            // Follow symlinks: a linked file counts, a directory named `x.yaml` does not.
            if !fs::metadata(e.path()).is_ok_and(|m| m.is_file()) {
                return None;
            }
            Some(Found { stem: stem.to_string(), path: e.path(), rel: format!("{sub}/{name}") })
        })
        .collect();
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

/// A file's text with its modification time (unix ms) and size.
pub(crate) struct Read {
    pub text: String,
    pub mtime_ms: i64,
    pub size: u64,
}

pub(crate) fn read(path: &Path) -> io::Result<Read> {
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    io::Read::read_to_end(&mut f, &mut bytes)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8 text"))?;
    Ok(Read { text, mtime_ms: mtime_ms(&meta), size: meta.len() })
}

pub(crate) fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// The existing file for `name` in `dir` (`.yaml` first, then `.yml`).
pub(crate) fn existing(dir: &Path, name: &str) -> Option<PathBuf> {
    ["yaml", "yml"]
        .iter()
        .map(|ext| dir.join(format!("{name}.{ext}")))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

/// Write `bytes` to `path` atomically: a temp file in the same directory, fsync, rename, fsync
/// the directory. The temp file is removed on failure.
///
/// A symlink is written through: the file it leads to is replaced (its temp file beside it), so
/// the link stays a link. An existing file keeps its permissions; a new one gets the usual
/// umask default (the default config directory is private: see firewhen's `Service::start`).
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = link_target(path)?;
    let dir = path.parent().ok_or_else(|| io::Error::other("path has no parent directory"))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("bad file name"))?;
    fs::create_dir_all(dir)?;
    let keep = match fs::metadata(&path) {
        Ok(m) => Some(m.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{file_name}{TMP_MARK}{}-{n}", std::process::id()));
    let result = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        // Set exactly (the umask applied at creation can drop bits), before any content.
        if let Some(perms) = keep {
            f.set_permissions(perms)?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &path)?;
        // Make the rename durable; not every platform supports fsync on directories.
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Where writing `path` should go: `path` itself, or the file its symlinks lead to (which may
/// not exist yet).
fn link_target(path: &Path) -> io::Result<PathBuf> {
    // As many links as the OS follows in one path (Linux and macOS: 40 and 32).
    const MAX_LINKS: usize = 32;
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => {
                let to = fs::read_link(&path)?;
                path = match path.parent() {
                    Some(dir) => dir.join(to),
                    None => to,
                };
            }
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!("{}: too many levels of symbolic links", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn atomic_write_replaces_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.yaml");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two\r\n  exact ").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two\r\n  exact ");
        let names: Vec<_> =
            fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["a.yaml"]);
        // A failing rename (target is a non-empty directory) leaves no temp file behind.
        let d = dir.path().join("b.yaml");
        fs::create_dir(&d).unwrap();
        fs::write(d.join("x"), "x").unwrap();
        assert!(atomic_write(&d, b"x").is_err());
        let mut names: Vec<_> =
            fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["a.yaml", "b.yaml"]);
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn atomic_write_keeps_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.yaml");
        // Bits a umask would usually drop (group write) survive too.
        for m in [0o600, 0o664, 0o640] {
            fs::write(&p, "x").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(m)).unwrap();
            atomic_write(&p, b"y").unwrap();
            assert_eq!((mode(&p), fs::read(&p).unwrap()), (m, b"y".to_vec()), "{m:o}");
        }
        // A new file gets what any new file in that directory gets (the umask).
        let reference = dir.path().join("reference");
        fs::write(&reference, "").unwrap();
        let new = dir.path().join("new.yaml");
        atomic_write(&new, b"n").unwrap();
        assert_eq!(mode(&new), mode(&reference));
    }

    #[test]
    fn atomic_write_goes_through_symlinks() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let (cfg, elsewhere) = (root.path().join("cfg"), root.path().join("elsewhere"));
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let real = elsewhere.join("real.yaml");
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        // A relative link, and a link to that link.
        symlink("../elsewhere/real.yaml", cfg.join("a.yaml")).unwrap();
        symlink("a.yaml", cfg.join("b.yaml")).unwrap();
        atomic_write(&cfg.join("b.yaml"), b"new").unwrap();
        for link in ["a.yaml", "b.yaml"] {
            assert!(fs::symlink_metadata(cfg.join(link)).unwrap().file_type().is_symlink());
        }
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(mode(&real), 0o640);
        assert_eq!(names(&cfg), ["a.yaml", "b.yaml"]);
        assert_eq!(names(&elsewhere), ["real.yaml"], "no temp file left");

        // A dangling link: the file it names is created.
        symlink("c.yaml", cfg.join("d.yaml")).unwrap();
        atomic_write(&cfg.join("d.yaml"), b"d").unwrap();
        assert!(fs::symlink_metadata(cfg.join("d.yaml")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(cfg.join("c.yaml")).unwrap(), b"d");

        // A loop is an error, and nothing is written.
        symlink("y.yaml", cfg.join("x.yaml")).unwrap();
        symlink("x.yaml", cfg.join("y.yaml")).unwrap();
        let e = atomic_write(&cfg.join("x.yaml"), b"x").unwrap_err();
        assert!(e.to_string().contains("too many levels"), "{e}");
        assert_eq!(names(&cfg), ["a.yaml", "b.yaml", "c.yaml", "d.yaml", "x.yaml", "y.yaml"]);
    }
}
