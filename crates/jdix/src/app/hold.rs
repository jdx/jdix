//! Keep the prefixes a program uses safe from `store gc` after jdix execs
//! it. The program could close a lock it inherited, so a detached helper
//! takes its own shared locks on the same prefixes and holds them until the
//! process jdix became exits, and what [left] finds that it left running. The program
//! gets no extra descriptors.
mod left;
use super::store;
#[cfg(target_os = "macos")]
use nix::{
    errno::Errno,
    sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
};
use rustix::process::Pid;
#[cfg(target_os = "linux")]
use rustix::{
    event::{PollFd, PollFlags, poll},
    process::PidfdFlags,
};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

/// The hidden first argument that runs the helper.
pub const ARG: &str = "__jdix-hold-prefixes";

/// Start the helper for this process's prefixes, if it holds any, and wait
/// until it holds them. Best effort: if no helper starts, the program
/// still runs, without that protection, after a warning.
pub fn before_exec() {
    #[cfg(target_os = "macos")]
    super::interrupt::wait_if_ending();
    let held = store::held_prefixes();
    if !held.is_empty() && start(&held).is_err() {
        super::warn(
            "could not keep the prefixes this program uses locked; garbage collection may remove them while it runs",
        );
    }
    // The signal can have come while the helper started, and the program would not get it.
    #[cfg(target_os = "macos")]
    super::interrupt::wait_if_ending();
}

fn start(held: &[PathBuf]) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let command = || {
        let mut command = Command::new(&exe);
        command
            .arg(ARG)
            .arg("spawn")
            .arg(std::process::id().to_string())
            .args(held)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    };
    // Someone may wait for the end of a pipe that jdix inherited, so the helper must not
    // have it open.
    let mut closed = command();
    agent_bridle_fdguard::deny_inherited_fds(&mut closed);
    // Linux before 5.11 can't close them this way. The protection matters more.
    let mut child = closed.spawn().or_else(|_| command().spawn())?;
    let mut line = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout).read_line(&mut line)?;
    }
    child.wait()?;
    if line == "ready\n" {
        Ok(())
    } else {
        Err(std::io::Error::other("the prefix helper did not start"))
    }
}

/// `jdix __jdix-hold-prefixes spawn|hold <pid> <prefix>...`. `spawn`
/// starts `hold` in its own process group and exits at once, so the helper
/// is never the program's child. `hold` locks the prefixes, says `ready`,
/// and exits once `<pid>` and what it left running have.
pub fn main(args: &[OsString]) -> ExitCode {
    let (Some(stage), Some(pid)) = (args.first(), args.get(1)) else {
        return ExitCode::FAILURE;
    };
    let Some(pid) = pid
        .to_str()
        .and_then(|p| p.parse().ok())
        .and_then(Pid::from_raw)
    else {
        return ExitCode::FAILURE;
    };
    let result = match stage.to_str() {
        Some("spawn") => std::env::current_exe().and_then(|exe| {
            Command::new(exe)
                .arg(ARG)
                .arg("hold")
                .args(&args[1..])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .map(drop)
        }),
        Some("hold") => hold(pid, &args[2..]),
        _ => return ExitCode::FAILURE,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn hold(pid: Pid, prefixes: &[OsString]) -> std::io::Result<()> {
    let prefixes: Vec<PathBuf> = prefixes.iter().map(PathBuf::from).collect();
    store::hold_prefixes(&prefixes)?;
    // Don't keep the file system of the current directory busy. The prefixes are absolute.
    std::env::set_current_dir("/")?;
    // Opened while jdix still waits, so the pid can't be another process's yet.
    let exit = Exit::of(pid);
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"ready\n")?;
    stdout.flush()?;
    drop(stdout);
    exit.wait();
    left::wait(&prefixes);
    // Refresh last-used timestamps on exit so a long-running shell or command
    // still gets a full grace window before routine automatic GC reclaims it.
    store::touch_prefixes(&prefixes);
    Ok(())
}

/// The end of a process that is not a child of this one. A signal can still be sent to
/// one that has ended until its parent waits for it, which some never do.
struct Exit {
    pid: Pid,
    /// None if the system can't report the end.
    #[cfg(target_os = "linux")]
    process: Option<OwnedFd>,
    #[cfg(target_os = "macos")]
    process: Option<Kqueue>,
}

impl Exit {
    #[cfg(target_os = "linux")]
    fn of(pid: Pid) -> Self {
        let process = rustix::process::pidfd_open(pid, PidfdFlags::empty()).ok();
        Self { pid, process }
    }

    #[cfg(target_os = "macos")]
    fn of(pid: Pid) -> Self {
        let watch = || {
            let queue = Kqueue::new()?;
            let exit = KEvent::new(
                usize::try_from(pid.as_raw_nonzero().get()).map_err(|_| Errno::ESRCH)?,
                EventFilter::EVFILT_PROC,
                EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
                FilterFlag::NOTE_EXIT,
                0,
                0,
            );
            queue.kevent(&[exit], &mut [], None)?;
            Ok::<_, Errno>(queue)
        };
        let process = watch().ok();
        Self { pid, process }
    }

    fn wait(self) {
        if self.process.as_ref().is_some_and(reported) {
            return;
        }
        // A reused pid only keeps the prefixes a little longer.
        while !matches!(
            rustix::process::test_kill_process(self.pid),
            Err(rustix::io::Errno::SRCH)
        ) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Wait until the process has ended. False if that fails.
#[cfg(target_os = "linux")]
fn reported(process: &OwnedFd) -> bool {
    loop {
        match poll(&mut [PollFd::new(process, PollFlags::IN)], None) {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.is_ok_and(|ready| ready > 0),
        }
    }
}

/// Wait until the process has ended. False if that fails.
#[cfg(target_os = "macos")]
fn reported(process: &Kqueue) -> bool {
    let mut events = [KEvent::new(
        0,
        EventFilter::EVFILT_PROC,
        EvFlags::empty(),
        FilterFlag::empty(),
        0,
        0,
    )];
    loop {
        match process.kevent(&[], &mut events, None) {
            Err(Errno::EINTR) => {}
            result => return result.is_ok_and(|ready| ready > 0),
        }
    }
}
