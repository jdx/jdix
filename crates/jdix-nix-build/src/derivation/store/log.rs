//! A builder's output, reported line by line as progress.
//!
//! With no progress sink installed, what the builder prints is copied to the
//! caller's stderr, see [crate::relay]. With one, both of its streams go through
//! another pipe and each line becomes an [Event::Log](jdix_core::progress::Event::Log)
//! of a `building <name>` task, which the host shows or keeps as it
//! chooses. A line over [MAX_LINE_BYTES] goes out in pieces. macOS builds read their own pipe and report through
//! [jdix_core::progress::Logger] the same way.
use jdix_core::progress::{LinePart, Logger};
#[cfg(target_os = "linux")]
pub(super) use linux::Capture;
#[cfg(not(target_os = "macos"))]
pub(super) use linux::run;

/// How much of a line without a newline is kept before it is reported, bounding
/// memory when a builder emits binary data or `\r`-only progress. A character
/// that begins within it is kept whole, with up to 3 bytes more, and a line that
/// ends there is not split.
pub(super) const MAX_LINE_BYTES: usize = 64 << 10;

/// Splits a builder's output into lines, and a line longer than
/// [MAX_LINE_BYTES] into pieces.
#[derive(Default)]
pub(super) struct LineBuffer {
    bytes: Vec<u8>,
    /// Whether pieces of the current line are already reported.
    started: bool,
}

impl LineBuffer {
    pub(super) fn push(&mut self, bytes: &[u8], logger: &Logger) {
        for &byte in bytes {
            if byte == b'\n' {
                self.end(logger);
                continue;
            }
            if self.bytes.len() >= MAX_LINE_BYTES {
                if continues_character(&self.bytes, byte) {
                    // Without this, the buffer would double.
                    self.bytes.reserve_exact(1);
                } else {
                    // The line goes on, so its last piece is never empty.
                    let part = match self.started {
                        false => LinePart::Start,
                        true => LinePart::Middle,
                    };
                    logger.log_piece(part, &String::from_utf8_lossy(&self.bytes));
                    self.bytes.clear();
                    self.started = true;
                }
            }
            self.bytes.push(byte);
        }
    }

    /// Report what is left once the output has ended.
    pub(super) fn finish(&mut self, logger: &Logger) {
        if !self.bytes.is_empty() {
            self.end(logger);
        }
    }

    fn end(&mut self, logger: &Logger) {
        let text = String::from_utf8_lossy(&self.bytes);
        match self.started {
            false => logger.log(text),
            true => logger.log_piece(LinePart::End, &text),
        }
        self.bytes.clear();
        self.started = false;
    }
}

/// Whether `bytes` end with the beginning of a UTF-8 character that `next`
/// goes on with.
fn continues_character(bytes: &[u8], next: u8) -> bool {
    (1..=3).any(|len| {
        let Some(start) = bytes.len().checked_sub(len) else {
            return false;
        };
        let mut end = [0; 4];
        end[..len].copy_from_slice(&bytes[start..]);
        end[len] = next;
        // No error length means that only more bytes are missing.
        let begins = |text: &[u8]| {
            std::str::from_utf8(text)
                .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
        };
        begins(&end[..len]) && (begins(&end[..=len]) || std::str::from_utf8(&end[..=len]).is_ok())
    })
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
            self.line.finish(&self.task.logger());
            Ok(())
        }

        fn flush_pending(&mut self) {
            if !self.pending.is_empty() {
                self.line.push(&self.pending, &self.task.logger());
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
        line.push(&pending, &task.logger());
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
pub(super) mod tests {
    use super::*;
    use jdix_core::progress::{Event, LogPiece, Recorder, Sink, Task, scoped};
    use std::sync::{Arc, Mutex};

    #[test]
    fn names_drop_the_hash() {
        let hashed = "0123456789abcdfghijklmnpqrsvwxyz-hello-2.12";
        assert_eq!(display_name([hashed].into_iter()), "hello-2.12");
        assert_eq!(display_name(["plain"].into_iter()), "plain");
        assert_eq!(display_name(std::iter::empty()), "");
    }

    // What a sink gets, by task. `None` is a whole line.
    #[derive(Default)]
    pub(crate) struct Pieces(Mutex<Vec<(Option<LinePart>, String)>>);

    impl Sink for Pieces {
        fn event(&self, event: &Event) {
            match event {
                Event::Log { line, .. } => self.0.lock().unwrap().push((None, line.clone())),
                // Shows whether the end of a line came before the task's.
                Event::Finish { outcome, .. } => {
                    self.0.lock().unwrap().push((None, format!("{outcome:?}")));
                }
                _ => {}
            }
        }

        fn log_piece(&self, piece: &LogPiece<'_>) {
            let piece = (Some(piece.part), piece.text.to_owned());
            self.0.lock().unwrap().push(piece);
        }
    }

    impl Pieces {
        /// What `f` reports, without the task's end.
        pub(crate) fn of(f: impl FnOnce(&Logger)) -> Vec<(Option<LinePart>, String)> {
            let mut pieces = Self::record(|| {
                let task = Task::start("building x");
                f(&task.logger());
                task.finish();
            });
            assert_eq!(pieces.pop(), Some((None, "Done".to_owned())));
            pieces
        }

        /// What `f` reports, with the end of each task.
        pub(crate) fn record(f: impl FnOnce()) -> Vec<(Option<LinePart>, String)> {
            let sink = Arc::new(Self::default());
            scoped(sink.clone(), f);
            sink.so_far()
        }

        pub(crate) fn so_far(&self) -> Vec<(Option<LinePart>, String)> {
            self.0.lock().unwrap().clone()
        }
    }

    // Report `output` in reads of `size` bytes, and check what holds for every
    // output: the same lines, the memory limit and the order of the parts.
    fn reported(output: &[u8], size: usize) -> Vec<(Option<LinePart>, String)> {
        let pieces = Pieces::of(|logger| {
            let mut buffer = LineBuffer::default();
            for read in output.chunks(size) {
                buffer.push(read, logger);
                assert!(buffer.bytes.capacity() <= MAX_LINE_BYTES + 3);
            }
            buffer.finish(logger);
        });
        let mut lines = vec![String::new()];
        let mut last = None;
        for (part, text) in &pieces {
            let open = matches!(last, Some(LinePart::Start | LinePart::Middle));
            assert_eq!(
                open,
                matches!(part, Some(LinePart::Middle | LinePart::End)),
                "{part:?} after {last:?}"
            );
            if matches!(part, Some(LinePart::Start | LinePart::Middle)) {
                assert!(text.len() >= MAX_LINE_BYTES);
            }
            assert!(!text.is_empty() || part.is_none());
            lines.last_mut().unwrap().push_str(text);
            if matches!(part, None | Some(LinePart::End)) {
                lines.push(String::new());
            }
            last = *part;
        }
        assert_eq!(lines.pop().as_deref(), Some(""), "a line has no end");
        let text = String::from_utf8_lossy(output);
        let expected: Vec<_> = text.lines().collect();
        assert!(lines == expected, "the lines differ");
        pieces
    }

    #[test]
    fn long_lines_are_reported_in_pieces() {
        use LinePart::{End, Middle, Start};
        const MAX: usize = MAX_LINE_BYTES;
        let line = |len: usize| {
            let digits = b"0123456789abcdef".iter().copied();
            digits.cycle().take(len).collect::<Vec<u8>>()
        };
        for (len, expected) in [
            (0, vec![(None, 0)]),
            (MAX - 1, vec![(None, MAX - 1)]),
            // Not cut, so not in pieces.
            (MAX, vec![(None, MAX)]),
            (MAX + 1, vec![(Some(Start), MAX), (Some(End), 1)]),
            (2 * MAX, vec![(Some(Start), MAX), (Some(End), MAX)]),
            (
                200 << 10,
                vec![
                    (Some(Start), MAX),
                    (Some(Middle), MAX),
                    (Some(Middle), MAX),
                    (Some(End), 8 << 10),
                ],
            ),
        ] {
            for size in [1, 7, 8192] {
                let lengths = |pieces: &[(Option<LinePart>, String)]| {
                    let lengths = pieces.iter().map(|(part, text)| (*part, text.len()));
                    lengths.collect::<Vec<_>>()
                };
                let mut output = line(len);
                if len > 0 {
                    assert_eq!(lengths(&reported(&output, size)), expected);
                }
                output.extend_from_slice(b"\ntail");
                let mut expected = expected.clone();
                expected.push((None, 4));
                assert_eq!(lengths(&reported(&output, size)), expected);
            }
        }
    }

    #[test]
    fn pieces_split_no_character() {
        let characters: [&[u8]; 9] = [
            "é".as_bytes(),
            "€".as_bytes(),
            "🦀".as_bytes(),
            // Not UTF-8: no beginning, only a beginning, one that something
            // else follows, too large, half of a UTF-16 pair and no byte of it.
            b"\x80\x80\x80\x80",
            b"\xf0\x9f\xa6",
            b"\xf0\x9f\xc3\xa9",
            b"\xf4\x90\x80\x80",
            b"\xed\xa0\x80",
            b"\xff\xfe",
        ];
        for character in characters {
            for before in 0..5 {
                let mut output = vec![b'a'; MAX_LINE_BYTES - before];
                output.extend_from_slice(character);
                output.extend_from_slice(b"rest");
                for size in [1, 7, 8192] {
                    let pieces = reported(&output, size);
                    // Valid text gets no replacement character.
                    let valid = std::str::from_utf8(character).is_ok();
                    let replaced = pieces.iter().any(|(_, text)| text.contains('\u{fffd}'));
                    assert_eq!(valid, !replaced);
                }
            }
        }
    }

    #[test]
    fn a_line_that_ends_with_the_character_at_the_limit_is_whole() {
        let line = format!("{}é", "a".repeat(MAX_LINE_BYTES - 1));
        assert_eq!(line.len(), MAX_LINE_BYTES + 1);
        for size in [1, 7, 8192] {
            let whole = reported(format!("{line}\n").as_bytes(), size);
            assert_eq!(whole, [(None, line.clone())]);
            let longer = reported(format!("{line}b\n").as_bytes(), size);
            let pieces = [
                (Some(LinePart::Start), line.clone()),
                (Some(LinePart::End), "b".to_owned()),
            ];
            assert_eq!(longer, pieces);
        }
    }

    #[test]
    fn a_host_that_ignores_pieces_gets_the_beginning_of_a_long_line() {
        let ((), events) = Recorder::record(|| {
            let task = Task::start("building x");
            let mut buffer = LineBuffer::default();
            // The limit is within the last character of the first piece.
            let line = format!("a{}\nnext\n", "€".repeat(50_000));
            buffer.push(line.as_bytes(), &task.logger());
            task.finish();
        });
        let lines: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Log { line, .. } => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 2);
        // mise takes a line of this length for a cut one.
        assert!(lines[0].len() >= MAX_LINE_BYTES);
        assert!(lines[0].ends_with('€'));
        assert_eq!(lines[1], "next");
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod linux_tests {
    use super::linux::{Capture, run};
    use super::{LinePart, MAX_LINE_BYTES, tests::Pieces};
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

    // Prints 100,000 bytes and no newline.
    const LONG: &str = "head -c 100000 /dev/zero | tr '\\0' a";

    fn lengths(pieces: &[(Option<LinePart>, String)]) -> Vec<(Option<LinePart>, usize)> {
        let lengths = pieces.iter().map(|(part, text)| (*part, text.len()));
        lengths.collect()
    }

    #[test]
    fn a_long_line_ends_with_the_builder() {
        let long = [
            (Some(LinePart::Start), MAX_LINE_BYTES),
            (Some(LinePart::End), 100_000 - MAX_LINE_BYTES),
        ];
        // The end of the output, an error and a signal, as after Ctrl-C.
        for (end, success, outcome) in [
            ("", true, "Done"),
            ("; exit 3", false, "Failed"),
            ("; kill -KILL $$", false, "Failed"),
        ] {
            let mut pieces = Pieces::record(|| {
                let status = run(sh(&format!("{LONG}{end}")), "x").unwrap();
                assert_eq!(status.success(), success);
            });
            assert_eq!(pieces.pop(), Some((None, outcome.to_owned())), "{end}");
            assert_eq!(lengths(&pieces), long, "{end}");
        }
    }

    #[test]
    fn a_long_line_without_an_end_is_over_when_its_task_is() {
        // As when reading the output fails: what is buffered is dropped.
        let mut pieces = Pieces::record(|| {
            let mut command = sh(&format!("{LONG}; sleep 30"));
            let mut capture = Capture::attach(&mut command, "x").unwrap().unwrap();
            let mut child = command.spawn().unwrap();
            drop(command);
            let pid = rustix::process::Pid::from_child(&child);
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
                });
                assert!(!capture.wait_running(&mut child).unwrap().success());
            });
        });
        assert_eq!(pieces.pop(), Some((None, "Failed".to_owned())));
        assert_eq!(lengths(&pieces), [(Some(LinePart::Start), MAX_LINE_BYTES)]);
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
