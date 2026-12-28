//! What a development shell's setup prints, collected up to a limit.

use crate::relay::Relay;
use crate::{BuildError, SandboxError};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The most that setup can leave for the hook, the command or a capture: twice the most
/// that jdix keeps of a captured shell, as it reads some variables that it then leaves
/// out. The largest of 19 real shells left 0.4 MiB.
pub(super) const MAX_BYTES: usize = 64 << 20;

/// How much of what setup prints to stderr stays for the error if it fails.
const ERRORS: usize = 64 << 10;

/// Where the stderr of setup goes.
pub(super) enum Errors {
    /// To the end of the returned one.
    Kept,
    /// To this process's own, as it comes.
    Shown,
}

#[derive(Debug, thiserror::Error)]
#[error("a development shell whose setup leaves more than {} MiB of variables, functions and output", MAX_BYTES >> 20)]
struct TooMuch;

pub(super) fn too_much() -> io::Error {
    io::Error::other(TooMuch)
}

/// The error for a shell that failed with `error`: the one of [too_much] as it is, any
/// other as `sandbox` says it.
pub(super) fn failed(error: io::Error, sandbox: fn(io::Error) -> SandboxError) -> BuildError {
    match error.get_ref().and_then(|error| error.downcast_ref()) {
        Some(error @ TooMuch) => BuildError::Unsupported(error.to_string()),
        None => sandbox(error).into(),
    }
}

/// Run `command`, which runs setup, and return what it wrote to stdout, up to
/// [MAX_BYTES]. More than that ends it with an error. Its stdin is empty.
///
/// A process that setup left behind can keep both pipes open for as long as it lives:
/// macOS has no PID namespace to end it with the command.
pub(super) fn collect(command: &mut Command, errors: Errors) -> io::Result<Output> {
    collect_up_to(MAX_BYTES, command, errors)
}

fn collect_up_to(max: usize, command: &mut Command, errors: Errors) -> io::Result<Output> {
    let mut relay = Relay::new()?;
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    // Set once the command has started, so whichever of the two is later ends it.
    let started: Arc<OnceLock<Pid>> = Arc::default();
    let full: Arc<OnceLock<()>> = Arc::default();
    command.stdin(Stdio::null()).stdout(relay.pipe({
        let (stdout, started, full) = (stdout.clone(), started.clone(), full.clone());
        move |bytes| {
            let mut stdout = stdout.lock().unwrap_or_else(PoisonError::into_inner);
            if bytes.len() > max - stdout.len() {
                let _ = full.set(());
                started.get().map(|pid| kill_process(*pid, Signal::KILL));
                return Err(too_much());
            }
            stdout.extend_from_slice(bytes);
            Ok(())
        }
    })?);
    command.stderr(match errors {
        Errors::Shown => relay.to(io::stderr())?,
        Errors::Kept => relay.pipe({
            let stderr = stderr.clone();
            move |bytes| {
                let mut stderr = stderr.lock().unwrap_or_else(PoisonError::into_inner);
                stderr.extend_from_slice(bytes);
                let more = stderr.len().saturating_sub(ERRORS);
                stderr.drain(..more);
                Ok(())
            }
        })?,
    });
    let mut child = command.spawn()?;
    let _ = started.set(Pid::from_child(&child));
    if full.get().is_some() {
        child.kill()?;
    }
    // Not reaped until nothing can end it any more: its number could be another's then.
    let ended = loop {
        match waitid(
            WaitId::Pid(Pid::from_child(&child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Err(rustix::io::Errno::INTR) => {}
            ended => break ended,
        }
    };
    drop(relay);
    let status = child.wait()?;
    ended?;
    if full.get().is_some() {
        return Err(too_much());
    }
    let take = |bytes: &Mutex<Vec<u8>>| {
        std::mem::take(&mut *bytes.lock().unwrap_or_else(PoisonError::into_inner))
    };
    Ok(Output {
        status,
        stdout: take(&stdout),
        stderr: take(&stderr),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn sh(max: usize, script: &str) -> io::Result<Output> {
        let mut command = Command::new("/bin/sh");
        collect_up_to(max, command.args(["-c", script]), Errors::Kept)
    }

    #[test]
    fn output_up_to_the_limit_is_kept_whole() {
        let output = sh(5, "cat; printf 12345; printf error >&2; exit 3").unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(
            (&*output.stdout, &*output.stderr),
            (&b"12345"[..], &b"error"[..])
        );
        assert!(sh(4, "printf 12345").is_err());
    }

    #[test]
    fn more_ends_the_command() {
        let started = Instant::now();
        // It ignores that nobody reads any more.
        let script = "trap '' PIPE; while :; do echo more; done 2>/dev/null";
        let error = sh(1 << 20, script).unwrap_err().to_string();
        assert!(error.contains("leaves more than 64 MiB"), "{error}");
        let script = "trap '' PIPE; echo more; sleep 60";
        assert!(sh(2, script).is_err());
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn only_the_end_of_the_errors_stays() {
        let script = "i=0; while [ $i -lt 20000 ]; do echo line-$i; i=$((i+1)); done >&2";
        let output = sh(0, script).unwrap();
        assert_eq!(output.stderr.len(), ERRORS);
        assert!(output.stderr.ends_with(b"line-19999\n"));
    }

    #[test]
    fn a_process_left_behind_holds_nothing_up() {
        let started = Instant::now();
        let output = sh(100, "echo done; sleep 60 & exit 0").unwrap();
        assert_eq!(output.stdout, b"done\n");
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
