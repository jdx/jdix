//! The syncs of one staged object where no single sync covers all of it.
//!
//! Each file and directory gets its own fsync there. An object with many of
//! them has a few threads that do these while the rest is extracted, so none
//! waits for another and the filesystem can put several into one journal
//! commit.
use jdix_core::ordered::{MOST_THREADS, Ordered};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// An object syncs this many files in turn before it asks for threads. Most
/// objects have fewer.
const ALONE: usize = 4;
/// At most this many threads sync files in this process, for all the objects
/// it installs at once.
const MOST_IN_PROCESS: usize = 32;

/// Threads in use, see [Held].
static IN_USE: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Syncs {
    /// The publisher syncs the whole object at once.
    batched: bool,
    /// How many were synced in turn.
    alone: usize,
    links: bool,
    // Before `held`: its threads end before their places are free again.
    threads: Option<Ordered>,
    held: Option<Held>,
    #[cfg(test)]
    hook: Option<Hook>,
}

impl Syncs {
    pub(super) fn new(batched: bool) -> Self {
        Self {
            batched,
            alone: 0,
            links: false,
            threads: None,
            held: None,
            #[cfg(test)]
            hook: HOOK.with_borrow(Clone::clone),
        }
    }

    /// Sync a file that is complete, with its mode and time. The error may
    /// be of an earlier one, and only stops the extraction: the failure to
    /// report is that of [Self::finish].
    pub(super) fn file(&mut self, file: File) -> io::Result<()> {
        if self.batched {
            return Ok(());
        }
        self.sync(file, sync_file)
    }

    /// Sync a directory's own entries, mode and time, as [Self::file] does.
    pub(super) fn directory(&mut self, dir: &Path) -> io::Result<()> {
        if self.batched {
            return Ok(());
        }
        self.sync(File::open(dir)?, |dir| Ok(rustix::fs::fsync(dir)?))
    }

    /// Note a symbolic link. It can't be opened to be synced, and syncing its
    /// directory saves the link itself, but not on every filesystem the time
    /// that it got since. Only the publisher's sync of the filesystem does.
    pub(super) fn link(&mut self) {
        self.links = true;
    }

    /// Whether [Self::link] was called.
    pub(super) fn has_links(&self) -> bool {
        self.links
    }

    fn sync(&mut self, file: File, how: fn(&File) -> io::Result<()>) -> io::Result<()> {
        #[cfg(test)]
        let hook = self.hook.clone();
        let sync = move |_| {
            #[cfg(test)]
            if let Some(hook) = hook {
                return hook(&file);
            }
            how(&file)
        };
        if self.threads.is_none() {
            if self.alone >= ALONE {
                self.held = Held::take();
            }
            let Some(held) = &self.held else {
                self.alone += 1;
                return sync(0);
            };
            self.threads = Some(Ordered::new(held.0, "syncing a file"));
        }
        let Some(threads) = &mut self.threads else {
            return Err(io::Error::other("no threads"));
        };
        // Each waiting file is open, so only one for each thread.
        threads.run(0, threads.threads(), Box::new(sync))
    }

    /// Wait until everything so far is synced and closed. `done` is how the
    /// work that asked for these syncs, or that went on beside them, ended.
    /// A failed sync precedes an error in it: of several the first asked for
    /// is returned. Must succeed before the object is published.
    pub(super) fn finish<T>(&mut self, done: io::Result<T>) -> io::Result<T> {
        let failed = self.threads.take().and_then(|mut threads| threads.finish());
        self.held = None;
        match failed {
            Some((_, error)) => Err(error),
            None => done,
        }
    }
}

/// Places for some of the [MOST_IN_PROCESS] threads, free again when dropped.
struct Held(usize);

impl Held {
    /// As many places as one object may use, or None if fewer than two are
    /// free: one thread gains little over syncing each file in turn.
    fn take() -> Option<Self> {
        #[cfg(test)]
        if let Some(threads) = THREADS.get() {
            // Counted, so that dropping it frees what it took.
            IN_USE.fetch_add(threads, Ordering::Relaxed);
            return (threads > 0).then_some(Self(threads));
        }
        // On macOS an fsync only hands the file to the device.
        if !cfg!(target_os = "linux") {
            return None;
        }
        static LIMIT: OnceLock<(usize, usize)> = OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
            limit(cores, files)
        });
        Self::take_from(&IN_USE, limit)
    }

    fn take_from(in_use: &AtomicUsize, (object, process): (usize, usize)) -> Option<Self> {
        let mut used = in_use.load(Ordering::Relaxed);
        loop {
            let free = object.min(process.saturating_sub(used));
            if free < 2 {
                return None;
            }
            let (now, relaxed) = (used + free, Ordering::Relaxed);
            match in_use.compare_exchange_weak(used, now, relaxed, relaxed) {
                Ok(_) => return Some(Self(free)),
                Err(other) => used = other,
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        IN_USE.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// How many threads may sync files for one object, and for all together.
/// They mostly wait for the filesystem, so there may be more than cores: two
/// for each core and object, and four in all. Each holds one open file, and
/// all together one of every 32 that the process may open.
fn limit(cores: usize, descriptors: Option<u64>) -> (usize, usize) {
    let descriptors = descriptors.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let process = MOST_IN_PROCESS
        .min(cores.saturating_mul(4))
        .min(descriptors / 32);
    let object = MOST_THREADS.min(cores.saturating_mul(2)).min(process);
    (object, process)
}

// On macOS sync_all requests F_FULLFSYNC, a flush of the whole device
// cache for every file. Hand the file to the device and let the publisher
// flush the cache once for the object.
#[cfg(target_os = "macos")]
fn sync_file(file: &File) -> io::Result<()> {
    Ok(rustix::io::retry_on_intr(|| rustix::fs::fsync(file))?)
}

#[cfg(not(target_os = "macos"))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Runs in place of an fsync.
#[cfg(test)]
pub(super) type Hook = std::sync::Arc<dyn Fn(&File) -> io::Result<()> + Send + Sync>;

#[cfg(test)]
thread_local! {
    /// For the objects this thread stages.
    pub(super) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    pub(super) static THREADS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_machines_and_descriptor_limits_get_fewer_threads() {
        for (cores, descriptors, expected) in [
            (32, None, (8, 32)),
            (32, Some(1024), (8, 32)),
            (4, Some(1024), (8, 16)),
            (2, Some(1 << 20), (4, 8)),
            (1, Some(1024), (2, 4)),
            (32, Some(256), (8, 8)),
            (32, Some(64), (2, 2)),
            (32, Some(63), (1, 1)),
            (32, Some(0), (0, 0)),
        ] {
            assert_eq!(
                limit(cores, descriptors),
                expected,
                "{cores} {descriptors:?}"
            );
        }
    }

    #[test]
    fn objects_share_the_threads_of_the_process() {
        let in_use = AtomicUsize::new(0);
        let take = || Held::take_from(&in_use, (8, 19)).map(std::mem::ManuallyDrop::new);
        let taken: Vec<_> = std::iter::from_fn(take).map(|held| held.0).collect();
        assert_eq!(taken, [8, 8, 3]);
        assert_eq!(in_use.load(Ordering::Relaxed), 19);
        // One free place is not worth a thread.
        in_use.store(18, Ordering::Relaxed);
        assert!(take().is_none());
        assert_eq!(in_use.load(Ordering::Relaxed), 18);
    }
}
