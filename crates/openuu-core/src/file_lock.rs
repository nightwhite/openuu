//! Cross-process advisory file locking.
//!
//! Several openuu components run as independent processes against the same
//! data directory: the macOS app, its helper app, and the host daemon. An
//! in-process mutex cannot order those, so the shared files they touch are
//! guarded by an advisory lock on a lock file inside the same directory.
//!
//! The lock file is created once and then kept: deleting it would let two
//! processes hold locks on two different files, which is exactly the race the
//! lock exists to prevent.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// An exclusive advisory lock held on a lock file.
///
/// The lock is released when the guard is dropped, including on an early
/// return or a panic.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Open the lock file at `path`, creating it if needed, and take the lock.
    ///
    /// The file is opened read/write and never truncated: the lock lives on
    /// the open handle, not on the file's contents.
    ///
    /// Failures are reported instead of being ignored. Continuing without the
    /// lock would silently reintroduce the race the lock exists to prevent, so
    /// a caller that cannot lock must fail loudly rather than proceed.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        Ok(Self { file })
    }

    /// Try to take the lock without blocking.
    ///
    /// Returns `io::ErrorKind::WouldBlock` when another holder has it.
    pub fn try_acquire(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;
        Ok(Self { file })
    }

    /// Take the lock, waiting up to `timeout` for the current holder to
    /// release it.
    ///
    /// A caller that waits forever would freeze on a wedged peer: the lock is
    /// only held for the length of one read-modify-write, so a holder that
    /// has not released it after the timeout is not coming back.
    pub fn acquire_with_timeout(path: &Path, timeout: std::time::Duration) -> io::Result<Self> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match Self::try_acquire(path) {
                Ok(lock) => return Ok(lock),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "another process still holds the lock",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// The locked file, for callers that want to inspect it.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The lock file that guards `path`.
///
/// The lock file sits next to the file it guards and is named after it, so
/// two different files never share a lock.
pub fn lock_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "openuu".to_string());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openuu-lock-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lock_path_is_derived_from_the_guarded_file() {
        let path = Path::new("/tmp/data/account_state.json");
        assert_eq!(
            lock_path_for(path),
            PathBuf::from("/tmp/data/.account_state.json.lock")
        );
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let dir = temp_dir("exclusive");
        let lock_path = lock_path_for(&dir.join("state.json"));

        let held = FileLock::acquire(&lock_path).unwrap();
        // A second holder on a different handle must not get the lock.
        let blocked = FileLock::try_acquire(&lock_path).unwrap_err();
        assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
        drop(held);
        // Once released the lock is available again.
        FileLock::try_acquire(&lock_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CHILD_LOCK_ENV: &str = "OPENUU_TEST_LOCK_CHILD_LOCK";
    const CHILD_OUT_ENV: &str = "OPENUU_TEST_LOCK_CHILD_OUT";

    /// Run the current test binary as a child process that only tries to take
    /// the lock named by `CHILD_LOCK_ENV` and records the outcome.
    fn run_child(lock_path: &Path, out_path: &Path) -> String {
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .arg("--exact")
            .arg("file_lock::tests::another_process_cannot_take_a_held_lock")
            .env(CHILD_LOCK_ENV, lock_path)
            .env(CHILD_OUT_ENV, out_path)
            .status()
            .unwrap();
        assert!(status.success(), "the child process must succeed");
        std::fs::read_to_string(out_path).unwrap()
    }

    #[test]
    fn another_process_cannot_take_a_held_lock() {
        let dir = temp_dir("proc-exclusive");
        let lock_path = dir.join(".state.json.lock");
        let out_path = dir.join("child.out");

        // Child mode: report whether the lock could be taken.
        if let Ok(lock) = std::env::var(CHILD_LOCK_ENV) {
            let outcome = match FileLock::try_acquire(Path::new(&lock)) {
                Ok(_) => "acquired",
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => "blocked",
                Err(err) => panic!("unexpected lock error: {err}"),
            };
            std::fs::write(std::env::var(CHILD_OUT_ENV).unwrap(), outcome).unwrap();
            return;
        }

        let held = FileLock::acquire(&lock_path).unwrap();
        assert_eq!(run_child(&lock_path, &out_path), "blocked");
        drop(held);
        // After the parent releases it the other process can take it.
        assert_eq!(run_child(&lock_path, &out_path), "acquired");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
