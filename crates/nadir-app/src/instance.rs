//! Single-instance OS file lock for `nadir-app`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;

/// Exclusive lock guard ensuring only one Nadir desktop instance runs per user.
///
/// The OS releases the lock automatically when the guard is dropped or the process exits.
#[derive(Debug)]
pub struct InstanceGuard {
    _file: File,
}

impl InstanceGuard {
    /// Acquire the default platform-specific single-instance lock (`nadir.lock`).
    pub fn acquire_default() -> Result<Self> {
        let dirs = ProjectDirs::from("com", "ninbura", "nadir")
            .context("could not resolve platform application directory for instance lock")?;
        let dir = dirs.runtime_dir().unwrap_or_else(|| dirs.data_local_dir());
        Self::acquire_at(dir.join("nadir.lock"))
    }

    /// Acquire an exclusive single-instance lock at `path`.
    pub fn acquire_at(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating lock directory {}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening instance lock file {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                Ok(Self { _file: file })
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "another instance of Nadir is already running (lock held at {})",
                    path.display()
                );
            }
            Err(std::fs::TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking instance file {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn blocks_second_instance_and_releases_on_drop() {
        let path = std::env::temp_dir().join(format!("nadir-instance-{}.lock", Uuid::new_v4()));
        let guard = InstanceGuard::acquire_at(&path).unwrap();
        let err = InstanceGuard::acquire_at(&path).unwrap_err();
        assert!(err.to_string().contains("already running"));
        drop(guard);

        let guard2 = InstanceGuard::acquire_at(&path).unwrap();
        drop(guard2);
        let _ = std::fs::remove_file(&path);
    }
}
