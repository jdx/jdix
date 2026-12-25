//! Sync written files on a few threads. Each file still gets its own fsync
//! whose result counts, but the copy does not wait for one before it writes
//! the next, and the filesystem can put several into one journal commit.
//!
//! The files are numbered in the order they were written. Whichever thread
//! fails first, the failure reported is that of the first file, as when
//! each is synced in turn.
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

/// Mostly these threads wait for the disk, so there can be more than cores.
const MOST: usize = 8;

/// How many files may be open for syncing at once: at most [MOST], two for
/// each core, and one for each 32 files the process may have open. Below
/// two each file is synced in turn.
fn limit(cores: usize, descriptors: Option<u64>) -> usize {
    let descriptors = descriptors.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
    MOST.min(cores.saturating_mul(2)).min(descriptors / 32)
}

pub(super) struct Threads {
    limit: usize,
    shared: Arc<Shared>,
    jobs: Option<mpsc::Sender<Job>>,
    receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
    workers: Vec<JoinHandle<()>>,
    next: usize,
    /// The object being copied, named in the errors of its files.
    object: Option<Arc<Path>>,
}

struct Job {
    at: usize,
    file: File,
    object: Option<Arc<Path>>,
}

struct Shared {
    state: Mutex<State>,
    room: Condvar,
    #[cfg(test)]
    hook: Option<Hook>,
}

#[derive(Default)]
struct State {
    /// Files waiting or being synced, each with an open descriptor.
    open: usize,
    /// The first failure in the order of writing so far, by its number.
    failed: Option<(usize, io::Error)>,
}

/// Runs in place of a file's fsync, with its number.
#[cfg(test)]
pub(crate) type Hook = Arc<dyn Fn(usize, &File) -> io::Result<()> + Send + Sync>;

#[cfg(test)]
thread_local! {
    /// For the copies that this thread begins.
    pub(crate) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    pub(crate) static LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn sync(&self, _at: usize, file: &File) -> io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.hook {
            return hook(_at, file);
        }
        file.sync_all()
    }

    fn failed_before(&self, at: usize) -> bool {
        (lock(&self.state).failed.as_ref()).is_some_and(|(first, _)| *first < at)
    }

    fn run(&self, Job { at, file, object }: Job) {
        // Declared before the file, so the file is closed before its place
        // is given to another, also when syncing panics.
        let mut done = Done {
            shared: self,
            at,
            object,
            result: Err(io::Error::other("syncing a file stopped unexpectedly")),
        };
        let file = file;
        // A later file cannot change which failure is first.
        done.result = match self.failed_before(at) {
            true => Ok(()),
            false => self.sync(at, &file),
        };
    }
}

/// Records a file's result and frees its place.
struct Done<'a> {
    shared: &'a Shared,
    at: usize,
    object: Option<Arc<Path>>,
    result: io::Result<()>,
}

impl Drop for Done<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.state);
        state.open -= 1;
        if let Err(error) = std::mem::replace(&mut self.result, Ok(()))
            && state.failed.as_ref().is_none_or(|(at, _)| self.at < *at)
        {
            let error = match &self.object {
                Some(object) => {
                    io::Error::new(error.kind(), format!("{}: {error}", object.display()))
                }
                None => error,
            };
            state.failed = Some((self.at, error));
        }
        drop(state);
        self.shared.room.notify_all();
    }
}

impl Threads {
    pub(super) fn new() -> Self {
        let cores = thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        let limit = limit(cores, files);
        #[cfg(test)]
        let limit = LIMIT.get().unwrap_or(limit);
        let (jobs, receiver) = mpsc::channel();
        Self {
            limit,
            shared: Arc::new(Shared {
                state: Mutex::default(),
                room: Condvar::new(),
                #[cfg(test)]
                hook: HOOK.with_borrow(Clone::clone),
            }),
            jobs: Some(jobs),
            receiver: Arc::new(Mutex::new(receiver)),
            workers: Vec::new(),
            next: 0,
            object: None,
        }
    }

    /// Name `object` in the errors of the files that follow.
    pub(super) fn object(&mut self, object: &Path) {
        self.object = Some(object.into());
    }

    /// Sync `file` and close it, at once or on another thread. An error can
    /// be of an earlier file: [Self::wait] returns the first one.
    pub(super) fn sync(&mut self, file: File) -> io::Result<()> {
        let at = self.next;
        self.next += 1;
        if self.limit < 2 {
            return self.shared.sync(at, &file);
        }
        let mut state = lock(&self.shared.state);
        while state.open >= self.limit && state.failed.is_none() {
            state = (self.shared.room.wait(state)).unwrap_or_else(PoisonError::into_inner);
        }
        if state.failed.is_some() {
            return Err(io::Error::other("an earlier file could not be synced"));
        }
        // One more thread only when every one there may be busy.
        if state.open >= self.workers.len() {
            let shared = Arc::clone(&self.shared);
            let receiver = Arc::clone(&self.receiver);
            let work = move || {
                loop {
                    // Hold the receiver only while waiting for a job.
                    let job = lock(&receiver).recv();
                    let Ok(job) = job else { break };
                    shared.run(job);
                }
            };
            match thread::Builder::new().spawn(work) {
                Ok(worker) => self.workers.push(worker),
                // Without any thread, sync each file in turn from here on.
                Err(_) if self.workers.is_empty() => {
                    drop(state);
                    self.limit = 0;
                    return self.shared.sync(at, &file);
                }
                Err(_) => {}
            }
        }
        state.open += 1;
        drop(state);
        let object = self.object.clone();
        let job = Job { at, file, object };
        // The receiver lives as long as `self`, so this cannot fail.
        match self.jobs.as_ref().map(|jobs| jobs.send(job)) {
            Some(Ok(())) => Ok(()),
            _ => Err(io::Error::other("syncing files stopped")),
        }
    }

    /// Wait until every file is synced and closed, and return the failure of
    /// the first one written that has any. Nothing is synced after this.
    pub(super) fn wait(&mut self) -> io::Result<()> {
        self.jobs.take();
        for worker in self.workers.drain(..) {
            // A panic was recorded as the failure of its file.
            let _ = worker.join();
        }
        let mut state = lock(&self.shared.state);
        match state.failed.take() {
            Some((_, error)) => Err(error),
            None if state.open == 0 => Ok(()),
            None => Err(io::Error::other("not every file was synced")),
        }
    }
}

impl Drop for Threads {
    // No file stays open once the copy is over, also after an error.
    fn drop(&mut self) {
        let _ = self.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn threads(
        limit: usize,
        hook: impl Fn(usize) -> io::Result<()> + Send + Sync + 'static,
    ) -> Threads {
        HOOK.set(Some(Arc::new(move |at, _| hook(at))));
        LIMIT.set(Some(limit));
        let threads = Threads::new();
        HOOK.set(None);
        LIMIT.set(None);
        threads
    }

    fn file() -> File {
        File::open("/dev/null").unwrap()
    }

    #[test]
    fn small_machines_and_descriptor_limits_get_fewer_threads() {
        for (cores, descriptors, expected) in [
            (32, Some(1024), 8),
            (4, None, 8),
            (2, Some(1024), 4),
            (1, Some(1 << 20), 2),
            (32, Some(256), 8),
            (32, Some(128), 4),
            (32, Some(63), 1),
            (32, Some(0), 0),
        ] {
            assert_eq!(
                limit(cores, descriptors),
                expected,
                "{cores} {descriptors:?}"
            );
        }
    }

    #[test]
    fn every_file_is_synced_within_the_limit() {
        let (now, most, all) = <(Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
        let mut threads = threads(3, {
            let (now, most, all) = (now.clone(), most.clone(), all.clone());
            move |_| {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
                now.fetch_sub(1, Ordering::SeqCst);
                all.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        for _ in 0..100 {
            threads.sync(file()).unwrap();
            assert!(lock(&threads.shared.state).open <= 3);
        }
        assert!(threads.workers.len() <= 3);
        threads.wait().unwrap();
        assert_eq!(all.load(Ordering::SeqCst), 100);
        assert!(most.load(Ordering::SeqCst) <= 3);
    }

    #[test]
    fn the_first_file_that_fails_is_reported() {
        // The second file fails long after the third and fourth did.
        for limit in [4, 1] {
            let mut threads = threads(limit, |at| {
                if at == 1 {
                    thread::sleep(Duration::from_millis(50));
                }
                match at {
                    0 => Ok(()),
                    _ => Err(io::Error::other(format!("file {at}"))),
                }
            });
            let walked = (0..4).try_for_each(|_| threads.sync(file()));
            let first = threads.wait().and(walked).unwrap_err();
            assert_eq!(first.to_string(), "file 1", "limit {limit}");
        }
    }

    #[test]
    fn a_failure_stops_the_copy() {
        let mut threads = threads(2, |_| Err(io::Error::other("full")));
        threads.object(Path::new("/object"));
        let synced = (0..100)
            .take_while(|_| threads.sync(file()).is_ok())
            .count();
        assert!(synced <= 3, "{synced}");
        assert_eq!(threads.wait().unwrap_err().to_string(), "/object: full");
    }

    #[test]
    fn a_panic_is_a_failure_and_never_blocks() {
        for limit in [2, 8] {
            let mut threads = threads(limit, |at| match at {
                2 => panic!("expected by this test"),
                _ => Ok(()),
            });
            let _ = (0..50).try_for_each(|_| threads.sync(file()));
            let error = threads.wait().unwrap_err().to_string();
            assert_eq!(error, "syncing a file stopped unexpectedly");
        }
    }
}
