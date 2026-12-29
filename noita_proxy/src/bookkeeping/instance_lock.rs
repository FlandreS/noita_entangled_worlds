//! Makes sure that only one proxy at a time swaps the saves in Noita's save folder.

use std::{
    fs::{self, File, TryLockError},
    io,
    path::Path,
};

use tracing::{info, warn};

/// Held for as long as this exists. The operating system releases it if we crash.
pub struct InstanceLock {
    _file: Option<File>,
}

impl InstanceLock {
    /// Returns `None` if another proxy is holding the lock.
    pub fn try_acquire(path: &Path) -> Option<Self> {
        match Self::lock_file(path) {
            Ok(file) => Some(Self { _file: Some(file) }),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Error(err)) => {
                // Not every file system supports locks, which shouldn't make the proxy unusable.
                warn!("Could not lock {}: {err}", path.display());
                Some(Self { _file: None })
            }
        }
    }

    fn lock_file(path: &Path) -> Result<File, TryLockError> {
        let open = || -> io::Result<File> {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
        };
        let file = open().map_err(TryLockError::Error)?;
        file.try_lock()?;
        info!("Locked {}", path.display());
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_at_a_time() {
        let dir = std::env::temp_dir().join(format!("ew_lock_{}", std::process::id()));
        let path = dir.join("proxy.lock");
        let first = InstanceLock::try_acquire(&path);
        assert!(first.is_some());
        assert!(InstanceLock::try_acquire(&path).is_none());
        drop(first);
        assert!(InstanceLock::try_acquire(&path).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
