//! A file lock released explicitly, not by closing.
//!
//! On Unix, [File::lock] takes a `flock(2)` lock, which belongs to an open
//! file description rather than to a descriptor. Closing a descriptor
//! releases it only once no descriptor refers to that description. A
//! process forked concurrently, by another thread spawning a command, holds
//! a duplicate of every descriptor until its exec closes them, so a lock
//! released only by closing could outlive its guard for that long, or for
//! good if the child never execs. Unlocking releases it at once, whoever
//! else still holds the description.
//!
//! Never use this for a lock a child is meant to keep holding, such as one
//! it inherits as standard input: unlocking would release the child's lock
//! too.

use std::fs::File;
use std::io;

/// A lock on a file, released when this is dropped.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Wait for an exclusive lock on `file`.
    pub fn exclusive(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    /// Wait for a shared lock on `file`.
    pub fn shared(file: File) -> io::Result<Self> {
        file.lock_shared()?;
        Ok(Self(file))
    }

    /// Take an exclusive lock on `file` without waiting. A lock held
    /// elsewhere is an error of kind [io::ErrorKind::WouldBlock].
    pub fn try_exclusive(file: File) -> io::Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }

    /// Guard `file`, on which this process has just taken a lock by other
    /// means, such as `flock(2)` directly.
    pub fn held(file: File) -> Self {
        Self(file)
    }

    /// The locked file.
    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for FileLock {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.0)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::TryLockError;
    use std::process::{Command, Stdio};

    // A child holding a duplicate of the locked description, as a fork
    // that has not yet exec'd would, keeps a lock released only by closing.
    // The guard releases it anyway.
    #[test]
    fn a_child_holding_the_description_does_not_keep_the_lock() {
        let temp = std::env::temp_dir().join(format!(
            "mise-pkg-core-file-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = temp.as_path();
        let probe = || {
            let file = File::create(path).unwrap();
            match file.try_lock() {
                Ok(()) => {
                    file.unlock().unwrap();
                    true
                }
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(error)) => panic!("{error}"),
            }
        };
        let hold = |release: fn(File)| {
            let file = File::create(path).unwrap();
            file.lock().unwrap();
            // The child's standard input is the same open file description.
            let mut child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::from(file.try_clone().unwrap()))
                .spawn()
                .unwrap();
            release(file);
            let free = probe();
            child.kill().unwrap();
            child.wait().unwrap();
            free
        };
        // Closing alone leaves the lock with the child.
        let closed = hold(drop);
        let guarded = hold(|file| drop(FileLock::held(file)));
        let _ = std::fs::remove_file(path);
        assert!(!closed);
        assert!(guarded);
    }
}
