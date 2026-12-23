//! Evaluate several packages at once, one evaluator per worker thread, and
//! hand the results over in order.
//!
//! The caller sees what it would see if it opened, evaluated and finished
//! one package after another: warnings, trust questions, the session's cache
//! settings and results all come in the order of the packages, on the
//! caller's thread. Only the evaluations overlap. They share a flake's
//! verified sources, which are read-only, and never an evaluator's heap.
use crate::flakeref::FlakeRef;
use crate::nix_config::{self, Applied};
use crate::realise::{Send, Session, evaluate};
use crate::source::Flake;
use crate::{Error, Reporter, Result, memory};
use jdix_core::progress;
use jdix_nix_build::{
    FetchedArchive, FetchedSources, Installable, LockedFetch, LockedFetcher, LockedFetches,
    ResolvedInstallable,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;

/// What one evaluation is assumed to need when another could start. A small
/// NixOS system peaks at 1.2 GiB, and larger ones pass 2 GiB.
const EVALUATION_MEMORY: u64 = 2 << 30;

/// The most distinct flakes to hold open at once. Each keeps its sources.
const MAX_FLAKES: usize = 8;

/// Whether to open another flake before its turn. A flake keeps up to a quarter
/// of the files this process may open, and the package before it may build.
fn files_to_spare() -> bool {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    let Some(limit) = limit else { return true };
    std::fs::read_dir("/dev/fd")
        .is_ok_and(|open| u64::try_from(open.count()).is_ok_and(|open| open <= limit / 4))
}

/// A package to evaluate.
#[derive(Clone, Debug)]
pub struct Package {
    pub flake: FlakeRef,
    pub attr: String,
}

/// An evaluated package and what it takes to realise it.
pub struct Evaluated<'a> {
    pub flake: &'a Flake,
    pub inputs: &'a FetchedSources,
    pub fetches: &'a LockedFetches<'a, Send>,
    pub resolved: ResolvedInstallable,
}

impl Session {
    /// Evaluate `packages` concurrently and call `finish` with each index and
    /// result in order, on this thread. While it runs, this session has that
    /// package's flake applied, as after [Session::open_available]. `None`
    /// marks a place in the order that has nothing to evaluate, and `finish`
    /// gets `None`.
    ///
    /// `finish` can build: it is called once the running evaluations have
    /// ended, and no other starts until it returns.
    ///
    /// Flakes and their inputs may all be read before the first call to
    /// `finish`, and a flake named more than once may be read once. If `finish`
    /// changes a flake that a later package names, that package may still
    /// come from the old one. Evaluate it in another call instead.
    ///
    /// An error from `finish` stops: no further evaluation starts and nothing
    /// more is reported. Later packages may already have been evaluated. To
    /// go on after a failed evaluation, return `Ok`.
    pub fn evaluate_packages<E>(
        &self,
        packages: &[Option<Package>],
        finish: impl FnMut(usize, Option<Result<Evaluated<'_>>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let threads = thread::available_parallelism().map_or(1, usize::from);
        self.evaluate_on(threads, packages, finish)
    }

    /// [Self::evaluate_packages] on at most this many worker threads.
    fn evaluate_on<E>(
        &self,
        threads: usize,
        packages: &[Option<Package>],
        mut finish: impl FnMut(usize, Option<Result<Evaluated<'_>>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let mut next = 0;
        while let Some(package) = packages.get(next) {
            if package.is_none() {
                finish(next, None)?;
                next += 1;
                continue;
            }
            let run = packages[next..].iter().map_while(Option::as_ref);
            next += self.batch(threads, next, run, &mut finish)?;
        }
        Ok(())
    }

    /// Evaluate as many of `packages` as can be opened ahead of their turn,
    /// at least one, and return how many that was.
    fn batch<'p, E>(
        &self,
        threads: usize,
        base: usize,
        packages: impl Iterator<Item = &'p Package>,
        finish: &mut impl FnMut(usize, Option<Result<Evaluated<'_>>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        let mut opened: Vec<(&FlakeRef, Opened)> = Vec::new();
        let mut slots: Vec<(usize, &str)> = Vec::new();
        let mut failed = None;
        for package in packages {
            let known = opened
                .iter()
                .position(|(flake, _)| **flake == package.flake);
            let index = match known {
                Some(index) => index,
                None => {
                    let new = if opened.is_empty() {
                        match self.open_now(&package.flake) {
                            Ok(new) => new,
                            Err(err) => {
                                finish(base, Some(Err(err)))?;
                                return Ok(1);
                            }
                        }
                    } else if opened.len() == MAX_FLAKES || !files_to_spare() {
                        break;
                    } else {
                        match self.open_ahead(&package.flake) {
                            Ahead::Open(new) => *new,
                            Ahead::Failed(refused) => {
                                failed = Some(refused);
                                break;
                            }
                            Ahead::Later => break,
                        }
                    };
                    opened.push((&package.flake, new));
                    opened.len() - 1
                }
            };
            slots.push((index, &package.attr));
        }

        let system = self.system();
        let environment = self.environment.as_ref();
        let downloads = Downloads::default();
        let mut jobs = VecDeque::new();
        let mut waiting = Vec::new();
        for (index, attr) in &slots {
            let fetches = Arc::new(self.fetches());
            let (send, receive) = mpsc::channel();
            jobs.push_back((&opened[*index].1, *attr, fetches.clone(), send));
            waiting.push((*index, *attr, fetches, receive));
        }
        let count = jobs.len();
        let queue = Queue::new(jobs, |held| {
            memory::available().is_some_and(|bytes| fits(bytes, held))
        });
        // Run the next evaluation, unless none is left.
        let step = || {
            let Some((opened, attr, fetches, send)) = queue.next() else {
                return false;
            };
            // Reported on its turn, like any other result.
            let result = catch_unwind(AssertUnwindSafe(|| {
                evaluate(
                    &opened.flake,
                    &opened.inputs,
                    &system,
                    Installable::Package(attr),
                    &Shared {
                        fetches: fetches.as_ref(),
                        downloads: &downloads,
                    },
                    environment,
                )
            }));
            let _ = send.send(result);
            drop(fetches);
            queue.done();
            true
        };
        let work = || while step() {};
        let progress = progress::context();
        thread::scope(|scope| {
            // However this ends, no further evaluation starts.
            let _stop = Stop(&queue);
            let workers = if count == 1 { 0 } else { threads.min(count) };
            let started = (0..workers)
                .map_while(|_| {
                    thread::Builder::new()
                        .spawn_scoped(scope, || progress::enter(progress.as_ref(), work))
                        .ok()
                })
                .count();
            for (offset, (index, attr, fetches, receive)) in waiting.into_iter().enumerate() {
                let (flake, opened) = &opened[index];
                // Without workers each evaluation runs on its turn. Nothing
                // is held then, so it never waits for this thread.
                if started == 0 {
                    step();
                }
                let answer = receive.recv().expect("a worker answers every job");
                // It may have needed an input that is there by now.
                if offset > 0
                    && matches!(answer, Ok(Err(_)))
                    && !opened.inputs.unavailable().is_empty()
                {
                    queue.pause();
                    self.evaluate_now(flake, attr, |result| finish(base + offset, Some(result)))?;
                    queue.delivered();
                    continue;
                }
                let ready = if offset == 0 {
                    // Opening the other flakes may have changed it.
                    self.apply(opened.applied.clone())
                } else {
                    self.reopen(
                        &opened.flake,
                        &opened.settings,
                        &opened.read,
                        &opened.fetched,
                    )
                };
                let result = ready.and_then(|()| match answer {
                    Ok(resolved) => resolved.map_err(|err| self.flake_error(&opened.flake, err)),
                    Err(panic) => resume_unwind(panic),
                });
                let evaluated = result.map(|resolved| {
                    self.warn_skipped(&opened.flake, &opened.inputs);
                    Evaluated {
                        flake: &opened.flake,
                        inputs: &opened.inputs,
                        fetches: &fetches,
                        resolved,
                    }
                });
                // It may build, and nothing here knows how much memory that
                // takes. After an error the queue stops instead.
                queue.pause();
                finish(base + offset, Some(evaluated))?;
                queue.delivered();
            }
            Ok(())
        })?;
        if let Some(refused) = failed {
            let error = self.refuse(*refused);
            finish(base + count, Some(Err(error)))?;
            return Ok(count + 1);
        }
        Ok(count)
    }

    /// Open a flake and evaluate one package of it, on this thread.
    fn evaluate_now<E>(
        &self,
        flake: &FlakeRef,
        attr: &str,
        finish: impl FnOnce(Result<Evaluated<'_>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let (flake, inputs) = match self.open_available(flake) {
            Ok(open) => open,
            Err(err) => return finish(Err(err)),
        };
        let fetches = self.fetches();
        let resolved = self.resolve(&flake, &inputs, Installable::Package(attr), &fetches);
        finish(resolved.map(|resolved| Evaluated {
            flake: &flake,
            inputs: &inputs,
            fetches: &fetches,
            resolved,
        }))
    }

    /// [Session::open_available], keeping what a later package of the same
    /// flake repeats.
    fn open_now(&self, flake: &FlakeRef) -> Result<Opened> {
        let read = Recorder::live(&*self.report);
        let mut flake = self.read(&read, flake)?;
        let settings = nix_config::read(&flake);
        let applied = self.trust.decide(&flake, &settings)?;
        self.apply(applied.clone())?;
        let fetched = Recorder::live(&*self.report);
        let inputs = self.available_inputs(&fetched, &mut flake)?;
        Ok(Opened {
            flake,
            inputs,
            settings,
            applied,
            read: read.messages(),
            fetched: fetched.messages(),
        })
    }

    /// Open a flake before its turn, saying nothing yet.
    fn open_ahead(&self, flake: &FlakeRef) -> Ahead {
        let read = Recorder::default();
        let mut flake = match self.read(&read, flake) {
            Ok(flake) => flake,
            // Nothing pins a local flake, so no check failed.
            Err(_) if matches!(flake, FlakeRef::Local { .. }) => return Ahead::Later,
            Err(error) => {
                return Ahead::Failed(Box::new(Refused {
                    opened: None,
                    read: read.messages(),
                    fetched: Vec::new(),
                    error,
                }));
            }
        };
        let settings = nix_config::read(&flake);
        if !settings.is_empty() {
            return Ahead::Later;
        }
        let Ok(applied) = self.trust.decide(&flake, &settings) else {
            return Ahead::Later;
        };
        if self.apply(applied.clone()).is_err() {
            return Ahead::Later;
        }
        let fetched = Recorder::default();
        let inputs = self.available_inputs(&fetched, &mut flake);
        let (read, fetched) = (read.messages(), fetched.messages());
        match inputs {
            Ok(inputs) => Ahead::Open(Box::new(Opened {
                flake,
                inputs,
                settings,
                applied,
                read,
                fetched,
            })),
            Err(err) if err.unavailable => Ahead::Later,
            Err(err) => Ahead::Failed(Box::new(Refused {
                opened: Some((flake, settings)),
                read,
                fetched,
                error: err.error,
            })),
        }
    }

    /// Say and decide what opening this flake again would, and return its
    /// error.
    fn refuse(&self, refused: Refused) -> Error {
        let Some((flake, settings)) = refused.opened else {
            replay(&refused.read, &*self.report);
            return refused.error;
        };
        match self.reopen(&flake, &settings, &refused.read, &refused.fetched) {
            Ok(()) => refused.error,
            Err(err) => err,
        }
    }

    /// Say and decide what opening this flake again would.
    fn reopen(
        &self,
        flake: &Flake,
        settings: &BTreeMap<String, String>,
        read: &[Message],
        fetched: &[Message],
    ) -> Result<()> {
        replay(read, &*self.report);
        self.apply(self.trust.decide(flake, settings)?)?;
        replay(fetched, &*self.report);
        Ok(())
    }
}

/// What opening a flake before its turn came to.
enum Ahead {
    Open(Box<Opened>),
    /// A source did not verify. Report that on its turn: another attempt
    /// could hide it.
    Failed(Box<Refused>),
    /// Open it on its turn. Its `nixConfig` needs a trust decision, which may
    /// ask and which chooses its caches, or something is not there yet and an
    /// earlier package may still provide it.
    Later,
}

/// A flake that did not verify, or that has such an input, and what it said
/// before and after the trust decision. `opened` is `None` in the first case.
struct Refused {
    opened: Option<(Flake, BTreeMap<String, String>)>,
    read: Vec<Message>,
    fetched: Vec<Message>,
    error: Error,
}

/// An open flake, and what it said before and after the trust decision.
struct Opened {
    flake: Flake,
    inputs: FetchedSources,
    settings: BTreeMap<String, String>,
    applied: Applied,
    read: Vec<Message>,
    fetched: Vec<Message>,
}

enum Message {
    Warn(String),
    Progress(String),
    Debug(String),
}

/// Keeps every message, and passes it on when live.
#[derive(Default)]
struct Recorder<'a> {
    messages: RefCell<Vec<Message>>,
    live: Option<&'a dyn Reporter>,
}

impl<'a> Recorder<'a> {
    fn live(report: &'a dyn Reporter) -> Self {
        Self {
            messages: RefCell::default(),
            live: Some(report),
        }
    }

    fn messages(self) -> Vec<Message> {
        self.messages.into_inner()
    }

    fn add(&self, message: Message) {
        if let Some(report) = self.live {
            replay(std::slice::from_ref(&message), report);
        }
        self.messages.borrow_mut().push(message);
    }
}

impl Reporter for Recorder<'_> {
    fn warn(&self, message: &str) {
        self.add(Message::Warn(message.to_owned()));
    }

    fn progress(&self, message: &str) {
        self.add(Message::Progress(message.to_owned()));
    }

    fn debug(&self, message: &str) {
        self.add(Message::Debug(message.to_owned()));
    }
}

fn replay(messages: &[Message], report: &dyn Reporter) {
    for message in messages {
        match message {
            Message::Warn(text) => report.warn(text),
            Message::Progress(text) => report.progress(text),
            Message::Debug(text) => report.debug(text),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fetches under way in any evaluation. Each evaluation has its own fetch
/// budget, as it would alone, but the same source is downloaded once: the
/// others wait, then find it in the cache.
type Downloads = Mutex<HashMap<LockedFetch, Arc<Mutex<()>>>>;

struct Shared<'a> {
    fetches: &'a dyn LockedFetcher,
    downloads: &'a Downloads,
}

impl LockedFetcher for Shared<'_> {
    fn fetch(&self, request: &LockedFetch) -> std::result::Result<FetchedArchive<'_>, String> {
        let turn = lock(self.downloads)
            .entry(request.clone())
            .or_default()
            .clone();
        let _turn = lock(&turn);
        self.fetches.fetch(request)
    }
}

/// Whether another evaluation fits in `available` bytes next to `held` ones.
/// Those may not have grown to their full size yet, so each still counts in
/// full.
fn fits(available: u64, held: usize) -> bool {
    let evaluations = u64::try_from(held).unwrap_or(u64::MAX).saturating_add(1);
    available >= evaluations.saturating_mul(EVALUATION_MEMORY)
}

/// Jobs handed out in order. A job is held from its start until its result
/// is delivered. One may always be held; another starts only when `admits`
/// allows that many held jobs one more. Results are delivered in order too,
/// so the next one due is always held or free to start.
struct Queue<J, A> {
    state: Mutex<State<J>>,
    changed: Condvar,
    admits: A,
}

struct State<J> {
    jobs: VecDeque<J>,
    running: usize,
    held: usize,
    paused: bool,
}

impl<J, A: Fn(usize) -> bool> Queue<J, A> {
    fn new(jobs: VecDeque<J>, admits: A) -> Self {
        Self {
            state: Mutex::new(State {
                jobs,
                running: 0,
                held: 0,
                paused: false,
            }),
            changed: Condvar::new(),
            admits,
        }
    }

    /// The next job, once it may start, or `None` when none is left. Call
    /// [Self::done] when it ends and [Self::delivered] after that.
    fn next(&self) -> Option<J> {
        let mut state = lock(&self.state);
        loop {
            if state.jobs.is_empty() {
                return None;
            }
            if !state.paused && (state.held == 0 || (self.admits)(state.held)) {
                state.running += 1;
                state.held += 1;
                return state.jobs.pop_front();
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn done(&self) {
        lock(&self.state).running -= 1;
        self.changed.notify_all();
    }

    /// Start no job until [Self::delivered], and wait for the running ones.
    fn pause(&self) {
        let mut state = lock(&self.state);
        state.paused = true;
        while state.running > 0 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The result of one ended job is no longer held. Ends a pause.
    fn delivered(&self) {
        let mut state = lock(&self.state);
        state.held -= 1;
        state.paused = false;
        drop(state);
        self.changed.notify_all();
    }

    fn stop(&self) {
        // Drop the jobs after the lock is released.
        let jobs = std::mem::take(&mut lock(&self.state).jobs);
        self.changed.notify_all();
        drop(jobs);
    }
}

struct Stop<'a, J, A: Fn(usize) -> bool>(&'a Queue<J, A>);

impl<J, A: Fn(usize) -> bool> Drop for Stop<'_, J, A> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[cfg(test)]
mod tests;
