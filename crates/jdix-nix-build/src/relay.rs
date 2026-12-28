//! Copies what a builder prints to the standard streams of this process.
//!
//! A builder only gets a pipe, whatever the caller's stream is, and a thread
//! passes on the bytes as they are.

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::thread::JoinHandle;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

/// How much to copy once the builder has ended, if a process that it left
/// behind goes on printing. A pipe holds less than this on any system.
const MAX_REST: usize = 1 << 20;

/// The threads that copy. Dropping this once the builder has ended waits until
/// everything it printed is passed on, but not for processes that it left
/// behind.
pub(crate) struct Relay {
    ended: Option<PipeWriter>,
    signal: PipeReader,
    threads: Vec<JoinHandle<io::Result<()>>>,
}

impl Relay {
    pub(crate) fn new() -> io::Result<Self> {
        let (signal, ended) = io::pipe()?;
        Ok(Self {
            ended: Some(ended),
            signal,
            threads: Vec::new(),
        })
    }

    /// A pipe to `stream`, for the builder.
    pub(crate) fn to(&mut self, stream: impl AsFd) -> io::Result<PipeWriter> {
        let mut stream = File::from(stream.as_fd().try_clone_to_owned()?);
        self.pipe(move |bytes| write_all(&mut stream, bytes))
    }

    /// A pipe whose contents go to `write` in order, until that fails.
    pub(crate) fn pipe(
        &mut self,
        write: impl FnMut(&[u8]) -> io::Result<()> + Send + 'static,
    ) -> io::Result<PipeWriter> {
        let ended = self.signal.try_clone()?;
        let (reader, writer) = io::pipe()?;
        let flags = fcntl_getfl(&reader)?;
        fcntl_setfl(&reader, flags | OFlags::NONBLOCK)?;
        let copy = std::thread::Builder::new()
            .name("jdix-output".into())
            // If `write` fails, this closes the pipe, and then the builder
            // can't print any more, as if it had the stream itself.
            .spawn(move || copy(reader, write, &ended))?;
        self.threads.push(copy);
        Ok(writer)
    }

    /// Like dropping this, but also wait for every other process that has a pipe open. That
    /// goes in the order in which the pipes were made. Once one's `write` has failed, the
    /// ones after it don't wait for other processes any more.
    pub(crate) fn finish(mut self) {
        while !self.threads.is_empty() {
            if !matches!(self.threads.remove(0).join(), Ok(Ok(()))) {
                return;
            }
        }
    }

    /// Like dropping this, but wait no longer than until `deadline` for a
    /// stream that takes nothing. A thread that is not done then goes on by
    /// itself.
    #[cfg(target_os = "linux")]
    pub(crate) fn finish_by(mut self, deadline: Instant) {
        drop(self.ended.take());
        while self.threads.iter().any(|thread| !thread.is_finished()) {
            if Instant::now() >= deadline {
                self.threads.clear();
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        drop(self.ended.take());
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Copy until the pipe ends or `write` fails, or until the pipe is empty after
/// the other end of `ended` was closed.
fn copy(
    mut from: PipeReader,
    mut write: impl FnMut(&[u8]) -> io::Result<()>,
    ended: &PipeReader,
) -> io::Result<()> {
    let mut buffer = [0; 16 << 10];
    let mut rest = MAX_REST;
    loop {
        let mut ready = [
            PollFd::new(&from, PollFlags::IN),
            PollFd::new(ended, PollFlags::IN),
        ];
        retry(|| poll(&mut ready, None))?;
        // Look at this first: whatever the builder printed is then there.
        let has_ended = !ready[1].revents().is_empty();
        let count = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if has_ended {
                    return Ok(());
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        write(&buffer[..count])?;
        if has_ended {
            rest = rest.saturating_sub(count);
            if rest == 0 {
                return Ok(());
            }
        }
    }
}

/// Like [Write::write_all], also if somebody made the stream non-blocking.
fn write_all(to: &mut File, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match to.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                retry(|| poll(&mut [PollFd::new(&*to, PollFlags::OUT)], None))?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn retry<T>(mut call: impl FnMut() -> rustix::io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(rustix::io::Errno::INTR) => {}
            result => return Ok(result?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::null());
        command
    }

    /// Run `script` with both streams copied to files.
    fn relayed(script: &str) -> (Option<i32>, Vec<u8>, Vec<u8>) {
        let files = [(); 2].map(|()| tempfile::NamedTempFile::new().unwrap());
        let mut relay = Relay::new().unwrap();
        let mut command = sh(script);
        command
            .stdout(relay.to(files[0].as_file()).unwrap())
            .stderr(relay.to(files[1].as_file()).unwrap());
        let status = command.status().unwrap();
        drop(relay);
        let [out, err] = files.map(|file| std::fs::read(file.path()).unwrap());
        (status.code(), out, err)
    }

    #[test]
    fn every_byte_arrives_in_order() {
        // More than both pipes hold, in turns, and no UTF-8 or last newline.
        let (code, out, err) = relayed(
            "i=0; while [ $i -lt 20000 ]; do echo out-$i; echo err-$i >&2; i=$((i+1)); done
             printf '\\377\\000\\r end'; exit 3",
        );
        let lines = |name: &str| {
            let lines: String = (0..20000).map(|i| format!("{name}-{i}\n")).collect();
            lines.into_bytes()
        };
        assert_eq!(code, Some(3));
        assert!(out == [lines("out").as_slice(), b"\xff\0\r end"].concat());
        assert!(err == lines("err"));
    }

    #[test]
    fn a_process_left_behind_holds_nothing_up() {
        for script in [
            "echo done; sleep 30 & exit 0",
            "echo done; (trap '' TERM; while echo more; do :; done) 2>/dev/null & exit 0",
        ] {
            let started = Instant::now();
            let (code, out, _) = relayed(script);
            assert!(started.elapsed() < Duration::from_secs(10), "{script}");
            assert_eq!(code, Some(0));
            assert!(out.starts_with(b"done\n"));
        }
    }

    #[test]
    fn a_builder_notices_that_nobody_reads() {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let mut relay = Relay::new().unwrap();
        let mut command = sh("while echo more; do :; done 2>/dev/null; exit 7");
        command.stdout(relay.to(writer).unwrap());
        // The signal for it, or the error if that is ignored.
        let status = command.status().unwrap();
        assert!(!status.success(), "{status}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stream_that_takes_nothing_holds_up_until_the_deadline() {
        // More than the stream and the pipe hold together.
        let (reader, writer) = io::pipe().unwrap();
        let mut relay = Relay::new().unwrap();
        let mut command = sh("exec 2>/dev/null; while echo more; do :; done");
        command.stdout(relay.to(&writer).unwrap());
        let mut child = command.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        child.kill().unwrap();
        child.wait().unwrap();
        let started = Instant::now();
        relay.finish_by(started + Duration::from_millis(200));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
        drop(reader);
    }

    #[test]
    fn a_slow_reader_gets_everything() {
        let (mut reader, writer) = io::pipe().unwrap();
        let flags = fcntl_getfl(&writer).unwrap();
        fcntl_setfl(&writer, flags | OFlags::NONBLOCK).unwrap();
        let mut relay = Relay::new().unwrap();
        let mut command = sh("i=0; while [ $i -lt 30000 ]; do echo line-$i; i=$((i+1)); done");
        command.stdout(relay.to(&writer).unwrap());
        drop(writer);
        let read = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            text
        });
        assert!(command.status().unwrap().success());
        drop(relay);
        assert_eq!(read.join().unwrap().lines().count(), 30000);
    }
}
