//! Progress on stderr with `clx`.
//!
//! On a person's terminal a [Status] is a spinner line that redraws in
//! place. In CI, for an AI agent, or when stderr is not a terminal, it is
//! plain text: each new message is one line, and nothing is redrawn.
//! CI systems often give a step a pseudo-terminal for colors and then log
//! every spinner frame as a row, so a terminal alone does not get the
//! spinner.
use crate::Situation;
use clx::progress::{self, ProgressJob, ProgressJobBuilder, ProgressOutput, ProgressStatus};
use std::sync::{Arc, Once};

/// Choose how progress is shown for this process, and show the progress
/// events library crates report. Call once, early.
pub fn init() {
    init_for(Situation::detect());
}

/// [init] for a known situation.
pub fn init_for(situation: Situation) {
    let output = output_for(situation);
    progress::set_output(output);
    if output != ProgressOutput::UI {
        // No terminal progress escapes in plain output either.
        static OSC: Once = Once::new();
        OSC.call_once(|| clx::osc::configure(false));
    }
    // With progress off, nothing receives the events, and a builder's
    // output goes to stderr directly.
    if situation.progress() {
        mise_pkg_core::progress::set_global(crate::events::sink(output == ProgressOutput::UI));
    }
}

/// Print `line` on stderr as is. While progress is drawn, it goes above
/// the progress rather than through it, byte for byte the same line.
pub fn eprintln(line: &str) {
    use std::io::Write;
    let drawn = progress::output() == ProgressOutput::UI
        && progress::job_count() > 0
        && !progress::is_paused();
    if drawn {
        progress::pause();
    }
    let _ = progress::with_terminal_lock(|| writeln!(std::io::stderr(), "{line}"));
    if drawn {
        progress::resume();
    }
}

fn output_for(situation: Situation) -> ProgressOutput {
    if situation.progress_ui() {
        ProgressOutput::UI
    } else {
        ProgressOutput::Text
    }
}

/// Finish drawing: leave the last frame on screen and show the cursor.
/// Call before printing an error or exiting. Nothing to do in plain
/// output.
pub fn stop() {
    if progress::output() == ProgressOutput::UI && progress::job_count() > 0 {
        progress::stop();
    }
}

/// One line of progress: a spinner and a message, with an optional count.
/// Dropping a status that is still running marks it failed.
pub struct Status {
    job: Arc<ProgressJob>,
}

impl Status {
    /// Start a status showing `message`.
    pub fn start(message: &str) -> Self {
        Self::build(message, "{{ spinner() }} {{ message }}", None)
    }

    /// Start a status that counts up to `total`, as in `3/10`. Plain
    /// output shows only the message: a line per step is what the spinner
    /// is there to avoid.
    pub fn counted(message: &str, total: usize) -> Self {
        Self::build(
            message,
            "{{ spinner() }} {{ message }} {{ cur }}/{{ total }}",
            Some(total),
        )
    }

    fn build(message: &str, body: &str, total: Option<usize>) -> Self {
        let mut builder = ProgressJobBuilder::new()
            .body(body)
            .body_text(Some("{{ message }}"))
            .prop("message", message);
        if let Some(total) = total {
            builder = builder.progress_current(0).progress_total(total);
        }
        Self {
            job: builder.start(),
        }
    }

    /// Show a new message.
    pub fn message(&self, message: &str) {
        self.job.message(message);
    }

    /// Count one more step done.
    pub fn advance(&self) {
        self.job.increment(1);
    }

    /// Print a line above the status, as is, without redrawing over it.
    pub fn println(&self, line: &str) {
        self.job.println(line);
    }

    /// Mark the status done. It stays on screen with a check mark.
    pub fn done(self) {
        self.job.set_status(ProgressStatus::Done);
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        if self.job.is_running() {
            self.job.set_status(ProgressStatus::Failed);
        }
    }
}

/// Holds progress off the terminal while a question is on it.
pub(crate) struct Paused {
    resume: bool,
}

impl Paused {
    pub(crate) fn new() -> Self {
        let resume = progress::output() == ProgressOutput::UI && !progress::is_paused();
        if resume {
            progress::pause();
        }
        Self { resume }
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if self.resume {
            progress::resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::situation::tests::attended;

    #[test]
    fn spinners_only_for_a_person() {
        assert_eq!(output_for(attended()), ProgressOutput::UI);
        for situation in [
            Situation {
                ci: true,
                ..attended()
            },
            Situation {
                agent: true,
                ..attended()
            },
            Situation {
                stderr_tty: false,
                ..attended()
            },
        ] {
            assert_eq!(output_for(situation), ProgressOutput::Text, "{situation:?}");
        }
    }
}
