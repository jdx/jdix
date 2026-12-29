//! Keep the prefixes a program uses safe from `store gc` after jdix execs
//! it. The program could close a lock it inherited, so a detached helper
//! takes its own shared locks on the same prefixes and holds them until the
//! process jdix became exits. The program gets no extra descriptors.
use super::store;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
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
    if held.is_empty() {
        return;
    }
    if start(&held).is_err() {
        super::warn(
            "could not keep the prefixes this program uses locked; garbage collection may remove them while it runs",
        );
    }
}

fn start(held: &[PathBuf]) -> std::io::Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg(ARG)
        .arg("spawn")
        .arg(std::process::id().to_string())
        .args(held)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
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
/// and exits once `<pid>` has.
pub fn main(args: &[OsString]) -> ExitCode {
    let (Some(stage), Some(pid)) = (args.first(), args.get(1)) else {
        return ExitCode::FAILURE;
    };
    let Some(pid) = pid
        .to_str()
        .and_then(|p| p.parse().ok())
        .and_then(rustix::process::Pid::from_raw)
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

fn hold(pid: rustix::process::Pid, prefixes: &[OsString]) -> std::io::Result<()> {
    let prefixes: Vec<PathBuf> = prefixes.iter().map(PathBuf::from).collect();
    store::hold_prefixes(&prefixes)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"ready\n")?;
    stdout.flush()?;
    drop(stdout);
    // A reused pid only keeps the prefixes a little longer.
    while !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    ) {
        std::thread::sleep(Duration::from_secs(1));
    }
    // Refresh last-used timestamps on exit so a long-running shell or command
    // still gets a full grace window before routine automatic GC reclaims it.
    store::touch_prefixes(&prefixes);
    Ok(())
}
