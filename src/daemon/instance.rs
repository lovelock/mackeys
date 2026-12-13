//! Single-daemon guard.
//!
//! Two mackeys processes must never run at once: they open the same evdev
//! nodes, fight over EVIOCGRAB, and each keeps its own engine state. A
//! leftover manual instance was observed holding a virtual keyboard with
//! BTN_RIGHT stuck down while the systemd instance was also running, and
//! grab hand-overs between instances lose key events.
//!
//! `flock(LOCK_EX | LOCK_NB)` on a per-user file gives the guarantee without
//! touching the devices: the fd is held for the daemon's whole lifetime and
//! the kernel releases the lock when the process exits (even on a crash).

use anyhow::Context;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub struct InstanceLock {
    // Held open on purpose: closing the fd releases the lock.
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Acquire the per-user daemon lock (`$XDG_RUNTIME_DIR/mackeys.lock`).
    pub fn acquire() -> anyhow::Result<Self> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self::acquire_at(dir.join("mackeys.lock"))
    }

    /// Same as [`Self::acquire`], with an explicit path (testability).
    pub fn acquire_at(path: PathBuf) -> anyhow::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        // flock belongs to the open file description, so a second process —
        // or a second open in this process — fails immediately instead of
        // waiting. Never blocks the caller.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            anyhow::bail!(
                "another mackeys instance is already running (lock {}): {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        // Best effort: leave the pid for diagnosis. Truncate first so a
        // shorter pid cannot leave trailing digits from a previous run.
        let _ = file.set_len(0);
        let _ = write!(file, "{}", std::process::id());
        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_cannot_take_the_lock() {
        let dir = std::env::temp_dir().join(format!("mackeys-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mackeys.lock");

        let first = InstanceLock::acquire_at(path.clone()).expect("first lock");
        assert!(
            InstanceLock::acquire_at(path.clone()).is_err(),
            "a second instance must be refused"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );

        drop(first);
        assert!(
            InstanceLock::acquire_at(path).is_ok(),
            "the lock is released when the daemon exits"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
