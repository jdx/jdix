//! A few threads for one relocation, with the outcome of a single one.
//!
//! The limits are for the whole process, since several builds can prepare
//! their inputs at the same time. The thread that asks always works too and
//! never waits, so each relocation gets on however busy the others are. What
//! the other threads hold in memory comes on top of that, up to [ROOM].
use jdix_core::{checks, progress};
use std::cmp::Reverse;
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

/// At most this many threads work for one relocation, and never more than the
/// machine has cores. With 6, a build on an M4 was not clearly faster: the median
/// of 8 runs was 8.0 s instead of 8.3 s.
const MOST: usize = 4;
/// At most this many bytes belong to the jobs of all threads that help. An
/// 8 GB Mac has room for that beside the build and what else runs.
const ROOM: usize = 512 << 20;
/// Trees are walked recursively, as deep as on the threads that run builds.
pub(crate) const STACK: usize = 8 << 20;

/// What a job takes.
#[derive(Clone, Copy, Default)]
pub(crate) struct Job {
    /// Those with the most work start first, so that none is left at the end.
    pub work: u64,
    /// What it can hold in memory.
    pub bytes: usize,
}

struct InUse {
    threads: usize,
    bytes: usize,
}

/// What the helping threads of every relocation use now.
static IN_USE: Mutex<InUse> = Mutex::new(InUse {
    threads: 0,
    bytes: 0,
});
/// Some of it was given back, or a relocation has no jobs left.
static CHANGED: Condvar = Condvar::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Do `work` for the number of each job, and return the results in that order.
/// Of several failures the one with the lowest number is returned, as when one
/// thread does the jobs in turn and stops at the first.
pub(crate) fn each<T: Send>(
    jobs: &[Job],
    work: impl Fn(usize) -> io::Result<T> + Sync,
) -> io::Result<Vec<T>> {
    let mut waiting: Vec<_> = jobs.iter().copied().enumerate().collect();
    // Taken from the end.
    waiting.sort_by_key(|(at, job)| (job.work, Reverse(*at)));
    let waiting = Waiting(Mutex::new(waiting));
    let results = Mutex::new(jobs.iter().map(|_| None).collect::<Vec<_>>());
    let run = |at: usize| {
        let result = work(at);
        if result.is_err() {
            // A later job cannot change which failure is first.
            lock(&waiting.0).retain(|(other, _)| *other < at);
        }
        lock(&results)[at] = Some(result);
    };
    let cores = thread::available_parallelism().map_or(1, usize::from);
    // For the checks that a job reports.
    let context = progress::context();
    let mut helpers = Helpers::new(most().min(cores).min(jobs.len()).saturating_sub(1));
    thread::scope(|scope| {
        let mut started = 0;
        for _ in 0..helpers.0 {
            let help = || {
                progress::enter(context.as_ref(), || {
                    while let Some((at, _held)) = waiting.fitting() {
                        run(at);
                    }
                });
            };
            let thread = thread::Builder::new().stack_size(STACK);
            // Make do with those there are.
            if thread.spawn_scoped(scope, help).is_err() {
                break;
            }
            started += 1;
        }
        helpers.keep(started);
        // Also when a job panics, so that no helper waits for ever.
        let _done = Done(&waiting);
        while let Some(at) = waiting.next() {
            run(at);
        }
    });
    let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
    // Only the first failure is returned. One of another job can say that something is
    // wrong when that one doesn't, as with a full disk.
    let failures = results
        .iter()
        .flatten()
        .filter_map(|result| result.as_ref().err());
    note(failures.skip(1));
    // Those after a failure may be missing.
    results.into_iter().map_while(|result| result).collect()
}

/// Report the `failures` that are not returned, if they say that something is wrong.
pub(crate) fn note<'a>(failures: impl Iterator<Item = &'a io::Error>) {
    use io::ErrorKind::{InvalidData, UnexpectedEof};
    for error in failures {
        if matches!(error.kind(), InvalidData | UnexpectedEof) {
            checks::judge("relocation", error);
        }
    }
}

struct Waiting(Mutex<Vec<(usize, Job)>>);

impl Waiting {
    fn next(&self) -> Option<usize> {
        lock(&self.0).pop().map(|(at, _)| at)
    }

    /// The next job that there is room for beside the others that run, waiting
    /// for room if necessary. None once no job is left.
    fn fitting(&self) -> Option<(usize, Held)> {
        let mut in_use = lock(&IN_USE);
        loop {
            let mut waiting = lock(&self.0);
            if waiting.is_empty() {
                return None;
            }
            let room = ROOM.saturating_sub(in_use.bytes);
            if let Some(place) = waiting.iter().rposition(|(_, job)| job.bytes <= room) {
                let (at, job) = waiting.remove(place);
                in_use.bytes += job.bytes;
                return Some((at, Held(job.bytes)));
            }
            drop(waiting);
            in_use = CHANGED.wait(in_use).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct Done<'a>(&'a Waiting);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        lock(&self.0.0).clear();
        // A helper that has just seen a job waits by the time this is locked.
        drop(lock(&IN_USE));
        CHANGED.notify_all();
    }
}

/// The memory of a helper's job.
struct Held(usize);

impl Drop for Held {
    fn drop(&mut self) {
        lock(&IN_USE).bytes -= self.0;
        CHANGED.notify_all();
    }
}

/// The threads that one call may start.
struct Helpers(usize);

impl Helpers {
    fn new(wanted: usize) -> Self {
        let mut in_use = lock(&IN_USE);
        let count = wanted.min((MOST - 1).saturating_sub(in_use.threads));
        in_use.threads += count;
        Self(count)
    }

    /// Leave all but `count` to other relocations.
    fn keep(&mut self, count: usize) {
        let unused = self.0.saturating_sub(count);
        self.0 -= unused;
        lock(&IN_USE).threads -= unused;
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        lock(&IN_USE).threads -= self.0;
    }
}

#[cfg(not(test))]
fn most() -> usize {
    MOST
}

// Tests count what the thread that asks does, so it works alone unless a test
// is about the others.
#[cfg(test)]
thread_local! {
    static THREADS: std::cell::Cell<usize> = const { std::cell::Cell::new(1) };
}

#[cfg(test)]
fn most() -> usize {
    THREADS.get()
}

/// Run `f` with at most `threads` threads. One such test runs at a time.
#[cfg(test)]
pub(crate) fn with<T>(threads: usize, f: impl FnOnce() -> T) -> T {
    static ALONE: Mutex<()> = Mutex::new(());
    let _alone = lock(&ALONE);
    let before = THREADS.replace(threads);
    let result = f();
    THREADS.set(before);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    fn job(work: u64, bytes: usize) -> Job {
        Job { work, bytes }
    }

    fn unused() -> bool {
        let in_use = lock(&IN_USE);
        in_use.threads == 0 && in_use.bytes == 0
    }

    #[test]
    fn results_are_in_order_whatever_runs_first() {
        for threads in [1, 2, MOST] {
            with(threads, || {
                let jobs: Vec<_> = (0..100).map(|n| job(n % 7, 0)).collect();
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let done = each(&jobs, |at| {
                    most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                    thread::sleep(Duration::from_millis(1));
                    now.fetch_sub(1, SeqCst);
                    Ok(at)
                });
                assert_eq!(done.unwrap(), (0..100).collect::<Vec<_>>());
                assert!(most.into_inner() <= threads);
                assert!(unused());
            });
        }
        assert!(each(&[], |_| Ok(())).unwrap().is_empty());
    }

    #[test]
    fn the_failure_with_the_lowest_number_is_returned() {
        // The first to fail by number has the least work and takes longest.
        for threads in [1, 2, MOST] {
            with(threads, || {
                let jobs: Vec<_> = (0..20).map(|n| job(n, 0)).collect();
                let done = each(&jobs, |at| match at {
                    0..3 => Ok(()),
                    3 => {
                        thread::sleep(Duration::from_millis(30));
                        Err(io::Error::other("job 3"))
                    }
                    _ => Err(io::Error::other(format!("job {at}"))),
                });
                assert_eq!(done.unwrap_err().to_string(), "job 3");
                assert!(unused());
            });
        }
    }

    /// As with a full disk at one object, and a damaged one after it.
    #[test]
    fn a_failed_check_is_noted_behind_another_failure() {
        use io::ErrorKind::{InvalidData, NotFound, StorageFull, Unsupported};
        for threads in [1, 2] {
            with(threads, || {
                let failed = |second: io::ErrorKind| {
                    // The second has more work, so it starts before the first can fail.
                    let jobs = [job(1, 0), job(2, 0)];
                    let (done, noted) = checks::watch_all(|| {
                        each(&jobs, |at| Err::<(), _>([StorageFull, second][at].into()))
                    });
                    assert_eq!(done.unwrap_err().kind(), StorageFull);
                    noted
                };
                assert!(failed(InvalidData).first_failed().is_some());
                for harmless in [StorageFull, Unsupported, NotFound] {
                    assert_eq!(failed(harmless).iter().count(), 0);
                }
            });
        }
    }

    /// Whichever thread does the job. Where no other one can start, it is this one.
    #[test]
    fn a_job_reports_to_the_watch_of_its_caller() {
        with(2, || {
            let (_, noted) = checks::watch_all(|| {
                each(&[job(1, 0); 20], |at| {
                    thread::sleep(Duration::from_millis(1));
                    checks::refused(at);
                    Ok(())
                })
            });
            assert_eq!(noted.iter().count(), 20);
        });
    }

    #[test]
    fn helpers_stay_within_the_memory() {
        with(MOST, || {
            let caller = thread::current().id();
            let held = AtomicUsize::new(0);
            // The largest is never for a helper.
            let large = ROOM + 1;
            let sizes = [large, ROOM / 2, ROOM / 2, ROOM, ROOM / 3, 0, large, 1];
            let jobs: Vec<_> = sizes.iter().map(|bytes| job(1, *bytes)).collect();
            let done = each(&jobs, |at| {
                if thread::current().id() != caller {
                    let now = held.fetch_add(sizes[at], SeqCst) + sizes[at];
                    thread::sleep(Duration::from_millis(5));
                    held.fetch_sub(sizes[at], SeqCst);
                    assert!(now <= ROOM);
                }
                Ok(())
            });
            assert_eq!(done.unwrap().len(), sizes.len());
            assert!(unused());
        });
    }

    /// Several builds prepare their inputs at the same time.
    #[test]
    fn all_relocations_share_the_limits() {
        with(MOST, || {
            let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
            thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        THREADS.set(MOST);
                        let done = each(&[job(1, ROOM / 2); 20], |_| {
                            most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                            thread::sleep(Duration::from_millis(1));
                            now.fetch_sub(1, SeqCst);
                            Ok(())
                        });
                        assert_eq!(done.unwrap().len(), 20);
                    });
                }
            });
            // Each of the four works itself, and two helpers fit.
            assert!(most.into_inner() <= 4 + 2);
            assert!(unused());
        });
    }

    #[test]
    fn threads_that_did_not_start_are_left_to_others() {
        with(MOST, || {
            let mut helpers = Helpers::new(MOST);
            assert_eq!(helpers.0, MOST - 1);
            assert_eq!(Helpers::new(MOST).0, 0);
            helpers.keep(1);
            assert_eq!(Helpers::new(MOST).0, MOST - 2);
            drop(helpers);
            assert!(unused());
        });
    }

    #[test]
    fn a_panic_ends_every_thread() {
        with(MOST, || {
            for at_panic in [0, 5] {
                let jobs = [job(1, ROOM + 1); 6];
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    each(&jobs, |at| {
                        assert_ne!(at, at_panic, "expected in this test");
                        Ok(())
                    })
                }));
                assert!(done.is_err());
                assert!(unused());
            }
        });
    }
}
