//! Show the progress events library crates report through
//! [jdix_core::progress].
//!
//! On a person's terminal each task is a `clx` job: a spinner line, with a
//! count or a byte bar when the task has one, nested under the task it runs
//! in. A finished task disappears, so the screen ends as it began, apart
//! from what the command prints itself.
//!
//! In plain output (CI, an AI agent, a pipe) nothing redraws. Work that
//! ends within [DELAY] prints nothing at all, so a quick command's output
//! is exactly what it was without progress. Longer work prints one line
//! naming the outermost running task and what it is on now, then another
//! about the same task at most every [INTERVAL], only when that line
//! changed.
//!
//! A builder's output is shown as it arrives in plain output and with
//! `--print-build-logs`, each line after the name of its build, as in
//! `hello-2.12> checking for gcc... gcc`, since several builds can run at
//! once. Otherwise its latest line is the build's status, and if the build
//! fails its last [TAIL] lines are printed.
use jdix_core::progress::{Event, Outcome, Sink, TaskId, Unit};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long work runs before plain output says anything about it.
pub const DELAY: Duration = Duration::from_secs(2);
/// The least time between two plain progress lines.
pub const INTERVAL: Duration = Duration::from_secs(5);
/// How many of a failed build's last lines are shown.
pub const TAIL: usize = 25;

static BUILD_LOGS: AtomicBool = AtomicBool::new(false);
static QUIET: AtomicBool = AtomicBool::new(false);

/// Show every line of builder output as it arrives, as
/// `--print-build-logs` asks.
pub fn show_build_logs(show: bool) {
    BUILD_LOGS.store(show, Ordering::Relaxed);
}

/// Suppress progress events on stderr, as `-q`/`--quiet` asks.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

fn build_logs() -> bool {
    BUILD_LOGS.load(Ordering::Relaxed)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `1.5 MiB`, for byte counts.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A task's output line as it is printed: after the build's name when the
/// task is one build. A counted task, such as the graph the builds belong
/// to, names what its lines are about itself.
fn log_line(label: &str, total: Option<u64>, line: &str) -> String {
    match label.strip_prefix("building ") {
        Some(name) if total.is_none() => format!("{name}> {line}"),
        _ => line.to_owned(),
    }
}

struct Task {
    label: String,
    parent: Option<TaskId>,
    unit: Unit,
    total: Option<u64>,
    done: u64,
    message: Option<String>,
    started: Instant,
}

impl Task {
    fn amount(&self) -> String {
        match (self.unit, self.total) {
            (Unit::Items, Some(total)) => format!(" {}/{total}", self.done),
            (Unit::Items, None) if self.done > 0 => format!(" {}", self.done),
            (Unit::Items, None) => String::new(),
            (Unit::Bytes, Some(total)) => {
                format!(" {} / {}", format_bytes(self.done), format_bytes(total))
            }
            (Unit::Bytes, None) => format!(" {}", format_bytes(self.done)),
        }
    }

    fn describe(&self) -> String {
        let mut text = format!("{}{}", self.label, self.amount());
        if let Some(message) = &self.message {
            text.push_str(&format!(" ({message})"));
        }
        text
    }
}

/// Plain progress, as lines. Pure: the caller supplies the time and
/// writes the lines out.
#[derive(Default)]
pub struct Text {
    tasks: HashMap<TaskId, Task>,
    /// Running tasks, oldest first.
    order: Vec<TaskId>,
    paused: usize,
    /// The last line printed, the outermost task it was about, and when.
    last: Option<(String, TaskId, Instant)>,
}

impl Text {
    /// Take `event`, at `now`, and return the lines to print at once.
    pub fn event(&mut self, event: &Event, now: Instant) -> Vec<String> {
        match event {
            Event::Start {
                id,
                parent,
                label,
                unit,
                total,
            } => {
                self.tasks.insert(
                    *id,
                    Task {
                        label: label.clone(),
                        parent: *parent,
                        unit: *unit,
                        total: *total,
                        done: 0,
                        message: None,
                        started: now,
                    },
                );
                self.order.push(*id);
            }
            Event::Total { id, total } => {
                if let Some(task) = self.tasks.get_mut(id) {
                    task.total = Some(*total);
                }
            }
            Event::Advance { id, by } => {
                if let Some(task) = self.tasks.get_mut(id) {
                    task.done = task.done.saturating_add(*by);
                }
            }
            Event::Message { id, message } => {
                if let Some(task) = self.tasks.get_mut(id) {
                    task.message = Some(message.clone());
                }
            }
            // Builder output goes out as it comes.
            Event::Log { id, line } => {
                return vec![match self.tasks.get(id) {
                    Some(task) => log_line(&task.label, task.total, line),
                    None => line.clone(),
                }];
            }
            Event::Finish { id, .. } => {
                self.tasks.remove(id);
                self.order.retain(|task| task != id);
            }
            Event::Pause => self.paused += 1,
            Event::Resume => self.paused = self.paused.saturating_sub(1),
        }
        Vec::new()
    }

    /// The progress line due at `now`, if any.
    pub fn tick(&mut self, now: Instant) -> Option<String> {
        if self.paused > 0 {
            return None;
        }
        let (line, root) = self.line(now)?;
        // Other work gets its line at once; the same work at most every
        // interval, and only when its line changed.
        if let Some((last, last_root, at)) = &self.last
            && *last_root == root
            && (*last == line || now.duration_since(*at) < INTERVAL)
        {
            return None;
        }
        self.last = Some((line.clone(), root, now));
        Some(line)
    }

    /// The outermost running task that has run for [DELAY], and the
    /// newest task running inside it.
    fn line(&self, now: Instant) -> Option<(String, TaskId)> {
        let root_of = |mut id: TaskId| {
            while let Some(parent) = self.tasks[&id]
                .parent
                .filter(|p| self.tasks.contains_key(p))
            {
                id = parent;
            }
            id
        };
        let root = *self.order.iter().find(|id| {
            self.tasks[id]
                .parent
                .is_none_or(|p| !self.tasks.contains_key(&p))
        })?;
        let task = &self.tasks[&root];
        if now.duration_since(task.started) < DELAY {
            return None;
        }
        let leaf = self
            .order
            .iter()
            .rev()
            .find(|id| root_of(**id) == root)
            .copied()
            .unwrap_or(root);
        let mut line = task.describe();
        if leaf != root {
            line.push_str(" › ");
            line.push_str(&self.tasks[&leaf].describe());
        }
        Some((line, root))
    }
}

/// Plain progress written to a stream, with a heartbeat thread.
pub struct TextSink {
    state: Mutex<Text>,
    out: Mutex<Box<dyn Write + Send>>,
    ticking: AtomicBool,
}

impl TextSink {
    pub fn new(out: Box<dyn Write + Send>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            out: Mutex::new(out),
            ticking: AtomicBool::new(false),
        })
    }

    fn write(&self, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        let _ = clx::progress::with_terminal_lock(|| -> std::io::Result<()> {
            let mut out = lock(&self.out);
            for line in lines {
                writeln!(out, "{line}")?;
            }
            out.flush()
        });
    }

    /// Print the progress line due now, if any.
    pub fn tick(&self) {
        let mut state = lock(&self.state);
        if let Some(line) = state.tick(Instant::now()) {
            self.write(&[line]);
        }
    }

    fn start_ticking(self: &Arc<Self>) {
        if self.ticking.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("jdix-progress".into())
            .spawn(move || {
                while let Some(sink) = weak.upgrade() {
                    sink.tick();
                    drop(sink);
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        if spawned.is_err() {
            self.ticking.store(false, Ordering::Relaxed);
        }
    }
}

/// A [Sink] that needs its own [Arc] to start a thread.
struct Shared<T>(Arc<T>);

impl Sink for Shared<TextSink> {
    fn event(&self, event: &Event) {
        if is_quiet() {
            return;
        }
        if matches!(event, Event::Start { .. }) {
            self.0.start_ticking();
        }
        let mut state = lock(&self.0.state);
        let lines = state.event(event, Instant::now());
        self.0.write(&lines);
    }
}

/// Progress as `clx` jobs on a person's terminal.
#[derive(Default)]
pub struct Ui {
    jobs: Mutex<HashMap<TaskId, UiJob>>,
    paused: Mutex<Vec<crate::progress::Paused>>,
}

struct UiJob {
    job: Arc<clx::progress::ProgressJob>,
    unit: Unit,
    total: Option<u64>,
    done: u64,
    tail: VecDeque<String>,
    label: String,
}

/// The `clx` body for a task.
pub(crate) fn body(unit: Unit, total: Option<u64>) -> &'static str {
    match (unit, total) {
        (Unit::Items, Some(_)) => {
            "{{ spinner() }} {{ label }} {{ cur }}/{{ total }}{% if message %} {{ message | dim | flex }}{% endif %}"
        }
        (Unit::Items, None) => {
            "{{ spinner() }} {{ label }}{% if message %} {{ message | dim | flex }}{% endif %}"
        }
        (Unit::Bytes, Some(_)) => {
            "{{ spinner() }} {{ label | flex }} {{ progress_bar(width=20) }} {{ bytes() }}"
        }
        (Unit::Bytes, None) => "{{ spinner() }} {{ label | flex }} {{ size }}",
    }
}

impl Sink for Ui {
    fn event(&self, event: &Event) {
        use clx::progress::{ProgressJobBuilder, ProgressJobDoneBehavior, ProgressStatus};
        if is_quiet() {
            return;
        }
        match event {
            Event::Start {
                id,
                parent,
                label,
                unit,
                total,
            } => {
                let mut builder = ProgressJobBuilder::new()
                    .body(body(*unit, *total))
                    .on_done(ProgressJobDoneBehavior::Hide)
                    .prop("label", label)
                    .prop("message", "")
                    .prop("size", "");
                if let Some(total) = total {
                    builder = builder.progress_current(0).progress_total(*total as usize);
                }
                let mut jobs = lock(&self.jobs);
                let job = match parent.and_then(|parent| jobs.get(&parent)) {
                    Some(parent) => parent.job.add(builder.build()),
                    None => builder.start(),
                };
                jobs.insert(
                    *id,
                    UiJob {
                        job,
                        unit: *unit,
                        total: *total,
                        done: 0,
                        tail: VecDeque::new(),
                        label: label.clone(),
                    },
                );
            }
            Event::Total { id, total } => {
                if let Some(job) = lock(&self.jobs).get_mut(id) {
                    if job.total.is_none() {
                        job.job.set_body(body(job.unit, Some(*total)));
                        job.job.progress_current(job.done as usize);
                    }
                    job.total = Some(*total);
                    job.job.progress_total(*total as usize);
                }
            }
            Event::Advance { id, by } => {
                if let Some(job) = lock(&self.jobs).get_mut(id) {
                    job.done = job.done.saturating_add(*by);
                    if job.total.is_some() {
                        job.job.increment(*by as usize);
                    } else if job.unit == Unit::Bytes {
                        job.job.prop("size", &format_bytes(job.done));
                        job.job.update();
                    }
                }
            }
            Event::Message { id, message } => {
                if let Some(job) = lock(&self.jobs).get(id) {
                    job.job.prop("message", message);
                    job.job.update();
                }
            }
            Event::Log { id, line } => {
                if let Some(job) = lock(&self.jobs).get_mut(id) {
                    if build_logs() {
                        job.job.println(&log_line(&job.label, job.total, line));
                    } else {
                        job.keep(line);
                        job.job.prop("message", line);
                        job.job.update();
                    }
                }
            }
            Event::Finish { id, outcome } => {
                if let Some(job) = lock(&self.jobs).remove(id) {
                    if *outcome == Outcome::Failed && !job.tail.is_empty() {
                        job.job.println(&format!(
                            "last {} log lines of {}:",
                            job.tail.len(),
                            job.label
                        ));
                        for line in &job.tail {
                            job.job.println(&format!("> {line}"));
                        }
                    }
                    job.job.set_status(match outcome {
                        Outcome::Done => ProgressStatus::Done,
                        Outcome::Failed => ProgressStatus::Failed,
                    });
                }
            }
            Event::Pause => {
                lock(&self.paused).push(crate::progress::Paused::new());
            }
            Event::Resume => {
                let guard = lock(&self.paused).pop();
                drop(guard);
            }
        }
    }
}

impl UiJob {
    fn keep(&mut self, line: &str) {
        if self.tail.len() == TAIL {
            self.tail.pop_front();
        }
        self.tail.push_back(line.to_owned());
    }
}

/// The sink for progress drawn as `clx` jobs (`ui`) or written as plain
/// lines to stderr.
pub fn sink(ui: bool) -> Arc<dyn Sink> {
    if ui {
        Arc::new(Ui::default())
    } else {
        Arc::new(Shared(TextSink::new(Box::new(std::io::stderr()))))
    }
}

/// A plain-text sink writing to `out`, for tests and embedding.
pub fn text_sink(out: Box<dyn Write + Send>) -> (Arc<dyn Sink>, Arc<TextSink>) {
    let text = TextSink::new(out);
    (Arc::new(Shared(text.clone())), text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_core::progress::{Recorder, Task};

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    /// Feed recorded events to a [Text] at `start`.
    fn feed(text: &mut Text, events: &[Event], now: Instant) -> Vec<String> {
        events.iter().flat_map(|e| text.event(e, now)).collect()
    }

    #[test]
    fn quick_work_prints_nothing() {
        let ((), events) = Recorder::record(|| {
            let task = Task::counted("fetching flake inputs", 2);
            task.advance(2);
            task.finish();
        });
        let start = Instant::now();
        let mut text = Text::default();
        assert!(feed(&mut text, &events, start).is_empty());
        assert_eq!(text.tick(at(start, 10)), None);
    }

    #[test]
    fn long_work_prints_its_outermost_task_and_newest_inner_one() {
        let start = Instant::now();
        let mut text = Text::default();
        let (_running, events) = Recorder::record(|| {
            let outer = Task::start("substituting hello-2.12");
            let inner = Task::bytes("downloading https://cache.example/nar/x", Some(4 << 20));
            inner.advance(1 << 20);
            (outer, inner)
        });
        assert!(feed(&mut text, &events, start).is_empty());
        assert_eq!(text.tick(at(start, 1)), None, "not before the delay");
        assert_eq!(
            text.tick(at(start, 2)).as_deref(),
            Some(
                "substituting hello-2.12 › downloading https://cache.example/nar/x 1.0 MiB / 4.0 MiB"
            )
        );
        // Unchanged, or too soon: nothing.
        assert_eq!(text.tick(at(start, 30)), None);
        let inner = match &events[1] {
            Event::Start { id, .. } => *id,
            other => panic!("{other:?}"),
        };
        text.event(
            &Event::Advance {
                id: inner,
                by: 1 << 20,
            },
            at(start, 31),
        );
        assert_eq!(
            text.tick(at(start, 32))
                .as_deref()
                .map(|l| l.ends_with("2.0 MiB / 4.0 MiB")),
            Some(true)
        );
        text.event(
            &Event::Advance {
                id: inner,
                by: 1 << 20,
            },
            at(start, 33),
        );
        assert_eq!(
            text.tick(at(start, 34)),
            None,
            "at most one line per interval"
        );
        assert!(text.tick(at(start, 37)).is_some());
    }

    #[test]
    fn the_next_long_task_is_not_held_back_by_the_interval() {
        let start = Instant::now();
        let mut text = Text::default();
        let begin = |id, label: &str| Event::Start {
            id: TaskId(id),
            parent: None,
            label: label.into(),
            unit: Unit::Items,
            total: None,
        };
        text.event(&begin(1, "fetching flake inputs"), start);
        assert!(text.tick(at(start, 2)).is_some());
        let done = Event::Finish {
            id: TaskId(1),
            outcome: Outcome::Done,
        };
        text.event(&done, at(start, 3));
        text.event(&begin(2, "substituting python3-3.12"), at(start, 3));
        assert_eq!(text.tick(at(start, 4)), None, "not before its own delay");
        assert_eq!(
            text.tick(at(start, 5)).as_deref(),
            Some("substituting python3-3.12")
        );
        // A later task with the same label as an earlier finished one still prints.
        text.event(
            &Event::Finish {
                id: TaskId(2),
                outcome: Outcome::Done,
            },
            at(start, 6),
        );
        text.event(&begin(3, "substituting python3-3.12"), at(start, 6));
        assert_eq!(
            text.tick(at(start, 8)).as_deref(),
            Some("substituting python3-3.12")
        );
    }

    #[test]
    fn counts_and_messages_are_shown() {
        let start = Instant::now();
        let mut text = Text::default();
        let (_running, events) = Recorder::record(|| {
            let task = Task::counted("building derivations", 3);
            task.message("/nix/store/aaa-hello-2.12.drv");
            task.advance(1);
            task
        });
        feed(&mut text, &events, start);
        assert_eq!(
            text.tick(at(start, 3)).as_deref(),
            Some("building derivations 1/3 (/nix/store/aaa-hello-2.12.drv)")
        );
    }

    #[test]
    fn builder_output_is_printed_as_it_comes() {
        let start = Instant::now();
        let mut text = Text::default();
        let ((), events) = Recorder::record(|| {
            let task = Task::start("building hello-2.12");
            task.log("checking for gcc... gcc");
            task.fail();
        });
        assert_eq!(
            feed(&mut text, &events, start),
            ["hello-2.12> checking for gcc... gcc"]
        );
    }

    #[test]
    fn lines_of_builds_that_run_together_name_their_build() {
        let start = Instant::now();
        let mut text = Text::default();
        let ((), events) = Recorder::record(|| {
            let graph = Task::counted("building derivations", 2);
            let (one, two) = (Task::start("building one-1"), Task::start("building two-2"));
            one.log("a");
            two.log("b");
            one.log("c");
            one.finish();
            two.fail();
            graph.log("/nix/store/x-two-2.drv failed to build");
            graph.fail();
        });
        assert_eq!(
            feed(&mut text, &events, start),
            [
                "one-1> a",
                "two-2> b",
                "one-1> c",
                "/nix/store/x-two-2.drv failed to build"
            ]
        );
    }

    #[test]
    fn nothing_is_printed_while_paused() {
        let start = Instant::now();
        let mut text = Text::default();
        let (_running, events) = Recorder::record(|| {
            (
                Task::start("setting up the system store"),
                jdix_core::progress::pause(),
            )
        });
        feed(&mut text, &events, start);
        assert_eq!(text.tick(at(start, 10)), None);
        text.event(&Event::Resume, at(start, 11));
        assert_eq!(
            text.tick(at(start, 11)).as_deref(),
            Some("setting up the system store")
        );
    }

    #[test]
    fn a_text_sink_writes_lines_without_a_terminal() {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer::default();
        let (sink, text) = text_sink(Box::new(buffer.clone()));
        jdix_core::progress::scoped(sink, || {
            let task = Task::start("building hello");
            task.log("make: all");
            // A quick task: the heartbeat has nothing to say yet.
            text.tick();
            task.finish();
        });
        assert_eq!(
            String::from_utf8(lock(&buffer.0).clone()).unwrap(),
            "hello> make: all\n"
        );
    }

    #[test]
    fn bytes_read_as_people_write_them() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(3 << 30), "3.0 GiB");
    }

    #[test]
    fn every_kind_of_task_has_a_body() {
        for unit in [Unit::Items, Unit::Bytes] {
            for total in [None, Some(1)] {
                assert!(body(unit, total).contains("spinner()"));
            }
        }
    }

    #[test]
    fn event_resume_preserves_concurrent_and_external_pauses() {
        use clx::progress::{self, ProgressOutput};

        let previous = progress::output();
        progress::set_output(ProgressOutput::UI);
        progress::resume();
        assert!(!progress::is_paused());

        let ui = Ui::default();

        // A prompt pause active when Event::Pause/Event::Resume fires stays paused.
        let prompt = crate::progress::Paused::new();
        assert!(progress::is_paused());
        ui.event(&Event::Pause);
        ui.event(&Event::Resume);
        assert!(
            progress::is_paused(),
            "Event::Resume must not end a prompt's pause"
        );
        // An unmatched Event::Resume must not end it either.
        ui.event(&Event::Resume);
        assert!(progress::is_paused());
        drop(prompt);
        assert!(!progress::is_paused());

        // Reverse order: Event::Pause starts first, then a prompt overlaps and outlives Event::Resume.
        ui.event(&Event::Pause);
        assert!(progress::is_paused());
        let prompt = crate::progress::Paused::new();
        ui.event(&Event::Resume);
        assert!(
            progress::is_paused(),
            "Event::Resume must not resume while an overlapping prompt is still active"
        );
        drop(prompt);
        assert!(!progress::is_paused());

        // A pause owned outside jdix-ui is left paused when jdix-ui's pauses end.
        progress::pause();
        assert!(progress::is_paused());
        ui.event(&Event::Pause);
        ui.event(&Event::Resume);
        assert!(progress::is_paused());
        progress::resume();
        progress::set_output(previous);
    }
}
