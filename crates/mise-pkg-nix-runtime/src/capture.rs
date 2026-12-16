use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{Pid, Signal, kill_process_group};
use std::io::{self, Error, ErrorKind, PipeReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

// Drain both pipes without blocking on EOF or writing untrusted output to disk.
fn pipe() -> io::Result<(PipeReader, Stdio)> {
    let (reader, writer) = io::pipe()?;
    fcntl_setfl(&reader, fcntl_getfl(&reader)? | OFlags::NONBLOCK)?;
    Ok((reader, writer.into()))
}

fn drain(reader: &mut PipeReader, bytes: &mut Vec<u8>, limit: usize) -> io::Result<()> {
    let remaining = limit - bytes.len();
    let result = reader.take(remaining as u64 + 1).read_to_end(bytes);
    if bytes.len() > limit {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Nix output exceeded limit",
        ));
    }
    match result {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn run(mut command: Command, timeout: Duration, limit: usize) -> io::Result<Output> {
    let (mut out, stdout_writer) = pipe()?;
    let (mut err, stderr_writer) = pipe()?;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout_writer)
        .stderr(stderr_writer)
        .spawn()?;
    drop(command);
    let start = Instant::now();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut read_output = || -> io::Result<bool> {
        let before = stdout.len() + stderr.len();
        drain(&mut out, &mut stdout, limit)?;
        drain(&mut err, &mut stderr, limit)?;
        Ok(stdout.len() + stderr.len() > before)
    };
    let error = loop {
        if start.elapsed() >= timeout {
            break Error::new(ErrorKind::TimedOut, "Nix planning timed out");
        }
        let progress = match read_output() {
            Ok(progress) => progress,
            Err(error) => break error,
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                // Include bytes written between the last drain and exit.
                read_output()?;
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Err(error) => break error,
            Ok(None) if !progress => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {}
        }
    };
    // The unreaped child still owns the group ID assigned at spawn.
    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}
