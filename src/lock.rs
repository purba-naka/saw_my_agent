use crate::{Error, Result};
use std::{
    fs::{self, OpenOptions, TryLockError},
    path::Path,
    thread,
    time::{Duration, Instant},
};
#[derive(Debug)]
pub struct Lock {
    _file: fs::File,
}
impl Lock {
    /// Acquires the repository-wide lock, backed by the OS (`flock`/`LockFileEx`
    /// under the hood), so a crash releases it without any cleanup.
    ///
    /// A `WouldBlock` result is retried with a short backoff (bounded to a
    /// few hundred milliseconds) before giving up: under heavy concurrent
    /// load this call can spuriously report the lock as held for a couple
    /// of milliseconds even though nothing actually holds it (observed on
    /// Linux with many parallel processes hammering the filesystem; a
    /// genuinely held lock is unaffected, it is just detected a little
    /// later). Treat `LockHeld` as meaning the lock was still held after
    /// that whole window, not merely on the first attempt.
    pub fn acquire(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).map_err(|e| Error::io("creating state directory", e))?;
        let path = dir.join("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::io("opening repository lock", e))?;
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut backoff = Duration::from_millis(1);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(TryLockError::Error(e)) => return Err(Error::io("locking repository", e)),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(Error::LockHeld(path));
                }
                Err(TryLockError::WouldBlock) => {
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_millis(20));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_succeeds_when_released_mid_wait() {
        let dir = tempfile::tempdir().unwrap();
        let held = Lock::acquire(dir.path()).unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        let start = Instant::now();
        let lock = Lock::acquire(dir.path());
        releaser.join().unwrap();
        assert!(lock.is_ok(), "{lock:?}");
        assert!(start.elapsed() < Duration::from_millis(300));
    }
}
