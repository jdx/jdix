//! Jobs on a few threads, with the outcome of doing each in turn.
//!
//! A walk numbers its jobs in walk order and goes on while they run.
//! Whichever fails first, the failure reported is that of the lowest number,
//! as when the walk does each job itself and stops at the first failure. A
//! job that panics fails.
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

/// At most this many threads work for one walk.
pub(super) const MOST_THREADS: usize = 8;
/// At most this many jobs wait or run, however small, so a tree of many
/// empty files cannot queue a job and its paths for each.
pub(super) const MOST_JOBS: usize = 8 * MOST_THREADS;
/// At most this many bytes belong to jobs that wait or run, unless one job
/// alone has more.
const MOST_BYTES: usize = 256 << 20;

/// One job. It is given its number.
pub(super) type Work = Box<dyn FnOnce(usize) -> io::Result<()> + Send>;

pub(super) struct Ordered {
    threads: usize,
    shared: Arc<Shared>,
    jobs: Option<mpsc::Sender<Job>>,
    receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
    workers: Vec<JoinHandle<()>>,
    next: usize,
    /// Named in the errors of the jobs that follow.
    object: Option<Arc<Path>>,
}

struct Job {
    at: usize,
    bytes: usize,
    object: Option<Arc<Path>>,
    work: Work,
}

struct Shared {
    /// What a job does, for the error of one that panics.
    what: &'static str,
    state: Mutex<State>,
    room: Condvar,
}

#[derive(Default)]
struct State {
    /// Jobs waiting or running.
    jobs: usize,
    /// Their bytes.
    bytes: usize,
    /// The failure with the lowest number so far.
    failed: Option<(usize, io::Error)>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn failed_before(&self, at: usize) -> bool {
        (lock(&self.state).failed.as_ref()).is_some_and(|(first, _)| *first < at)
    }

    fn run(&self, job: Job) {
        let Job {
            at,
            bytes,
            object,
            work,
        } = job;
        // Declared before the work runs, so that whatever that holds, such
        // as an open file, is gone before its place is given to another.
        let mut done = Done {
            shared: self,
            at,
            bytes,
            object,
            result: Err(io::Error::other(format!(
                "{} stopped unexpectedly",
                self.what
            ))),
        };
        // A later job cannot change which failure is first.
        done.result = match self.failed_before(at) {
            true => {
                drop(work);
                Ok(())
            }
            false => work(at),
        };
    }
}

/// Records a job's result and frees its place.
struct Done<'a> {
    shared: &'a Shared,
    at: usize,
    bytes: usize,
    object: Option<Arc<Path>>,
    result: io::Result<()>,
}

impl Drop for Done<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.state);
        state.jobs -= 1;
        state.bytes -= self.bytes;
        if let Err(error) = std::mem::replace(&mut self.result, Ok(())) {
            let error = match &self.object {
                Some(object) => {
                    io::Error::new(error.kind(), format!("{}: {error}", object.display()))
                }
                None => error,
            };
            state.fail(self.at, error);
        }
        drop(state);
        self.shared.room.notify_all();
    }
}

impl State {
    fn fail(&mut self, at: usize, error: io::Error) {
        if self.failed.as_ref().is_none_or(|(first, _)| at < *first) {
            self.failed = Some((at, error));
        }
    }
}

impl Ordered {
    /// Run jobs on up to `threads` threads, each started once it is needed.
    /// Without any, the caller does each job in turn. `what` names a job.
    pub(super) fn new(threads: usize, what: &'static str) -> Self {
        let (jobs, receiver) = mpsc::channel();
        Self {
            threads,
            shared: Arc::new(Shared {
                what,
                state: Mutex::default(),
                room: Condvar::new(),
            }),
            jobs: Some(jobs),
            receiver: Arc::new(Mutex::new(receiver)),
            workers: Vec::new(),
            next: 0,
            object: None,
        }
    }

    /// Name `object` in the errors of the jobs that follow.
    #[cfg(target_os = "linux")]
    pub(super) fn object(&mut self, object: &Path) {
        self.object = Some(object.into());
    }

    /// The number of the next job.
    #[cfg(target_os = "linux")]
    pub(super) fn next(&self) -> usize {
        self.next
    }

    #[cfg(target_os = "linux")]
    pub(super) fn threads(&self) -> usize {
        self.threads
    }

    /// Do `work`, which holds up to `bytes` bytes in memory, once fewer than
    /// `most` jobs wait or run. Once any job has failed this returns an
    /// error, which only stops the walk: [Self::finish] has the failure.
    pub(super) fn run(&mut self, bytes: usize, most: usize, work: Work) -> io::Result<()> {
        let mut state = lock(&self.shared.state);
        while state.failed.is_none()
            && state.jobs > 0
            && (state.jobs >= most || state.bytes > 0 && state.bytes + bytes > MOST_BYTES)
        {
            state = (self.shared.room.wait(state)).unwrap_or_else(PoisonError::into_inner);
        }
        if state.failed.is_some() {
            return Err(self.stopped());
        }
        // One more thread only when every one there may be busy.
        if self.workers.len() < self.threads && state.jobs >= self.workers.len() {
            let shared = Arc::clone(&self.shared);
            let receiver = Arc::clone(&self.receiver);
            let worker = thread::Builder::new().spawn(move || {
                loop {
                    // Hold the receiver only while waiting for a job.
                    let job = lock(&receiver).recv();
                    let Ok(job) = job else { break };
                    shared.run(job);
                }
            });
            match worker {
                Ok(worker) => self.workers.push(worker),
                // Make do with those there are, if any.
                Err(_) => self.threads = self.workers.len(),
            }
        }
        state.jobs += 1;
        state.bytes += bytes;
        drop(state);
        let job = Job {
            at: self.reserve(),
            bytes,
            object: self.object.clone(),
            work,
        };
        if self.workers.is_empty() {
            self.shared.run(job);
            return match lock(&self.shared.state).failed {
                Some(_) => Err(self.stopped()),
                None => Ok(()),
            };
        }
        // The receiver lives as long as `self`, so this cannot fail.
        match self.jobs.as_ref().map(|jobs| jobs.send(job)) {
            Some(Ok(())) => Ok(()),
            _ => Err(self.stopped()),
        }
    }

    fn stopped(&self) -> io::Error {
        io::Error::other(format!("{} failed", self.shared.what))
    }

    /// Take the next number for a job done elsewhere, whose failure is
    /// passed to [Self::fail].
    pub(super) fn reserve(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    /// Record the failure of the job numbered `at` by [Self::reserve], and
    /// return an error that stops the walk.
    pub(super) fn fail(&self, at: usize, error: io::Error) -> io::Error {
        lock(&self.shared.state).fail(at, error);
        self.stopped()
    }

    /// Wait until every job is done, and return the failure with the lowest
    /// number, if any, with that number. No job runs after this.
    pub(super) fn finish(&mut self) -> Option<(usize, io::Error)> {
        self.jobs.take();
        for worker in self.workers.drain(..) {
            // A panic was recorded as the failure of its job.
            let _ = worker.join();
        }
        let mut state = lock(&self.shared.state);
        let left = (state.jobs > 0).then(|| (self.next, self.stopped()));
        state.failed.take().or(left)
    }
}

impl Drop for Ordered {
    // A walk that stops early still waits for its jobs, so that nothing is
    // open or written once it is over.
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn run(
        jobs: &mut Ordered,
        work: impl FnOnce(usize) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        jobs.run(0, MOST_JOBS, Box::new(work))
    }

    #[test]
    fn every_job_runs_once_within_the_limits() {
        for threads in [0, 1, 3] {
            let (now, most, all) =
                <(Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
            let mut jobs = Ordered::new(threads, "a test job");
            for _ in 0..100 {
                let (now, most, all) = (now.clone(), most.clone(), all.clone());
                let work = move |_| {
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(1));
                    now.fetch_sub(1, Ordering::SeqCst);
                    all.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                };
                jobs.run(0, 5, Box::new(work)).unwrap();
                assert!(lock(&jobs.shared.state).jobs <= 5);
            }
            assert!(jobs.workers.len() <= threads);
            assert!(jobs.finish().is_none());
            assert_eq!(all.load(Ordering::SeqCst), 100);
            assert!(most.load(Ordering::SeqCst) <= threads.max(1));
        }
    }

    #[test]
    fn waiting_jobs_are_bounded_by_their_bytes() {
        let mut jobs = Ordered::new(4, "a test job");
        let (now, most) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
        // Three fit at a time. One larger than all that runs alone.
        for bytes in [80 << 20, 80 << 20, 80 << 20, 80 << 20, 600 << 20, 80 << 20] {
            let (now, most) = (now.clone(), most.clone());
            let work = move |_| {
                let held = now.fetch_add(bytes, Ordering::SeqCst) + bytes;
                assert!(held <= MOST_BYTES || held == bytes);
                most.fetch_max(held, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(10));
                now.fetch_sub(bytes, Ordering::SeqCst);
                Ok(())
            };
            jobs.run(bytes, MOST_JOBS, Box::new(work)).unwrap();
        }
        assert!(jobs.finish().is_none());
        assert_eq!(most.load(Ordering::SeqCst), 600 << 20);
    }

    #[test]
    fn waiting_jobs_are_bounded_by_their_number() {
        let gate = Arc::new(std::sync::RwLock::new(()));
        let held = gate.write().unwrap();
        let mut jobs = Ordered::new(MOST_THREADS, "a test job");
        let shared = Arc::clone(&jobs.shared);
        let queued = || lock(&shared.state).jobs;
        thread::scope(|scope| {
            let walk = scope.spawn(|| {
                for _ in 0..3 * MOST_JOBS {
                    let gate = gate.clone();
                    run(&mut jobs, move |_| {
                        drop(gate.read());
                        Ok(())
                    })
                    .unwrap();
                }
                jobs.finish()
            });
            let start = Instant::now();
            while queued() < MOST_JOBS && start.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(50));
            let most = queued();
            drop(held);
            assert_eq!(most, MOST_JOBS);
            assert!(walk.join().unwrap().is_none());
        });
    }

    #[test]
    fn the_failure_with_the_lowest_number_is_reported() {
        // The second job fails long after the third and fourth did.
        for threads in [4, 1, 0] {
            let mut jobs = Ordered::new(threads, "a test job");
            for _ in 0..4 {
                let _ = run(&mut jobs, |at| {
                    if at == 1 {
                        thread::sleep(Duration::from_millis(50));
                    }
                    match at {
                        0 => Ok(()),
                        _ => Err(io::Error::other(format!("job {at}"))),
                    }
                });
            }
            let (at, error) = jobs.finish().unwrap();
            assert_eq!((at, error.to_string()), (1, "job 1".to_owned()));
        }
    }

    #[test]
    fn a_failure_stops_the_walk_and_names_the_object() {
        for threads in [2, 0] {
            let mut jobs = Ordered::new(threads, "a test job");
            jobs.object = Some(Path::new("/object").into());
            let full = |_| Err(io::Error::from(io::ErrorKind::StorageFull));
            let queued = (0..100_000)
                .take_while(|_| run(&mut jobs, full).is_ok())
                .count();
            assert!(queued < 100_000);
            let (at, error) = jobs.finish().unwrap();
            assert_eq!((at, error.kind()), (0, io::ErrorKind::StorageFull));
            assert!(error.to_string().starts_with("/object: "), "{error}");
        }
    }

    #[test]
    fn a_reserved_number_keeps_its_place() {
        let mut jobs = Ordered::new(2, "a test job");
        let at = jobs.reserve();
        run(&mut jobs, |_| Err(io::Error::other("queued"))).unwrap();
        let _ = jobs.fail(at, io::Error::other("reserved"));
        assert_eq!(jobs.finish().unwrap().1.to_string(), "reserved");
    }

    #[test]
    fn a_panic_is_a_failure_and_never_blocks() {
        for threads in [2, 8] {
            let mut jobs = Ordered::new(threads, "a test job");
            let _ = (0..500).try_for_each(|_| {
                run(&mut jobs, |at| match at {
                    2 => panic!("expected by this test"),
                    _ => Ok(()),
                })
            });
            let (at, error) = jobs.finish().unwrap();
            let expected = "a test job stopped unexpectedly";
            assert_eq!((at, error.to_string().as_str()), (2, expected));
        }
    }
}
