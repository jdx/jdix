//! End running builds before a signal ends jdix, on macOS.
//!
//! On Linux a build ends with jdix, as its sandbox does. macOS has nothing like it: a
//! builder has a process group of its own, which Ctrl-C in the terminal doesn't reach,
//! and it goes on after jdix is gone, in private directories that nobody removes.

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, mpsc};
use std::thread;
use std::time::Duration;

/// How long the builds have to end. The user can always send another signal.
const LIMIT: Duration = Duration::from_secs(10);

/// A signal is about to end jdix.
static ENDING: AtomicBool = AtomicBool::new(false);

/// Handle the signals that would end jdix, for a command that can build. Another
/// program that jdix becomes or starts gets the default again. If this fails, they
/// end jdix at once, as without it.
pub fn install() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let signals = not_ignored();
        if signals.is_empty() {
            return;
        }
        // The thread first: once a signal is handled, it can't get its default back, so
        // without the thread nothing would end jdix.
        let (registered, wait) = mpsc::channel();
        let watching = thread::Builder::new()
            .name("jdix-signals".into())
            .spawn(move || wait.recv().map(watch));
        if watching.is_ok()
            && let Ok(signals) = Signals::new(signals)
        {
            let _ = registered.send(signals);
        }
    });
}

/// The signals that aren't ignored. `nohup` ignores one, and a script the interrupt of
/// what it starts in the background, and then a build has to go on. Only unsafe code
/// can ask the system, but another program inherits it, and bash can't trap a signal that
/// was ignored when it started. Not `/bin/sh`: an administrator can make that zsh, which
/// can. Without a clear answer, none is handled, and jdix ends as without this module.
fn not_ignored() -> Vec<i32> {
    const ASK: &str = "for s in INT TERM HUP; do trap \"echo $s\" $s; kill -$s $$; done";
    let answer = Command::new("/bin/bash")
        .env_clear()
        .args(["-c", ASK])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Some(answer) = answer.ok().filter(|output| output.status.success()) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&answer.stdout)
        .lines()
        .filter_map(|name| match name {
            "INT" => Some(SIGINT),
            "TERM" => Some(SIGTERM),
            "HUP" => Some(SIGHUP),
            _ => None,
        })
        .collect()
}

fn watch(mut signals: Signals) {
    for signal in signals.forever() {
        let end = move || {
            jdix_nix_build::stop_builds(LIMIT);
            let _ = emulate_default_handler(signal);
        };
        // The second one doesn't wait for the builds, but still kills their builders.
        if ENDING.swap(true, Ordering::Relaxed) || thread::Builder::new().spawn(end).is_err() {
            jdix_nix_build::stop_builds(Duration::ZERO);
            let _ = emulate_default_handler(signal);
        }
    }
}

/// Wait for the end if a signal is about to end jdix, so that nobody gets to see the
/// error of a build that was stopped, or an exit status for it.
pub fn wait_if_ending() {
    while ENDING.load(Ordering::Relaxed) {
        thread::park();
    }
}
