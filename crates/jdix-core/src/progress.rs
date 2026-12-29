//! Progress events for long-running work.
//!
//! Library crates report what they are doing here and never draw anything:
//! they take no terminal dependencies. A host installs a [Sink], which gets
//! every [Event] and decides how to show it. The jdix and mise-pkg command
//! lines render events with `clx`; mise renders them with its own progress
//! reports. With no sink installed every call here is a cheap no-op, so
//! callers that never install one see no change.
//!
//! # Reporting
//!
//! Work starts a [Task] and drops or finishes it when done:
//!
//! ```
//! use jdix_core::progress::Task;
//!
//! let task = Task::counted("building", 2);
//! task.message("hello-2.12");
//! task.advance(1);
//! task.message("world-1.0");
//! task.advance(1);
//! task.finish();
//! ```
//!
//! A task started while another is running on the same thread is that
//! task's child, so a download inside a substitution nests under it. A task
//! dropped without [Task::finish] reports [Outcome::Failed]: an early return
//! through `?` marks the work failed without any code of its own.
//!
//! Code that waits for a person, such as `sudo` reading a password from the
//! terminal, holds a [pause] guard so a spinner does not draw over the
//! prompt.
//!
//! # Rendering
//!
//! A host installs one sink for the process with [set_global], early, or
//! one for a closure on the current thread with [scoped]. A scoped sink wins
//! over the global one. Work that moves to another thread takes its sink,
//! and its place among running tasks, along with [context] and
//! [Context::enter]; a started [Task] keeps the sink it started with
//! wherever it goes.
//!
//! Sinks are called on the thread doing the work, often in a hot loop of
//! [Task::advance] calls. They must return quickly and never wait for a
//! person or for another thread doing reported work.
//!
//! A host with one status line per operation, as mise has, can fold the
//! stream into it: show the label or latest message of the innermost
//! running task, count [Event::Advance] against [Event::Total] as items or
//! bytes by [Unit], and show [Event::Log] lines as process output. To get all
//! of a very long line, it implements [Sink::log_piece] too.
use crate::checks::Watch;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Identifies a task within the process. Ids are never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TaskId(pub u64);

/// What a task counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unit {
    /// Whole things: derivations, paths, files.
    Items,
    /// Bytes transferred or processed.
    Bytes,
}

/// How a task ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Done,
    /// Ended by an error, or dropped without [Task::finish].
    Failed,
}

/// Something that happened to a task, or to progress as a whole.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// A task began. `label` says what it does, in lower case, as in
    /// "fetching flake inputs". `parent` is the task it runs inside.
    Start {
        id: TaskId,
        parent: Option<TaskId>,
        label: String,
        unit: Unit,
        total: Option<u64>,
    },
    /// The amount of work became known, or changed.
    Total { id: TaskId, total: u64 },
    /// `by` more units are done.
    Advance { id: TaskId, by: u64 },
    /// What the task is on now, as in the derivation being built.
    Message { id: TaskId, message: String },
    /// A line of a child process's output, such as a builder's log. Hosts
    /// show it only when asked to; the work reports it either way. A line
    /// that is too long to report at once goes to [Sink::log_piece] instead.
    Log { id: TaskId, line: String },
    /// The task ended. Nothing else is reported for it.
    Finish { id: TaskId, outcome: Outcome },
    /// Stop drawing: something else, such as a password prompt, may use
    /// the terminal. Pauses nest; each is followed by a [Event::Resume].
    Pause,
    /// Drawing may continue.
    Resume,
}

/// Receives progress events. See the [module documentation](self).
pub trait Sink: Send + Sync {
    fn event(&self, event: &Event);

    /// Receives a piece of a line of a child process's output that is too
    /// long to report at once. Such a line has a [LinePart::Start], any
    /// number of [LinePart::Middle] and a [LinePart::End]. The texts of its
    /// pieces, put together, are the line. No character is split between two
    /// pieces.
    ///
    /// For a builder, an [Event::Log] line and a piece each have at most
    /// 64 KiB of its output, plus up to 3 bytes so that a character that
    /// begins within them stays whole. So a line that is only these bytes
    /// longer is still an [Event::Log]. The text can be longer than that if
    /// the output is not valid UTF-8, because U+FFFD replaces what is not.
    ///
    /// The default passes the first piece to [Sink::event] as an [Event::Log]
    /// and drops the others. A sink that implements this gets no [Event::Log]
    /// for the line.
    ///
    /// - **Other events can come between two pieces**, also lines and pieces of
    ///   other tasks. Keep what you need by [LogPiece::id].
    /// - **A line can lack its end.** If the task finishes first, as when a
    ///   build is stopped, the line ends there. Ignore a piece that comes
    ///   after that.
    /// - **A secret can be split between two pieces.** A host that redacts
    ///   secrets must look for them across pieces: hold back the end of each
    ///   piece until it knows the next one, or that the line has ended.
    /// - **A sink that wraps another one must pass this call on**, as it does
    ///   with [Sink::event]. With the default, the inner sink gets only the
    ///   first piece.
    fn log_piece(&self, piece: &LogPiece<'_>) {
        if piece.part == LinePart::Start {
            self.event(&Event::Log {
                id: piece.id,
                line: piece.text.to_owned(),
            });
        }
    }
}

/// A piece of a long line. See [Sink::log_piece].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct LogPiece<'a> {
    pub id: TaskId,
    pub part: LinePart,
    pub text: &'a str,
}

/// Where in its line a [LogPiece] is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinePart {
    /// The first piece. At least one more follows, unless the task finishes.
    Start,
    Middle,
    /// The last piece: the line is complete.
    End,
}

static GLOBAL: OnceLock<Arc<dyn Sink>> = OnceLock::new();
static QUIET: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static SCOPED: RefCell<Vec<Arc<dyn Sink>>> = const { RefCell::new(Vec::new()) };
    /// Tasks running on this thread, innermost last.
    static RUNNING: RefCell<Vec<Arc<State>>> = const { RefCell::new(Vec::new()) };
}

/// Install the sink for the whole process. Only the first call takes
/// effect; it returns whether this one did.
pub fn set_global(sink: Arc<dyn Sink>) -> bool {
    GLOBAL.set(sink).is_ok()
}

/// Run `f` with `sink` receiving the events reported on this thread.
pub fn scoped<R>(sink: Arc<dyn Sink>, f: impl FnOnce() -> R) -> R {
    struct Exit;
    impl Drop for Exit {
        fn drop(&mut self) {
            SCOPED.with(|s| s.borrow_mut().pop());
        }
    }
    SCOPED.with(|s| s.borrow_mut().push(sink));
    let _exit = Exit;
    f()
}

/// The sink events on this thread go to, if any. Pass it to [scoped] on
/// another thread to report from there.
pub fn current() -> Option<Arc<dyn Sink>> {
    SCOPED
        .with(|s| s.borrow().last().cloned())
        .or_else(|| GLOBAL.get().cloned())
}

/// The sink and innermost running task of this thread, to carry to
/// another thread with [Context::enter]: tasks started there report to the
/// same sink, as children of the same task.
#[derive(Clone)]
pub struct Context {
    sink: Option<Arc<dyn Sink>>,
    parent: Option<Arc<State>>,
    watch: Option<Watch>,
}

/// This thread's [Context], if anything receives events here or watches the checks.
pub fn context() -> Option<Context> {
    let (sink, watch) = (current(), Watch::current());
    if sink.is_none() && watch.is_none() {
        return None;
    }
    let parent = RUNNING.with(|running| {
        running
            .borrow()
            .iter()
            .rev()
            .find(|task| task.running.load(Ordering::Relaxed))
            .cloned()
    });
    Some(Context {
        sink,
        parent,
        watch,
    })
}

impl Context {
    /// Run `f` on this thread as if on the thread the context came from.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Exit(Option<Arc<State>>);
        impl Drop for Exit {
            fn drop(&mut self) {
                if let Some(parent) = &self.0 {
                    RUNNING.with(|running| {
                        running
                            .borrow_mut()
                            .retain(|task| !Arc::ptr_eq(task, parent))
                    });
                }
            }
        }
        let f = || {
            if let Some(parent) = &self.parent {
                RUNNING.with(|running| running.borrow_mut().push(parent.clone()));
            }
            let _exit = Exit(self.parent.clone());
            f()
        };
        let f = || match &self.watch {
            Some(watch) => watch.enter(f),
            None => f(),
        };
        match &self.sink {
            Some(sink) => scoped(sink.clone(), f),
            None => f(),
        }
    }
}

/// Run `f` in `context` when there is one, as with [Context::enter].
pub fn enter<R>(context: Option<&Context>, f: impl FnOnce() -> R) -> R {
    match context {
        Some(context) => context.enter(f),
        None => f(),
    }
}

/// Whether anything receives events here. Reporting is cheap either way;
/// this is for work that would cost something to describe, such as a
/// message formatted in a loop.
pub fn enabled() -> bool {
    current().is_some()
}

/// Say whether the user asked for no messages, as with `--quiet`, for the
/// whole process. A sink decides for itself what it shows. This is for
/// messages that go to stderr when there is no sink.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Whether the user asked for no messages, see [set_quiet].
pub fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

struct State {
    id: TaskId,
    running: AtomicBool,
}

/// A unit of reported work. See the [module documentation](self).
#[must_use = "a task dropped at once reports a failure"]
pub struct Task {
    inner: Option<(Arc<dyn Sink>, Arc<State>)>,
}

impl Task {
    /// Start a task with no count, shown as a spinner.
    pub fn start(label: impl Into<String>) -> Self {
        Self::new(label, Unit::Items, None)
    }

    /// Start a task of `total` items.
    pub fn counted(label: impl Into<String>, total: u64) -> Self {
        Self::new(label, Unit::Items, Some(total))
    }

    /// Start a transfer of `total` bytes, if known.
    pub fn bytes(label: impl Into<String>, total: Option<u64>) -> Self {
        Self::new(label, Unit::Bytes, total)
    }

    /// Start a task that reports nothing, for code that reports only
    /// sometimes.
    pub fn none() -> Self {
        Self { inner: None }
    }

    /// Start a task with explicit settings.
    pub fn new(label: impl Into<String>, unit: Unit, total: Option<u64>) -> Self {
        let Some(sink) = current() else {
            return Self::none();
        };
        let state = Arc::new(State {
            id: TaskId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            running: AtomicBool::new(true),
        });
        let parent = RUNNING.with(|running| {
            let mut running = running.borrow_mut();
            // A task that finished, or moved to another thread and
            // finished there, is no one's parent.
            running.retain(|task| task.running.load(Ordering::Relaxed));
            let parent = running.last().map(|task| task.id);
            running.push(state.clone());
            parent
        });
        sink.event(&Event::Start {
            id: state.id,
            parent,
            label: label.into(),
            unit,
            total,
        });
        Self {
            inner: Some((sink, state)),
        }
    }

    /// This task's id, if anything receives its events.
    pub fn id(&self) -> Option<TaskId> {
        self.inner.as_ref().map(|(_, state)| state.id)
    }

    fn send(&self, event: impl FnOnce(TaskId) -> Event) {
        if let Some((sink, state)) = &self.inner {
            sink.event(&event(state.id));
        }
    }

    /// Set the amount of work.
    pub fn total(&self, total: u64) {
        self.send(|id| Event::Total { id, total });
    }

    /// Count `by` more units done.
    pub fn advance(&self, by: u64) {
        if by > 0 {
            self.send(|id| Event::Advance { id, by });
        }
    }

    /// Say what the task is on now.
    pub fn message(&self, message: impl Into<String>) {
        if self.inner.is_some() {
            let message = message.into();
            self.send(|id| Event::Message { id, message });
        }
    }

    /// Report a line of a child process's output.
    pub fn log(&self, line: impl Into<String>) {
        if self.inner.is_some() {
            let line = line.into();
            self.send(|id| Event::Log { id, line });
        }
    }

    /// Report a piece of a long line, see [Sink::log_piece].
    pub fn log_piece(&self, part: LinePart, text: &str) {
        if let Some((sink, state)) = &self.inner {
            let id = state.id;
            sink.log_piece(&LogPiece { id, part, text });
        }
    }

    /// A handle that reports log lines for this task from anywhere, such
    /// as a thread reading a child's output.
    pub fn logger(&self) -> Logger {
        Logger {
            inner: self
                .inner
                .as_ref()
                .map(|(sink, state)| (sink.clone(), state.id)),
        }
    }

    /// End the task successfully.
    pub fn finish(mut self) {
        self.end(Outcome::Done);
    }

    /// End the task as failed. Dropping it does the same.
    pub fn fail(mut self) {
        self.end(Outcome::Failed);
    }

    fn end(&mut self, outcome: Outcome) {
        if let Some((sink, state)) = self.inner.take() {
            state.running.store(false, Ordering::Relaxed);
            RUNNING.with(|running| {
                running
                    .borrow_mut()
                    .retain(|task| !Arc::ptr_eq(task, &state))
            });
            sink.event(&Event::Finish {
                id: state.id,
                outcome,
            });
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.end(Outcome::Failed);
    }
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task").field("id", &self.id()).finish()
    }
}

/// Reports [Event::Log] lines for one task. See [Task::logger]. Lines sent
/// after the task finished are still delivered; hosts may ignore them.
#[derive(Clone)]
pub struct Logger {
    inner: Option<(Arc<dyn Sink>, TaskId)>,
}

impl Logger {
    /// Report a line of a child process's output.
    pub fn log(&self, line: impl Into<String>) {
        if let Some((sink, id)) = &self.inner {
            sink.event(&Event::Log {
                id: *id,
                line: line.into(),
            });
        }
    }

    /// Report a piece of a long line, see [Sink::log_piece].
    pub fn log_piece(&self, part: LinePart, text: &str) {
        if let Some((sink, id)) = &self.inner {
            let id = *id;
            sink.log_piece(&LogPiece { id, part, text });
        }
    }
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("id", &self.inner.as_ref().map(|(_, id)| id))
            .finish()
    }
}

/// Hold progress off the terminal until the guard drops.
pub fn pause() -> Paused {
    let sink = current();
    if let Some(sink) = &sink {
        sink.event(&Event::Pause);
    }
    Paused { sink }
}

/// Returned by [pause]; resumes progress when dropped.
#[must_use = "progress resumes as soon as the guard drops"]
pub struct Paused {
    sink: Option<Arc<dyn Sink>>,
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(sink) = &self.sink {
            sink.event(&Event::Resume);
        }
    }
}

/// A sink that keeps every event, for tests of what work reports. Of a line
/// that comes in pieces, it keeps the first one.
#[derive(Default)]
pub struct Recorder {
    events: std::sync::Mutex<Vec<Event>>,
}

impl Recorder {
    /// Run `f` with a new recorder receiving this thread's events, and
    /// return its result with the events.
    pub fn record<R>(f: impl FnOnce() -> R) -> (R, Vec<Event>) {
        let recorder = Arc::new(Self::default());
        let result = scoped(recorder.clone(), f);
        (result, recorder.events())
    }

    /// Every event so far, in order.
    pub fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The labels of the tasks started so far, in order.
    pub fn labels(&self) -> Vec<String> {
        labels(&self.events())
    }
}

impl Sink for Recorder {
    fn event(&self, event: &Event) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
    }
}

/// The labels of the tasks `events` starts, in order.
pub fn labels(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Start { label, .. } => Some(label.clone()),
            _ => None,
        })
        .collect()
}

/// How each task in `events` ended, by label, in the order they ended.
/// A task with no [Event::Finish] is missing.
pub fn outcomes(events: &[Event]) -> Vec<(String, Outcome)> {
    let mut started = std::collections::HashMap::new();
    let mut ended = Vec::new();
    for event in events {
        match event {
            Event::Start { id, label, .. } => {
                started.insert(*id, label.clone());
            }
            Event::Finish { id, outcome } => {
                if let Some(label) = started.get(id) {
                    ended.push((label.clone(), *outcome));
                }
            }
            _ => {}
        }
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_reported_without_a_sink() {
        let task = Task::counted("work", 3);
        assert_eq!(task.id(), None);
        task.advance(1);
        task.finish();
        drop(pause());
    }

    #[test]
    fn a_task_reports_start_progress_and_finish() {
        let ((), events) = Recorder::record(|| {
            let task = Task::counted("building", 2);
            task.message("hello");
            task.advance(1);
            task.advance(0);
            task.log("make: done");
            task.total(3);
            task.finish();
        });
        let id = match &events[0] {
            Event::Start { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            events,
            [
                Event::Start {
                    id,
                    parent: None,
                    label: "building".into(),
                    unit: Unit::Items,
                    total: Some(2),
                },
                Event::Message {
                    id,
                    message: "hello".into()
                },
                Event::Advance { id, by: 1 },
                Event::Log {
                    id,
                    line: "make: done".into()
                },
                Event::Total { id, total: 3 },
                Event::Finish {
                    id,
                    outcome: Outcome::Done
                },
            ]
        );
    }

    #[test]
    fn a_dropped_task_failed() {
        let (result, events) = Recorder::record(|| -> Result<(), ()> {
            let _task = Task::start("fetching");
            Err(())?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(
            outcomes(&events),
            [("fetching".to_owned(), Outcome::Failed)]
        );
    }

    #[test]
    fn tasks_nest_on_a_thread() {
        let ((), events) = Recorder::record(|| {
            let outer = Task::start("substituting");
            let inner = Task::bytes("downloading", Some(10));
            inner.finish();
            let sibling = Task::start("verifying");
            sibling.finish();
            outer.finish();
            Task::start("after").finish();
        });
        let parents: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Start {
                    id, parent, label, ..
                } => Some((*id, *parent, label.as_str())),
                _ => None,
            })
            .collect();
        let outer = parents[0].0;
        assert_eq!(parents[0].1, None);
        assert_eq!(parents[1].1, Some(outer));
        assert_eq!(parents[2].1, Some(outer));
        assert_eq!(parents[3].1, None, "{parents:?}");
    }

    #[test]
    fn a_task_moved_away_and_finished_is_no_parent() {
        let ((), events) = Recorder::record(|| {
            let moved = Task::start("download");
            std::thread::spawn(move || moved.finish()).join().unwrap();
            Task::start("next").finish();
        });
        assert!(matches!(events[2], Event::Start { parent: None, .. }));
        assert_eq!(
            outcomes(&events),
            [
                ("download".to_owned(), Outcome::Done),
                ("next".to_owned(), Outcome::Done)
            ]
        );
    }

    #[test]
    fn a_context_carries_the_parent_to_another_thread() {
        let ((), events) = Recorder::record(|| {
            let outer = Task::start("evaluating");
            let context = context();
            std::thread::scope(|scope| {
                scope.spawn(|| enter(context.as_ref(), || Task::start("fetching").finish()));
            });
            outer.finish();
        });
        let outer = match &events[0] {
            Event::Start { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            &events[1],
            Event::Start { parent: Some(parent), .. } if *parent == outer
        ));
        assert_eq!(labels(&events), ["evaluating", "fetching"]);
    }

    #[test]
    fn work_on_another_thread_reports_through_current() {
        let ((), events) = Recorder::record(|| {
            let sink = current().unwrap();
            std::thread::spawn(move || scoped(sink, || Task::start("worker").finish()))
                .join()
                .unwrap();
        });
        assert_eq!(labels(&events), ["worker"]);
    }

    #[test]
    fn a_logger_reports_from_another_thread() {
        let ((), events) = Recorder::record(|| {
            let task = Task::start("building");
            let logger = task.logger();
            std::thread::spawn(move || logger.log("make: done"))
                .join()
                .unwrap();
            task.finish();
        });
        assert!(matches!(&events[1], Event::Log { line, .. } if line == "make: done"));
        Task::none().logger().log("nobody hears this");
    }

    #[test]
    fn a_sink_without_log_piece_gets_the_first_piece_as_a_line() {
        let ((), events) = Recorder::record(|| {
            let task = Task::start("building");
            task.log_piece(LinePart::Start, "one ");
            task.logger().log_piece(LinePart::Middle, "long ");
            task.log_piece(LinePart::End, "line");
            task.log("next");
            task.finish();
        });
        let lines: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Log { line, .. } => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lines, ["one ", "next"]);
        Task::none().log_piece(LinePart::Start, "nobody hears this");
    }

    #[test]
    fn a_sink_with_log_piece_gets_every_piece_and_no_line() {
        #[derive(Default)]
        struct Pieces(std::sync::Mutex<Vec<(TaskId, LinePart, String)>>);
        impl Sink for Pieces {
            fn event(&self, event: &Event) {
                assert!(!matches!(event, Event::Log { .. }), "{event:?}");
            }
            fn log_piece(&self, piece: &LogPiece<'_>) {
                let mut pieces = self.0.lock().unwrap();
                pieces.push((piece.id, piece.part, piece.text.to_owned()));
            }
        }
        let sink = Arc::new(Pieces::default());
        let id = scoped(sink.clone(), || {
            let task = Task::start("building");
            task.log_piece(LinePart::Start, "a");
            task.log_piece(LinePart::Middle, "b");
            task.logger().log_piece(LinePart::End, "c");
            task.id().unwrap()
        });
        let expected = [
            (id, LinePart::Start, "a".to_owned()),
            (id, LinePart::Middle, "b".to_owned()),
            (id, LinePart::End, "c".to_owned()),
        ];
        assert_eq!(*sink.0.lock().unwrap(), expected);
    }

    #[test]
    fn a_pause_resumes_when_dropped() {
        let ((), events) = Recorder::record(|| {
            let _paused = pause();
        });
        assert_eq!(events, [Event::Pause, Event::Resume]);
    }

    #[test]
    fn a_scope_ends_with_its_closure() {
        let ((), events) = Recorder::record(|| {
            let ((), inner) = Recorder::record(|| Task::start("inner").finish());
            assert_eq!(labels(&inner), ["inner"]);
            Task::start("outer").finish();
        });
        assert_eq!(labels(&events), ["outer"]);
        assert!(!enabled());
    }
}
