//! Releasing a `flock(2)` lock explicitly.
//!
//! A flock belongs to an open file description, not to a descriptor.
//! Closing a descriptor releases the lock only once no descriptor refers to
//! that description. A process forked concurrently, by another thread
//! spawning a command, holds a duplicate of every descriptor until its exec
//! closes them, so a lock released only by closing could outlive its guard
//! for that long, or for good if the child never execs. Unlocking releases
//! it at once, whoever else still holds the description.
//!
//! Never use this for a lock that a child is meant to keep holding, such as
//! the one a Darwin builder inherits as its standard input: unlocking would
//! release the child's lock too.

use std::os::fd::{AsFd, BorrowedFd};

/// A flock already taken on `F`, released when this is dropped.
pub(crate) struct Held<F: AsFd>(F);

impl<F: AsFd> Held<F> {
    /// Guard `locked`, on which this process has just taken a flock.
    pub(crate) fn new(locked: F) -> Self {
        Self(locked)
    }
}

impl<F: AsFd> AsFd for Held<F> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl<F: AsFd> Drop for Held<F> {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, TryLockError};
    use std::process::{Command, Stdio};

    // A child holding a duplicate of the locked description, as a fork
    // that has not yet exec'd would, keeps a lock released only by closing.
    // The guard releases it anyway.
    #[test]
    fn a_child_holding_the_description_does_not_keep_the_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let probe = || {
            let file = File::create(&path).unwrap();
            let free = match file.try_lock() {
                Ok(()) => true,
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(error)) => panic!("{error}"),
            };
            if free {
                file.unlock().unwrap();
            }
            free
        };
        let hold = |release: fn(File)| {
            let file = File::create(&path).unwrap();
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
        assert!(!hold(drop));
        assert!(hold(|file| drop(Held::new(file))));
    }
}
