//! A builder's output, reported line by line as progress.
//!
//! With no progress sink installed, what the builder prints is copied to the
//! caller's stderr, see [crate::relay]. With one, both of its streams go through
//! another pipe and each line becomes an [Event::Log](jdix_core::progress::Event::Log)
//! of a `building <name>` task, which the host shows or keeps as it
//! chooses. macOS builds read their own pipe and report through
//! [jdix_core::progress::Logger] the same way.
#[cfg(target_os = "linux")]
pub(super) use linux::Capture;
#[cfg(not(target_os = "macos"))]
pub(super) use linux::run;

/// Maximum bytes kept for a single builder output line without a newline,
/// bounding memory when a builder emits binary data or `\r`-only progress.
pub(super) const MAX_LINE_BYTES: usize = 64 << 10;

/// Accumulates bytes into `\n`-delimited lines, truncating any line longer
/// than [MAX_LINE_BYTES] until the next newline.
#[derive(Default)]
pub(super) struct LineBuffer {
    bytes: Vec<u8>,
}

impl LineBuffer {
    pub(super) fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(String)) {
        for &byte in bytes {
            if byte == b'\n' {
                emit(String::from_utf8_lossy(&self.bytes).into_owned());
                self.bytes.clear();
            } else if self.bytes.len() < MAX_LINE_BYTES {
                self.bytes.push(byte);
            }
        }
    }

    pub(super) fn finish(&mut self, mut emit: impl FnMut(String)) {
        if !self.bytes.is_empty() {
            emit(String::from_utf8_lossy(&self.bytes).into_owned());
            self.bytes.clear();
        }
    }
}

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
    use super::LineBuffer;
    use crate::{BuildError, SandboxError, relay::Relay, sandbox::start_build};
    use jdix_core::progress::{self, Task};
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

    /// Captures a spawned builder's stdout and stderr into a `building <name>`
    /// progress task when progress is enabled.
    pub(in super::super) struct Capture {
        task: Task,
        reader: PipeReader,
        line: LineBuffer,
        pending: Vec<u8>,
        eof: bool,
    }

    impl Capture {
        /// Attach a capture pipe to `command` if progress is enabled. Drop or
        /// consume `command` after spawning so the parent closes the write end.
        pub(in super::super) fn attach(
            command: &mut Command,
            name: &str,
        ) -> io::Result<Option<Self>> {
            if !progress::enabled() {
                return Ok(None);
            }
            let task = Task::start(format!("building {name}"));
            let (reader, writer) = io::pipe()?;
            command.stdout(writer.try_clone()?).stderr(writer);
            Ok(Some(Self {
                task,
                reader,
                line: LineBuffer::default(),
                pending: Vec::new(),
                eof: false,
            }))
        }

        /// Drain the pipe while `child` runs and return as soon as `child`
        /// exits, before waiting for leftover pipe holders or emitting the
        /// final buffered burst, so callers such as unsandboxed builds can
        /// terminate leftover processes first.
        pub(in super::super) fn wait_running(
            &mut self,
            child: &mut Child,
        ) -> io::Result<ExitStatus> {
            // Reading non-blockingly on this thread avoids a detached reader
            // thread that would leak if a background process kept the pipe open.
            let flags = fcntl_getfl(&self.reader).map_err(io::Error::from)?;
            fcntl_setfl(&self.reader, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;

            let mut buffer = [0u8; 8192];
            loop {
                while !self.eof {
                    match self.reader.read(&mut buffer) {
                        Ok(0) => {
                            self.eof = true;
                            break;
                        }
                        Ok(read) => {
                            self.pending.extend_from_slice(&buffer[..read]);
                            // Check whether the builder exited before invoking a
                            // potentially slow progress sink.
                            if let Some(status) = child.try_wait()? {
                                return Ok(status);
                            }
                            self.flush_pending();
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                if self.eof {
                    return child.wait();
                }
                wait_readable(&self.reader, POLL);
            }
        }

        /// Drain any remaining output after the builder (and any settled
        /// descendants) have exited, waiting at most [DRAIN] if an untracked
        /// process still holds the pipe open.
        pub(in super::super) fn drain_after_exit(&mut self) -> io::Result<()> {
            self.flush_pending();
            let started = Instant::now();
            while !self.eof {
                self.eof = drain_bounded(&mut self.reader, &mut self.line, &self.task)?;
                if self.eof {
                    break;
                }
                let Some(left) = DRAIN.checked_sub(started.elapsed()) else {
                    let _ = drain_bounded(&mut self.reader, &mut self.line, &self.task)?;
                    break;
                };
                if left.is_zero() {
                    let _ = drain_bounded(&mut self.reader, &mut self.line, &self.task)?;
                    break;
                }
                wait_readable(&self.reader, left.min(POLL));
            }
            self.line.finish(|text| self.task.log(text));
            Ok(())
        }

        fn flush_pending(&mut self) {
            if !self.pending.is_empty() {
                self.line.push(&self.pending, |text| self.task.log(text));
                self.pending.clear();
            }
        }

        /// Mark the `building <name>` task finished.
        pub(in super::super) fn finish(self) {
            self.task.finish();
        }
    }

    /// Run a builder to completion, reporting it as building `name`.
    pub(in super::super) fn run(
        mut command: Command,
        name: &str,
    ) -> Result<ExitStatus, BuildError> {
        let Some(mut capture) = Capture::attach(&mut command, name)? else {
            let mut relay = Relay::new()?;
            let pipe = relay.to(io::stderr())?;
            command.stdout(pipe.try_clone()?).stderr(pipe);
            let mut started = start_build(command).map_err(SandboxError::Launch)?;
            return Ok(started.child.wait().map_err(SandboxError::Launch)?);
        };
        // This drops our copies of the write end, so the pipe ends with the
        // builder's.
        let mut started = start_build(command).map_err(SandboxError::Launch)?;
        let status = capture.wait_running(&mut started.child)?;
        capture.drain_after_exit()?;
        if status.success() {
            capture.finish();
        }
        Ok(status)
    }

    fn drain_bounded(
        reader: &mut PipeReader,
        line: &mut LineBuffer,
        task: &Task,
    ) -> io::Result<bool> {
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
        line.push(&pending, |text| task.log(text));
        Ok(eof)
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

    #[test]
    fn overlong_lines_are_bounded() {
        let mut buffer = LineBuffer::default();
        let mut lines = Vec::new();
        let chunk = vec![b'a'; 32 << 10];
        for _ in 0..8 {
            buffer.push(&chunk, |line| lines.push(line));
        }
        assert!(lines.is_empty());
        buffer.push(b"\ntail", |line| lines.push(line));
        buffer.finish(|line| lines.push(line));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_LINE_BYTES);
        assert_eq!(lines[1], "tail");
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod linux_tests {
    use super::linux::run;
    use jdix_core::progress::{Event, Outcome, Recorder, outcomes};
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
    fn a_host_without_a_shell_still_sets_the_umask_of_nix() {
        use rustix::{fs::Mode, process::umask};
        let dir = tempfile::tempdir().unwrap();
        // A thread of its own, so that this umask reaches no other test.
        std::thread::scope(|scope| {
            let test = scope.spawn(|| {
                if !crate::sandbox::own_umask() {
                    return;
                }
                umask(Mode::from_raw_mode(0o077));
                crate::sandbox::hide_shells();
                let build = || {
                    let mut command = sh("umask >umask; umask");
                    command.current_dir(dir.path());
                    assert!(run(command, "x").unwrap().success());
                    std::fs::read_to_string(dir.path().join("umask")).unwrap()
                };
                assert_eq!(build(), "0022\n");
                let (written, events) = Recorder::record(build);
                assert_eq!(written, "0022\n");
                assert_eq!(logs(&events), ["0022"]);
                assert_eq!(umask(Mode::empty()), Mode::from_raw_mode(0o077));
            });
            test.join().unwrap();
        });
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
        use jdix_core::progress::{Sink, scoped};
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
