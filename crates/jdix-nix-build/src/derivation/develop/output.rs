//! What a development shell's setup prints, collected up to a limit.

use crate::relay::Relay;
use crate::{BuildError, SandboxError};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The most that setup can leave for the hook, the command or a capture: twice the most
/// that jdix keeps of a captured shell, as it reads some variables that it then leaves
/// out. The largest of 19 real shells left 0.4 MiB.
pub(super) const MAX_BYTES: usize = 64 << 20;

/// How much of what setup prints to stderr stays for the error if it fails.
const ERRORS: usize = 64 << 10;

/// Where the stderr of setup goes, and whether to wait for processes that setup left behind
/// and that have it or stdout open. On macOS they can live on, as it has no PID namespace
/// to end them with the command.
pub(super) enum Errors {
    /// To the end of the returned one. This waits for them.
    Kept,
    /// To this process's own, as it comes. This doesn't wait.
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
pub(super) fn collect(command: &mut Command, errors: Errors) -> io::Result<Output> {
    collect_up_to(MAX_BYTES, command, errors)
}

/// Shared with the thread that reads stdout, so that whichever of the two is later ends the
/// command.
#[derive(Default)]
struct State {
    started: Option<Pid>,
    full: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn collect_up_to(max: usize, command: &mut Command, errors: Errors) -> io::Result<Output> {
    let mut relay = Relay::new()?;
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let state: Arc<Mutex<State>> = Arc::default();
    let waits = matches!(errors, Errors::Kept);
    command.stdin(Stdio::null()).stdout(relay.pipe({
        let (stdout, state) = (stdout.clone(), state.clone());
        move |bytes: &[u8]| {
            let mut stdout = lock(&stdout);
            if bytes.len() > max - stdout.len() {
                let mut state = lock(&state);
                state.full = true;
                state.started.map(|pid| kill_process(pid, Signal::KILL));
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
                let mut stderr = lock(&stderr);
                stderr.extend_from_slice(bytes);
                let more = stderr.len().saturating_sub(ERRORS);
                stderr.drain(..more);
                Ok(())
            }
        })?,
    });
    let mut child = command.spawn()?;
    // It has them now. Here they would keep the pipes open.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    {
        let mut state = lock(&state);
        state.started = Some(Pid::from_child(&child));
        if state.full {
            let _ = child.kill();
        }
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
    let full = lock(&state).full;
    if waits && !full && ended.is_ok() {
        // The rest of stdout can still be too much. It was made first, so that then ends
        // the wait for stderr, too.
        relay.finish();
    } else {
        drop(relay);
    }
    let status = child.wait()?;
    ended?;
    if lock(&state).full {
        return Err(too_much());
    }
    let take = |bytes: &Mutex<Vec<u8>>| std::mem::take(&mut *lock(bytes));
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
    fn only_kept_errors_wait_for_a_process_left_behind() {
        let started = Instant::now();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo done; sleep 60 & exit 0"]);
        let output = collect_up_to(100, &mut command, Errors::Shown).unwrap();
        assert_eq!(output.stdout, b"done\n");
        // Nor does anything wait once there is too much.
        assert!(sh(2, "sleep 60 & echo more").is_err());
        assert!(started.elapsed() < Duration::from_secs(30));

        let output = sh(100, "(sleep 1; echo late >&2) & echo done").unwrap();
        assert_eq!(
            (&*output.stdout, &*output.stderr),
            (&b"done\n"[..], &b"late\n"[..])
        );
    }

    #[test]
    fn too_much_after_the_command_ended_is_noticed() {
        let started = Instant::now();
        for errors in ["", "2>/dev/null"] {
            let script = format!("(sleep 1; echo more; exec sleep 60) {errors} & exit 0");
            assert!(sh(2, &script).is_err(), "{script}");
        }
        assert!(started.elapsed() < Duration::from_secs(30));
        // What fits is all there, however late it comes.
        let output = sh(10, "(sleep 1; echo late; echo error >&2) & echo done").unwrap();
        assert_eq!(
            (&*output.stdout, &*output.stderr),
            (&b"done\nlate\n"[..], &b"error\n"[..])
        );
    }

    #[test]
    fn a_limit_reached_while_the_command_starts_ends_it() {
        let started = Instant::now();
        for _ in 0..200 {
            assert!(sh(0, "echo more; trap '' PIPE; exec sleep 60").is_err());
        }
        assert!(started.elapsed() < Duration::from_secs(60));
    }
}
