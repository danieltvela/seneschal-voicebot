//! Single-instance guard.
//!
//! A second Seneschal process would fail to bind the Control/WebSocket ports
//! and cannot open the microphone while the first one owns them, but it used to
//! keep running with a TUI that looked frozen (no state changes, no new
//! messages). Refuse to start instead of leaving the user with two half-broken
//! assistants.
//!
//! The lock is advisory (`flock`) and tied to the process lifetime: the kernel
//! releases it on exit or crash, so a stale lock file is harmless.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Held for the whole daemon lifetime; dropping it releases the lock.
pub struct InstanceGuard {
    _file: File,
}

impl InstanceGuard {
    /// Acquire the per-user lock in the runtime/temporary directory.
    pub fn acquire_default() -> io::Result<Self> {
        Self::acquire(&default_lock_path())
    }

    /// Acquire `path` as the single-instance lock.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;

            // SAFETY: `file` owns a valid descriptor for the duration of the
            // call; flock only associates the lock with that open file.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "another Seneschal instance is already running (lock {}). \
                             Stop it before starting a new one.",
                            path.display()
                        ),
                    ));
                }
                return Err(error);
            }
            // Diagnostic only: the lock is what matters, not the file contents.
            file.set_len(0)?;
            writeln!(file, "{}", std::process::id())?;
        }

        Ok(Self { _file: file })
    }
}

fn default_lock_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir).join("seneschal.lock");
    }
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        std::env::temp_dir().join(format!("seneschal-{uid}.lock"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("seneschal.lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_is_rejected_until_the_first_drops() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("seneschal.lock");

        let first = InstanceGuard::acquire(&path).expect("first instance acquires the lock");
        let second = InstanceGuard::acquire(&path);
        assert!(second.is_err(), "a second instance must be rejected");

        drop(first);
        let third = InstanceGuard::acquire(&path).expect("lock is released on drop");
        drop(third);
    }
}
