//! Atomic file writes (unique temp file + fsync + rename) and inter-process file locks.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `data` atomically to `path`:
/// 1. Ensures the parent directory exists.
/// 2. Creates a unique temporary file in the same directory with `create_new(true)`.
/// 3. Writes all bytes and calls `sync_all()`.
/// 4. Replaces `path` via `fs::rename`.
/// 5. Removes the temp file on any error.
pub fn atomic_write<P: AsRef<Path>>(path: P, data: &[u8]) -> io::Result<()> {
    let target = path.as_ref();
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("darklua");
    let pid = std::process::id();

    let mut last_err = None;
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut rnd = [0u8; 4];
        let _ = getrandom::getrandom(&mut rnd);
        let rnd_hex = hex::encode(rnd);
        let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.{rnd_hex}.tmp"));

        match OpenOptions::new().write(true).create_new(true).open(&tmp_path) {
            Ok(mut file) => {
                let write_res = file.write_all(data).and_then(|_| file.sync_all());
                drop(file);

                if let Err(e) = write_res {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e);
                }
                if let Err(e) = fs::rename(&tmp_path, target) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e);
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )
    }))
}

/// Exclusive inter-process file lock (`LockFileEx` via `File::try_lock`).
/// Released when dropped or when the process terminates.
pub struct FileLock {
    _file: File,
    _path: PathBuf,
}

impl FileLock {
    /// Attempts to acquire an exclusive lock on `path` within `timeout`.
    /// Returns `Ok(Some(lock))` if acquired, or `Ok(None)` on timeout.
    pub fn acquire<P: AsRef<Path>>(path: P, timeout: Duration) -> io::Result<Option<Self>> {
        let lock_path = path.as_ref().to_path_buf();
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(Self {
                        _file: file,
                        _path: lock_path,
                    }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if timeout.is_zero() || Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let mut rnd = [0u8; 6];
        let _ = getrandom::getrandom(&mut rnd);
        let dir = std::env::temp_dir().join(format!(
            "darklua_atomic_{tag}_{}_{}",
            std::process::id(),
            hex::encode(rnd)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_creates_and_replaces_file() {
        let dir = temp_test_dir("write");
        let target = dir.join("secret.txt");
        atomic_write(&target, b"hello-atomic").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello-atomic");

        atomic_write(&target, b"updated-content").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"updated-content");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_lock_blocks_concurrent_lock_and_releases_on_drop() {
        let dir = temp_test_dir("lock");
        let lock_path = dir.join("ensure.lock");

        let guard1 = FileLock::acquire(&lock_path, Duration::from_millis(200))
            .unwrap()
            .expect("first lock should succeed");

        let guard2 = FileLock::acquire(&lock_path, Duration::from_millis(100)).unwrap();
        assert!(guard2.is_none(), "second lock must fail while first is held");

        drop(guard1);

        let guard3 = FileLock::acquire(&lock_path, Duration::from_millis(200)).unwrap();
        assert!(guard3.is_some(), "lock must succeed after drop");

        let _ = fs::remove_dir_all(&dir);
    }
}
