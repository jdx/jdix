//! A builder's output, reported line by line as progress.
//!
//! With no progress sink installed, the builder writes to the caller's
//! stderr, as it always has. With one, both of its streams go through a
//! pipe and each line becomes an [Event::Log](mise_pkg_core::progress::Event::Log)
//! of a `building <name>` task, which the host shows or keeps as it
//! chooses. macOS builds read their own pipe and report through
//! [mise_pkg_core::progress::Logger] the same way.
#[cfg(not(target_os = "macos"))]
pub(super) use linux::run;

/// The name a build is shown by: its first output's store name without the
/// hash, as in `hello-2.12`.
pub(super) fn display_name<'a>(mut outputs: impl Iterator<Item = &'a str>) -> &'a str {
    let first = outputs.next().unwrap_or_default();
    match first.split_once('-') {
        Some((hash, name)) if hash.len() == 32 && !name.is_empty() => name,
        _ => first,
    }
}

#[cfg(not(target_os = "macos"))]
mod linux {
    use crate::{BuildError, SandboxError};
    use mise_pkg_core::progress::{self, Task};
    use std::io::{self, BufRead, BufReader};
    use std::process::{Command, ExitStatus};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    /// How long to wait for the rest of the output once the builder has exited.
    /// A process the builder left behind may hold the pipe open for good.
    const DRAIN: Duration = Duration::from_secs(1);
    const POLL: Duration = Duration::from_millis(100);

    /// Run a builder to completion, reporting it as building `name`.
    pub(in super::super) fn run(
        mut command: Command,
        name: &str,
    ) -> Result<ExitStatus, BuildError> {
        if !progress::enabled() {
            return Ok(command
                .stdout(io::stderr())
                .status()
                .map_err(SandboxError::Launch)?);
        }
        let task = Task::start(format!("building {name}"));
        let (reader, writer) = io::pipe()?;
        command.stdout(writer.try_clone()?).stderr(writer);
        let mut child = command.spawn().map_err(SandboxError::Launch)?;
        // Our copies of the write end, so the pipe ends with the builder's.
        drop(command);
        let (lines, received) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line);
                        let text = text.strip_suffix('\n').unwrap_or(&text);
                        if lines.send(text.to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut exited: Option<(ExitStatus, Instant)> = None;
        loop {
            match received.recv_timeout(POLL) {
                Ok(line) => task.log(line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            match exited {
                Some((_, at)) if at.elapsed() >= DRAIN => break,
                Some(_) => {}
                None => {
                    if let Some(status) = child.try_wait()? {
                        exited = Some((status, Instant::now()));
                    }
                }
            }
        }
        let status = match exited {
            Some((status, _)) => status,
            None => child.wait()?,
        };
        if status.success() {
            task.finish();
        }
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_drop_the_hash() {
        let hashed = "0123456789abcdfghijklmnpqrsvwxyz-hello-2.12";
        assert_eq!(display_name([hashed].into_iter()), "hello-2.12");
        assert_eq!(display_name(["plain"].into_iter()), "plain");
        assert_eq!(display_name(std::iter::empty()), "");
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod linux_tests {
    use super::linux::run;
    use mise_pkg_core::progress::{Event, Outcome, Recorder, outcomes};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn logs(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Log { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn both_streams_become_log_lines() {
        let (status, events) = Recorder::record(|| {
            run(sh("echo one; echo two >&2; printf three"), "hello-2.12").unwrap()
        });
        assert!(status.success());
        assert_eq!(logs(&events), ["one", "two", "three"]);
        assert_eq!(
            outcomes(&events),
            [("building hello-2.12".to_owned(), Outcome::Done)]
        );
    }

    #[test]
    fn a_failed_builder_fails_its_task() {
        let (status, events) = Recorder::record(|| run(sh("echo oops; exit 3"), "x").unwrap());
        assert_eq!(status.code(), Some(3));
        assert_eq!(logs(&events), ["oops"]);
        assert_eq!(
            outcomes(&events),
            [("building x".to_owned(), Outcome::Failed)]
        );
    }

    #[test]
    fn a_process_left_behind_does_not_hold_the_build() {
        let started = Instant::now();
        let (status, _) = Recorder::record(|| run(sh("(sleep 30 &) ; echo done"), "x").unwrap());
        assert!(status.success());
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
