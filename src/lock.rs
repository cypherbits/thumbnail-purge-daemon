//! Single-instance guard for the long-running daemon.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const LOCK_FILE_NAME: &str = "thumbnail-purge-daemon.lock";

/// An exclusively locked file. The lock is released when the value is
/// dropped.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Acquire the per-user daemon lock.
    ///
    /// Returns `Ok(None)` when another process already holds it.
    pub fn acquire() -> Result<Option<Self>> {
        for dir in [dirs::runtime_dir(), dirs::cache_dir()]
            .into_iter()
            .flatten()
        {
            if dir.is_dir() {
                return Self::acquire_at(&dir.join(LOCK_FILE_NAME));
            }
        }

        // Last resort for unusual environments without XDG runtime/cache
        // directories. Include the uid because the temporary directory is
        // shared between users.
        //
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let path = std::env::temp_dir().join(format!("{LOCK_FILE_NAME}.{uid}"));
        Self::acquire_at(&path)
    }

    /// Acquire a lock at an explicit path. Used by tests and by `acquire`.
    pub fn acquire_at(path: &Path) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("open lock file {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("lock {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn second_instance_is_rejected_until_the_first_is_dropped() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("daemon.lock");

        let first = InstanceLock::acquire_at(&path)
            .unwrap()
            .expect("first lock should be acquired");
        assert!(InstanceLock::acquire_at(&path).unwrap().is_none());

        drop(first);
        assert!(InstanceLock::acquire_at(&path).unwrap().is_some());
    }
}
