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
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::io::{self, PipeReader, Read};
    use std::process::{Child, Command, ExitStatus};
    use std::time::{Duration, Instant};

    /// How long to wait for the rest of the output once the builder has exited.
    /// A process the builder left behind may hold the pipe open for good.
    const DRAIN: Duration = Duration::from_secs(1);
    const POLL: Duration = Duration::from_millis(100);
    /// Bound on bytes buffered in one non-blocking drain after exit when a
    /// left-behind process keeps writing past [DRAIN].
    const MAX_DRAIN_BYTES: usize = 1 << 20;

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
        let (mut reader, writer) = io::pipe()?;
        command.stdout(writer.try_clone()?).stderr(writer);
        let mut child = command.spawn().map_err(SandboxError::Launch)?;
        // Our copies of the write end, so the pipe ends with the builder's.
        // Reading non-blockingly on this thread avoids a detached reader
        // thread that would leak if a background process kept the pipe open.
        drop(command);
        let flags = fcntl_getfl(&reader).map_err(io::Error::from)?;
        fcntl_setfl(&reader, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;

        let mut line = Vec::new();
        let mut exited: Option<(ExitStatus, Instant)> = None;
        let mut last_check = Instant::now();
        loop {
            let eof = if exited.is_some() {
                drain_bounded(&mut reader, &mut line, &task)?
            } else {
                drain_running(
                    &mut reader,
                    &mut line,
                    &task,
                    &mut child,
                    &mut exited,
                    &mut last_check,
                )?
            };
            if eof {
                break;
            }
            if exited.is_none() {
                if let Some(status) = child.try_wait()? {
                    exited = Some((status, Instant::now()));
                    continue;
                }
                last_check = Instant::now();
            }
            let wait = match exited {
                Some((_, at)) => match DRAIN.checked_sub(at.elapsed()) {
                    Some(left) if !left.is_zero() => left.min(POLL),
                    _ => {
                        let _ = drain_bounded(&mut reader, &mut line, &task)?;
                        break;
                    }
                },
                None => POLL,
            };
            wait_readable(&reader, wait);
        }
        if !line.is_empty() {
            task.log(String::from_utf8_lossy(&line).into_owned());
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

    fn drain_running(
        reader: &mut PipeReader,
        line: &mut Vec<u8>,
        task: &Task,
        child: &mut Child,
        exited: &mut Option<(ExitStatus, Instant)>,
        last_check: &mut Instant,
    ) -> io::Result<bool> {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(read) => emit_lines(&buffer[..read], line, task),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
            if last_check.elapsed() >= POLL {
                if let Some(status) = child.try_wait()? {
                    *exited = Some((status, Instant::now()));
                    return Ok(false);
                }
                *last_check = Instant::now();
            }
        }
    }

    fn drain_bounded(reader: &mut PipeReader, line: &mut Vec<u8>, task: &Task) -> io::Result<bool> {
        let mut pending = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut eof = false;
        while pending.len() < MAX_DRAIN_BYTES {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(read) => pending.extend_from_slice(&buffer[..read]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        emit_lines(&pending, line, task);
        Ok(eof)
    }

    fn emit_lines(bytes: &[u8], line: &mut Vec<u8>, task: &Task) {
        for &byte in bytes {
            if byte == b'\n' {
                task.log(String::from_utf8_lossy(line).into_owned());
                line.clear();
            } else {
                line.push(byte);
            }
        }
    }

    fn wait_readable(reader: &PipeReader, duration: Duration) {
        let timeout = Timespec {
            tv_sec: duration.as_secs() as _,
            tv_nsec: duration.subsec_nanos() as _,
        };
        let _ = poll(&mut [PollFd::new(reader, PollFlags::IN)], Some(&timeout));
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
        let (status, events) =
            Recorder::record(|| run(sh("(sleep 30 &) ; echo done"), "x").unwrap());
        assert!(status.success());
        assert_eq!(logs(&events), ["done"]);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_slow_sink_does_not_drop_the_end_of_a_burst() {
        use mise_pkg_core::progress::{Sink, scoped};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct SlowSink(Mutex<Vec<String>>);

        impl Sink for SlowSink {
            fn event(&self, event: &Event) {
                if let Event::Log { line, .. } = event {
                    std::thread::sleep(Duration::from_millis(5));
                    self.0.lock().unwrap().push(line.clone());
                }
            }
        }

        // 300 lines * 5 ms = 1.5 s > DRAIN (1 s), plus a process holding the
        // pipe open so EOF alone does not keep the loop alive indefinitely.
        let sink = Arc::new(SlowSink::default());
        let status = scoped(sink.clone(), || {
            run(
                sh("(sleep 30 &) ; i=1; while [ $i -le 300 ]; do echo line-$i; i=$((i+1)); done; exit 1"),
                "burst",
            )
            .unwrap()
        });
        assert_eq!(status.code(), Some(1));
        let received = sink.0.lock().unwrap();
        assert_eq!(received.len(), 300);
        assert_eq!(received.first().map(String::as_str), Some("line-1"));
        assert_eq!(received.last().map(String::as_str), Some("line-300"));
    }
}
