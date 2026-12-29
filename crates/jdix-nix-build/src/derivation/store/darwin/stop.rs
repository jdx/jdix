//! Stop the builds of this process, see [stop_builds].

use crate::{BuildError, SandboxError};
use rustix::process::{Pid, Signal};
use std::io;
use std::process::{Child, Command};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often to look again whether processes have ended.
const RETRY: Duration = Duration::from_millis(20);

struct State {
    /// Set once, and never cleared.
    stopped: bool,
    /// The builds of [begin] that haven't returned.
    builds: usize,
    /// Builders that nothing has waited for yet, so each number is still theirs.
    builders: Vec<Pid>,
}

static STATE: Mutex<State> = Mutex::new(State {
    stopped: false,
    builds: 0,
    builders: Vec::new(),
});
static ENDED: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stop the store-path builds of this process and wait for up to `limit` until
/// they have ended. For a host that is about to exit, as after Ctrl-C: a
/// builder has a process group of its own, so it doesn't get the terminal's
/// signal, and it goes on when the process that started it is gone.
///
/// Each builder is killed with its process group. Once no process of that group
/// is left, the build removes its private directories and returns an error to its
/// caller. A build that waits for another one or copies its inputs, and one
/// whose builder has just finished, ends as soon as it can. From this call on,
/// every new store-path build of this process fails, too: that can't be undone.
///
/// Returns whether all of these builds have ended. If not, the directories of the
/// others are left, and the next build of the same derivation checks them, as
/// after a crash. A process that has left the builder's group is not found, so
/// `true` doesn't prove that nothing of the build still runs.
///
/// Returns at once if no build runs. It takes locks, so call it on a thread, never
/// in a signal handler. Several threads can call it. It doesn't cover development
/// shells, or builds in `/nix/store` itself.
pub fn stop_builds(limit: Duration) -> bool {
    let started = Instant::now();
    let mut state = state();
    state.stopped = true;
    while state.builds > 0 {
        let Some(left) = limit.checked_sub(started.elapsed()) else {
            // Also with no time to wait, no builder goes on.
            state.builders.iter().copied().for_each(kill);
            return false;
        };
        // Again and again, as a process can miss the signal to its group while it
        // is being made.
        state.builders.iter().copied().for_each(kill);
        state = ENDED
            .wait_timeout(state, left.min(RETRY))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    true
}

/// Kill a builder that nothing has waited for, and its group. It can have moved
/// itself to another group.
fn kill(builder: Pid) {
    let _ = rustix::process::kill_process_group(builder, Signal::KILL);
    let _ = rustix::process::kill_process(builder, Signal::KILL);
}

/// Whether [stop_builds] was called.
pub(super) fn requested() -> bool {
    state().stopped
}

/// Fail once [stop_builds] was called.
pub(in crate::derivation::store) fn check() -> io::Result<()> {
    if requested() {
        return Err(io::Error::other(Stopped));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("the build was stopped")]
struct Stopped;

/// Whether a build failed only because of [stop_builds].
pub(in crate::derivation) fn is_stopped(error: &BuildError) -> bool {
    matches!(error, BuildError::Io(e) if e.get_ref().is_some_and(|e| e.is::<Stopped>()))
}

/// A build that [stop_builds] waits for, until this is dropped.
pub(in crate::derivation::store) struct Running(());

/// Start a build, unless [stop_builds] was called.
pub(in crate::derivation::store) fn begin() -> io::Result<Running> {
    let mut state = state();
    if state.stopped {
        return Err(io::Error::other(Stopped));
    }
    state.builds += 1;
    Ok(Running(()))
}

impl Drop for Running {
    fn drop(&mut self) {
        state().builds -= 1;
        ENDED.notify_all();
    }
}

/// A builder that [stop_builds] kills. Drop this before waiting for the process:
/// after that, its number can belong to another one.
pub(super) struct Builder(Pid);

impl Builder {
    /// Start the builder, unless [stop_builds] was called. That waits meanwhile, so
    /// no builder runs that it doesn't know.
    pub(super) fn spawn(command: &mut Command) -> Result<(Self, Child), BuildError> {
        let mut state = state();
        if state.stopped {
            return Err(io::Error::other(Stopped).into());
        }
        let child = command.spawn().map_err(SandboxError::Launch)?;
        let pid = Pid::from_child(&child);
        state.builders.push(pid);
        Ok((Builder(pid), child))
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        state().builders.retain(|pid| *pid != self.0);
    }
}

/// Wait until every process of `builder`'s group has been killed. The builder has
/// ended, but nothing has waited for it, so the group is still its own.
pub(super) fn end_group(builder: Pid) {
    // Fails once the group has only processes that have ended.
    while rustix::process::kill_process_group(builder, Signal::KILL).is_ok() {
        std::thread::sleep(RETRY);
    }
}

/// Wait until nothing is left of `builder`'s group, after waiting for the builder.
pub(super) fn wait_for_group(builder: Pid) {
    while !super::group_gone(rustix::process::test_kill_process_group(builder)) {
        std::thread::sleep(RETRY);
    }
}
