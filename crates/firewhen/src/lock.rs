//! An advisory lock on the data directory, held by `serve` for its whole life.
//!
//! It keeps a second `serve` off the same data (two writers, every trigger firing twice) and
//! tells `vacuum` that the service is running. The kernel drops the lock when the process exits,
//! however it exits, so there is never a stale lock to clean up, and no lock file is created.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

pub(crate) struct DataLock {
    _dir: File,
}

pub(crate) enum Locked {
    Acquired(DataLock),
    /// Another process holds it.
    Busy,
    /// The file system does not support locking here; carry on without it.
    Unsupported(io::Error),
}

impl DataLock {
    /// Try to take the lock on `dir` (an existing directory) without waiting.
    pub(crate) fn try_acquire(dir: &Path) -> io::Result<Locked> {
        let file = File::open(dir)?;
        // An exclusive `flock` on Unix.
        Ok(match file.try_lock() {
            Ok(()) => Locked::Acquired(DataLock { _dir: file }),
            Err(TryLockError::WouldBlock) => Locked::Busy,
            Err(TryLockError::Error(e)) => Locked::Unsupported(e),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_is_busy_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let Locked::Acquired(first) = DataLock::try_acquire(dir.path()).unwrap() else {
            panic!("first lock")
        };
        assert!(matches!(DataLock::try_acquire(dir.path()).unwrap(), Locked::Busy));
        drop(first);
        assert!(matches!(DataLock::try_acquire(dir.path()).unwrap(), Locked::Acquired(_)));
    }
}
