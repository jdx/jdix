//! Evaluate several packages at once, one evaluator per worker thread, and
//! hand the results over in order.
//!
//! The caller sees what it would see if it opened, evaluated and finished
//! one package after another: warnings, trust questions, the session's cache
//! settings and results all come in the order of the packages, on the
//! caller's thread. Only the evaluations overlap. They share a flake's
//! verified sources, which are read-only, and never an evaluator's heap.
//!
//! An evaluation that reads the output of a derivation stops, as that can start a
//! build. It is done again on its package's turn, on the caller's thread.
//!
//! A package whose saved evaluation still holds is not evaluated. A flake's
//! inputs are fetched for the first of its packages that is.
use crate::flakeref::FlakeRef;
use crate::imports::{self, Import, Imports, Later};
use crate::nix_config;
use crate::realise::{Evaluation, Found, InputError, Inputs, Missing, Send, Session, evaluate};
use crate::source::Flake;
use crate::{Error, Reporter, Result, memory};
use jdix_core::progress;
use jdix_nix_build::activation::Reuse;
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
/// NixOS system peaks at 1.2 GiB. This is no upper bound: listing the outputs
/// of a flake with many NixOS systems peaks at 4.2 GiB, so several that large at
/// once can use more memory than there is. Nothing tells a large evaluation from
/// a small one when it starts, and assuming 4 GiB makes small ones wait.
const EVALUATION_MEMORY: u64 = 2 << 30;

/// The most distinct flakes to hold open at once. Each keeps its sources.
const MAX_FLAKES: usize = 8;

/// The most saved evaluations to hold at once. Each is a whole derivation
/// graph, and none waits for memory in the queue.
const MAX_SAVED: usize = 8;

/// The most bytes of fetched sources that lookups of evaluations hold at once,
/// apart from the last one's.
const MAX_SAVED_SOURCES: usize = 256 << 20;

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
    pub fetches: &'a LockedFetches<'a, Send>,
    pub resolved: ResolvedInstallable,
    pub(crate) inputs: &'a Inputs,
}

impl<'a> Evaluated<'a> {
    /// The flake's locked inputs, as [Evaluation::inputs].
    pub fn inputs(&self, session: &Session) -> Result<&'a FetchedSources> {
        Ok(self.inputs.get(session, self.flake)?)
    }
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
    /// For each package, a saved evaluation is returned as by
    /// [Session::evaluate_available].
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
        let mut slots = Vec::new();
        let mut saved = 0;
        let mut sources = 0;
        let mut failed = None;
        for package in packages {
            if saved == MAX_SAVED || sources >= MAX_SAVED_SOURCES {
                break;
            }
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
                                failed = Some(*refused);
                                break;
                            }
                            Ahead::Later => break,
                        }
                    };
                    opened.push((&package.flake, new));
                    opened.len() - 1
                }
            };
            let new = &mut opened[index].1;
            let fetches = Arc::new(self.fetches());
            let found = self.find(
                &new.flake,
                &new.inputs.applied,
                Installable::Package(&package.attr),
                &fetches,
            );
            if matches!(found, Found::Evaluate(_)) && new.inputs.fetched().is_none() {
                match self.fetch(new, slots.is_empty()) {
                    Ok(()) => {}
                    Err(err) if slots.is_empty() => {
                        finish(base, Some(Err(err.into())))?;
                        return Ok(1);
                    }
                    // An earlier package may still provide it.
                    Err(err) if err.unavailable => break,
                    Err(err) => {
                        failed = Some(Refused {
                            opened: Some(index),
                            read: Vec::new(),
                            error: err.error,
                        });
                        break;
                    }
                }
            }
            if matches!(found, Found::Saved(_)) {
                saved += 1;
            }
            // Also without a match, as the evaluation then uses what was fetched.
            sources += fetches.fetched().map(|(_, nar)| nar.len()).sum::<usize>();
            slots.push((index, package.attr.as_str(), fetches, found));
        }

        let system = self.system();
        let environment = self.environment.as_ref();
        let import = self.import_from_derivation;
        let downloads = Downloads::default();
        let mut jobs = VecDeque::new();
        let mut waiting = Vec::new();
        for (index, attr, fetches, found) in slots {
            let turn = match found {
                Found::Saved(resolved) => Turn::Saved(resolved),
                Found::Evaluate(saving) => {
                    let (send, receive) = mpsc::channel();
                    let opened = &opened[index].1;
                    let inputs = opened.inputs.fetched().expect("fetched for this package");
                    jobs.push_back((&opened.flake, inputs, attr, fetches.clone(), saving, send));
                    Turn::Job(receive)
                }
            };
            waiting.push((index, attr, fetches, turn));
        }
        let packages = waiting.len();
        let count = jobs.len();
        let queue = Queue::new(jobs, |held| {
            memory::available().is_some_and(|bytes| fits(bytes, held))
        });
        // Run the next evaluation, unless none is left.
        let step = |imports: Option<&dyn Import>| {
            let Some((flake, inputs, attr, fetches, saving, send)) = queue.next() else {
                return false;
            };
            let later = Later::default();
            let refusing = import && imports::enabled_for(flake);
            let imports = imports.or_else(|| refusing.then_some(&later as _));
            // Reported on its turn, like any other result.
            let result = catch_unwind(AssertUnwindSafe(|| {
                evaluate(
                    (flake, inputs),
                    &system,
                    Installable::Package(attr),
                    &Shared {
                        fetches: fetches.as_ref(),
                        downloads: &downloads,
                    },
                    environment,
                    saving,
                    imports,
                )
            }));
            let _ = send.send((result, later.wanted()));
            drop(fetches);
            queue.done();
            true
        };
        let work = || while step(None) {};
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
            for (offset, (index, attr, fetches, turn)) in waiting.into_iter().enumerate() {
                let (flake, opened) = &opened[index];
                let mut imports = None;
                let ((answer, wanted), fetched) = match turn {
                    Turn::Saved(resolved) => ((Ok(Ok((*resolved, Some(Reuse::Hit)))), false), None),
                    Turn::Job(receive) => {
                        let fetched = opened.inputs.fetched();
                        // Without workers each evaluation runs on its turn. Nothing
                        // is held then, so it never waits for this thread.
                        if started == 0 {
                            // The first flake is open with its own settings.
                            if offset == 0
                                && let Some(inputs) = fetched
                            {
                                imports = Imports::new(self, &opened.flake, inputs, &fetches);
                            }
                            step(imports.as_ref().map(|imports| imports as _));
                        }
                        let answer = receive.recv().expect("a worker answers every job");
                        (answer, fetched)
                    }
                };
                // Only a job holds a place in the queue.
                let resume = || match fetched {
                    Some(_) => queue.delivered(),
                    None => queue.resume(),
                };
                // It may have needed an input that is there by now.
                if offset > 0
                    && matches!(answer, Ok(Err(_)))
                    && fetched.is_some_and(|inputs| !inputs.unavailable().is_empty())
                {
                    queue.pause();
                    self.evaluate_now(flake, attr, |result| finish(base + offset, Some(result)))?;
                    resume();
                    continue;
                }
                // The first flake was opened on its turn.
                let ready = if offset == 0 {
                    Ok(())
                } else {
                    self.reopen(opened, fetched.is_some())
                };
                let result = ready.and_then(|()| match (answer, fetched) {
                    (Ok(Err(_)), Some(inputs)) if wanted => {
                        // It may build now, as in `finish`.
                        queue.pause();
                        let package = Installable::Package(attr);
                        let resolved = self.resolve(&opened.flake, inputs, package, &fetches)?;
                        Ok((resolved, None))
                    }
                    (Ok(resolved), _) => resolved
                        .map_err(|err| self.evaluation_error(&opened.flake, err, imports.take())),
                    (Err(panic), _) => resume_unwind(panic),
                });
                // It locks the runtime, which `finish` needs.
                drop(imports);
                let evaluated = result.map(|(resolved, reuse)| {
                    if let Some(inputs) = fetched {
                        self.warn_skipped(&opened.flake, inputs);
                    }
                    self.report_reuse(&opened.flake, reuse.as_ref());
                    Evaluated {
                        flake: &opened.flake,
                        fetches: &fetches,
                        resolved,
                        inputs: &opened.inputs,
                    }
                });
                // It may build, and nothing here knows how much memory that
                // takes. After an error the queue stops instead.
                queue.pause();
                finish(base + offset, Some(evaluated))?;
                resume();
            }
            Ok(())
        })?;
        if let Some(refused) = failed {
            let error = match refused.opened {
                Some(index) => match self.reopen(&opened[index].1, true) {
                    Ok(()) => refused.error,
                    Err(err) => err,
                },
                None => {
                    replay(&refused.read, &*self.report);
                    refused.error
                }
            };
            finish(base + packages, Some(Err(error)))?;
            return Ok(packages + 1);
        }
        Ok(packages)
    }

    /// Open a flake and evaluate one package of it, on this thread.
    fn evaluate_now<E>(
        &self,
        flake: &FlakeRef,
        attr: &str,
        finish: impl FnOnce(Result<Evaluated<'_>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let fetches = self.fetches();
        let package = Installable::Package(attr);
        match self.evaluate_available(flake, package, &fetches) {
            Ok(Evaluation {
                flake,
                resolved,
                inputs,
            }) => finish(Ok(Evaluated {
                flake: &flake,
                fetches: &fetches,
                resolved,
                inputs: &inputs,
            })),
            Err(err) => finish(Err(err)),
        }
    }

    /// The part of [Session::open_available] before the inputs, keeping what
    /// a later package of the same flake repeats.
    fn open_now(&self, flake: &FlakeRef) -> Result<Opened> {
        let read = Recorder::live(&*self.report);
        let flake = self.read(&read, flake)?;
        let settings = nix_config::read(&flake);
        let applied = self.trust.decide(&flake, &settings)?;
        self.apply(applied.clone())?;
        Ok(Opened {
            flake,
            inputs: Inputs::new(applied, Missing::Record),
            settings,
            read: read.messages(),
            fetched: Vec::new(),
        })
    }

    /// Open a flake before its turn, saying nothing yet.
    fn open_ahead(&self, flake: &FlakeRef) -> Ahead {
        let read = Recorder::default();
        let flake = match self.read(&read, flake) {
            Ok(flake) => flake,
            // Nothing pins a local flake, so no check failed.
            Err(_) if matches!(flake, FlakeRef::Local { .. }) => return Ahead::Later,
            Err(error) => {
                return Ahead::Failed(Box::new(Refused {
                    opened: None,
                    read: read.messages(),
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
        if self.caches(&applied).is_err() {
            return Ahead::Later;
        }
        Ahead::Open(Box::new(Opened {
            flake,
            inputs: Inputs::new(applied, Missing::Record),
            settings,
            read: read.messages(),
            fetched: Vec::new(),
        }))
    }

    /// Fetch the inputs of an open flake, for its first package that has to
    /// be evaluated. Unless that has its turn now, say nothing yet.
    fn fetch(&self, opened: &mut Opened, now: bool) -> std::result::Result<(), InputError> {
        let report = if now {
            Recorder::live(&*self.report)
        } else {
            Recorder::default()
        };
        let result = opened.inputs.fetch(self, &report, &mut opened.flake);
        opened.fetched = report.messages();
        result.map(|_| ())
    }

    /// Say and decide what opening this flake again would, with its inputs
    /// when `fetched`.
    fn reopen(&self, opened: &Opened, fetched: bool) -> Result<()> {
        replay(&opened.read, &*self.report);
        self.apply(self.trust.decide(&opened.flake, &opened.settings)?)?;
        if fetched {
            replay(&opened.fetched, &*self.report);
        }
        Ok(())
    }
}

/// How a package gets its evaluation.
enum Turn {
    Saved(Box<ResolvedInstallable>),
    /// The answer, and whether the evaluation wanted an output that only the
    /// session's own thread gets.
    Job(mpsc::Receiver<(thread::Result<Answer>, bool)>),
}

type Answer = std::result::Result<(ResolvedInstallable, Option<Reuse>), jdix_nix_build::BuildError>;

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

/// A flake that did not verify, with what it said, or an open one with such
/// an input.
struct Refused {
    opened: Option<usize>,
    read: Vec<Message>,
    error: Error,
}

/// An open flake, and what it said before the trust decision and while its
/// inputs were fetched.
struct Opened {
    flake: Flake,
    inputs: Inputs,
    settings: BTreeMap<String, String>,
    read: Vec<Message>,
    fetched: Vec<Message>,
}

enum Message {
    Warn(String),
    ReplacedInput(String),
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

    fn replaced_input(&self, message: &str) {
        self.add(Message::ReplacedInput(message.to_owned()));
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
            Message::ReplacedInput(text) => report.replaced_input(text),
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
        lock(&self.state).held -= 1;
        self.resume();
    }

    /// End a pause.
    fn resume(&self) {
        lock(&self.state).paused = false;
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
