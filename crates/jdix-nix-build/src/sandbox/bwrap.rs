//! Bubblewrap isolation for Linux builds.

#[cfg(target_os = "linux")]
use super::Workspace;
#[cfg(target_os = "linux")]
mod devices;
#[cfg(target_os = "linux")]
pub(crate) mod files;
#[cfg(target_os = "linux")]
mod filter;
#[cfg(target_os = "linux")]
pub(crate) mod network;
#[cfg(target_os = "linux")]
mod nodes;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
mod umask;
#[cfg(target_os = "linux")]
mod view;
#[cfg(target_os = "linux")]
mod watch;
use super::{SandboxCheck, SandboxError, SandboxHint, diagnostic, launch_failure};
use crate::{BuildError, BuildPlan, StorePlan};
use jdix_core::host_program::{self, BUBBLEWRAP, HostProgram};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub(crate) use umask::start_build;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use umask::{hide_shells, own_umask};

pub(super) const NAME: &str = "Bubblewrap";

/// Which Bubblewrap to start. It never comes from `PATH`.
pub(super) fn launcher_path() -> &'static str {
    BUBBLEWRAP.path()
}

/// What to do if it can't be started.
pub(super) fn launch_advice() -> String {
    let nixos = host_program::is_nixos().then(|| match launcher_path() {
        _ if BUBBLEWRAP.is_missing() => OnNixos::Missing,
        path if path.starts_with(host_program::NIXOS_PROGRAMS) => OnNixos::Used,
        _ => OnNixos::Hidden,
    });
    advice(BUBBLEWRAP.refusal(), nixos)
}

/// Which Bubblewrap there is on NixOS, unless it is refused.
#[derive(Clone, Copy)]
enum OnNixos {
    Missing,
    /// That of the system. It is there, so installing it is no advice.
    Used,
    /// Something is at the usual path, maybe a link to nothing.
    Hidden,
}

fn advice(refusal: Option<String>, nixos: Option<OnNixos>) -> String {
    match (refusal, nixos) {
        (Some(refusal), _) => format!(" ({refusal})"),
        (None, Some(OnNixos::Used)) => String::new(),
        (None, Some(OnNixos::Hidden)) => {
            " (the Bubblewrap of NixOS is only used if nothing is at this path)".to_owned()
        }
        (None, Some(OnNixos::Missing)) => " (to build locally on NixOS, add pkgs.bubblewrap to \
                          environment.systemPackages; one from nix shell or a user profile \
                          is not used)"
            .to_owned(),
        (None, None) => " (install Bubblewrap to build locally)".to_owned(),
    }
}

/// How to get Bubblewrap `since` or later.
pub(super) fn update_advice(since: &str) -> String {
    update_advice_for(launcher_path(), since)
}

fn update_advice_for(launcher: &str, since: &str) -> String {
    match launcher.starts_with(host_program::NIXOS_PROGRAMS) {
        true => format!("Update NixOS to a release with Bubblewrap {since} or later"),
        false => format!("Install Bubblewrap {since} or later as {launcher}"),
    }
}

/// Where a host may keep a shell. A minimal container can have only one of
/// these. Each knows all that the scripts here use.
///
/// With a socket as its input, which a development shell or an app can inherit,
/// `bash -c` first runs the user's `~/.bashrc`, and does so outside the
/// sandbox. Bash doesn't if it is called `sh`, but `nsenter`, `setsid` and
/// Bubblewrap can't start it under another name than its own. `--norc` works
/// everywhere.
#[cfg(target_os = "linux")]
const SHELLS: [Shell; 4] = [
    &["/bin/sh"],
    &["/usr/bin/sh"],
    &["/bin/bash", "--norc"],
    &["/usr/bin/bash", "--norc"],
];

/// The path of a shell and the options to start it with.
#[cfg(target_os = "linux")]
type Shell = &'static [&'static str];

/// The host's shell, for scripts that run between jdix and Bubblewrap. A host
/// without one still builds.
#[cfg(target_os = "linux")]
fn shell() -> Option<Shell> {
    #[cfg(test)]
    if let Some(forced) = tests::FORCED_SHELL.get() {
        return forced;
    }
    first_shell(can_run)
}

/// Whether `path` is a file that this process may execute. An execute bit
/// alone can be meant for somebody else.
#[cfg(target_os = "linux")]
fn can_run(path: &str) -> bool {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    Path::new(path).is_file() && accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
}

#[cfg(target_os = "linux")]
fn first_shell(runs: impl Fn(&str) -> bool) -> Option<Shell> {
    SHELLS.into_iter().find(|shell| runs(shell[0]))
}

/// Bubblewrap refuses more arguments than this. The sandboxed command counts,
/// and so does every argument read through `--args`.
const MAX_ARGUMENTS: usize = 9000;

/// Namespaces and mounts shared by every build and by [super::check_sandbox]. Like
/// Nix's sandbox, every build runs in a new user namespace as uid 1000 and
/// gid 100 with the host name `localhost`, so the check requests them too.
const ISOLATION: [&str; 16] = [
    "--die-with-parent",
    "--new-session",
    "--unshare-all",
    "--unshare-user",
    "--uid",
    "1000",
    "--gid",
    "100",
    "--hostname",
    "localhost",
    "--cap-drop",
    "ALL",
    "--dev",
    "/dev",
    "--proc",
    "/proc",
];

impl SandboxHint {
    /// The hint for a setup failure: its own message first, then the host.
    fn for_failure(message: &str) -> Self {
        if message.contains("Can't set hostname") {
            Self::Hostname
        } else {
            Self::detect(message)
        }
    }

    fn detect(stderr: &str) -> Self {
        Self::classify(
            stderr,
            |path| Path::new(path).exists(),
            |path| fs::read_to_string(path).ok(),
        )
    }

    /// Classify a setup failure from Bubblewrap's message, this process's
    /// AppArmor label, sysctls and container markers.
    fn classify(
        stderr: &str,
        exists: impl Fn(&str) -> bool,
        read: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let sysctl = |path| read(path).map(|value| value.trim().to_owned());
        // AppArmor labels a process that runs in a user namespace it
        // restricted, including every process inside a Bubblewrap sandbox on
        // Ubuntu: "unprivileged_userns (enforce)" or
        // "bwrap//&unpriv_bwrap (enforce)". Match those profile names, not a
        // substring, so another profile with a similar name isn't taken for
        // them. Profile names may contain spaces, so drop only the final
        // " (mode)".
        let nested = sysctl("/proc/self/attr/apparmor/current").is_some_and(|label| {
            let stack = match label.strip_suffix(')') {
                Some(rest) => rest
                    .rsplit_once(" (")
                    .map_or(label.as_str(), |(stack, _)| stack),
                None => label.as_str(),
            };
            stack
                .split("//&")
                .any(|profile| matches!(profile, "unprivileged_userns" | "unpriv_bwrap"))
        });
        // Bubblewrap reports ENOSPC from clone(2) this way: one of the
        // namespace limits it needs (user, mount, pid, net, ipc, uts or
        // cgroup) is zero or used up here, the nesting depth is reached, or a
        // parent sandbox (bwrap --disable-userns, a nested container) allows
        // no more.
        let exhausted = stderr.contains("max_*_namespaces exceeded");
        // A disabled namespace sysctl blocks Bubblewrap whatever the container
        // allows, so it takes precedence over container markers.
        if exhausted
            || sysctl("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
            || sysctl("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
        {
            Self::UserNamespacesDisabled
        } else if exists("/.dockerenv") {
            Self::Docker
        } else if exists("/run/.containerenv") {
            Self::Container
        } else if nested {
            Self::Nested
        } else if sysctl("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref()
            == Some("1")
        {
            Self::AppArmor
        } else {
            Self::Unknown
        }
    }
}

/// Bubblewrap exits with status 1 for its own failures, including a failed
/// `execvp` of the command after setup. Any other status comes from the
/// command itself, for example 127 from a dynamic loader.
fn setup_failure(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(1) || stderr.contains("bwrap: execvp ") {
        return None;
    }
    Some(diagnostic(stderr, "bwrap exited with status 1"))
}

pub(super) fn probe() -> Result<SandboxCheck, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        devices::check_present()?;
        nodes::check_files()?;
    }
    let (check, _filter) = probe_by(run_probe);
    #[cfg(target_os = "linux")]
    filter::choose(_filter);
    // What refuses a build besides a failure of this probe.
    #[cfg(target_os = "linux")]
    if matches!(check, Ok(SandboxCheck::Verified)) {
        settings::check()?;
        devices::check_host()?;
    }
    check
}

/// Probe with `run`, which gets whether to mount the system directories, a
/// program, and whether to add the filter for system calls. Also returns
/// whether that filter works here, or None if these runs can't tell.
///
/// A filter never makes a host fail the check: whatever fails with it is tried
/// without. It only counts as not working if Bubblewrap then says so itself in
/// one more run. Any other failure is no answer: the filter takes a descriptor
/// more, which may be what is missing at the moment.
fn probe_by(
    run: impl Fn(bool, &str, bool) -> io::Result<std::process::Output>,
) -> (Result<SandboxCheck, SandboxError>, Option<bool>) {
    let host_true = ["/usr/bin/true", "/bin/true", host_program::TRUE.path()]
        .into_iter()
        .find(|path| Path::new(path).is_file());
    // Bubblewrap's message names the call that the kernel refused.
    let answer = |output: io::Result<std::process::Output>, works: &dyn Fn(&_) -> bool| {
        let output = output.ok()?;
        let refused = || String::from_utf8_lossy(&output.stderr).contains("PR_SET_SECCOMP");
        if works(&output) {
            Some(true)
        } else {
            refused().then_some(false)
        }
    };
    if let Some(program) = host_true {
        let succeeds = |output: &std::process::Output| output.status.success();
        let runs = |filter| run(true, program, filter);
        if runs(true).is_ok_and(|output| succeeds(&output)) {
            return (Ok(SandboxCheck::Verified), Some(true));
        }
        if runs(false).is_ok_and(|output| succeeds(&output)) {
            return (Ok(SandboxCheck::Verified), answer(runs(true), &succeeds));
        }
    }
    // Nothing is mounted at this path, so a working sandbox reaches a failed
    // `execvp`. Only a failure before that point refuses a build.
    let run = |filter| run(false, "/usr/bin/true", filter);
    let reached = |output: &std::process::Output| {
        String::from_utf8_lossy(&output.stderr).contains("bwrap: execvp ")
    };
    if run(true).is_ok_and(|output| reached(&output)) {
        return (Ok(SandboxCheck::Unverified), Some(true));
    }
    let output = run(false);
    let filter = match &output {
        Ok(output) if reached(output) => answer(run(true), &reached),
        _ => None,
    };
    let check = match output {
        Err(error) => launch_failure(error),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            match setup_failure(output.status.code(), &stderr) {
                Some(message) => Err(SandboxError::Setup {
                    hint: SandboxHint::for_failure(&message),
                    message,
                }),
                None => Ok(SandboxCheck::Unverified),
            }
        }
    };
    (check, filter)
}

/// Options that older Bubblewrap releases lack, with the release that added
/// each. Every other option mise-pkg passes is in Bubblewrap 0.4.0, older
/// than any release a supported distribution ships.
const NEWER_OPTIONS: [(&str, &str); 7] = [
    ("--clearenv", "0.5.0"),
    ("--perms", "0.5.0"),
    ("--size", "0.7.0"),
    ("--disable-userns", "0.8.0"),
    ("--ro-bind-fd", "0.10.0"),
    ("--overlay-src", "0.11.0"),
    ("--tmp-overlay", "0.11.0"),
];

/// The file that [launcher_path] names: device, inode, size, and the times of
/// its last modification and of its last change. All files in a Nix store have
/// the same modification time.
type Identity = (u64, u64, u64, [i64; 2], [i64; 2]);

/// A launcher output, kept for as long as [launcher_path] is the same file. A
/// run that gave none says nothing about that file, so it is not kept: on a
/// busy host the next one can succeed.
type Cached = Mutex<Option<(Identity, String)>>;

/// How long a run of Bubblewrap for its help or version may take.
const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// What one run of the host's Bubblewrap gave.
enum Probe {
    /// Its standard output, or None if it could not run or took longer
    /// than a few seconds.
    Ran(Option<String>),
    /// [launcher_path] was replaced while it ran, so the output may be either
    /// file's: none is kept, and the caller should probe again.
    Replaced,
}

/// Run Bubblewrap at `path` with `arg`, with the identity of the file it ran.
/// None if there is no such file. The output is reused until the file is
/// replaced, so upgrading Bubblewrap needs no restart. The launch closes
/// inherited descriptors, as every sandbox launch does. An output that is not
/// `complete` counts as none.
fn launcher_output(
    path: &Path,
    arg: &str,
    complete: fn(&str) -> bool,
    cell: &Cached,
    limit: Duration,
) -> Option<(Identity, Probe)> {
    // Not locked during a run, so that sandboxes that start at the same time
    // don't wait for each other's.
    let cached = || cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let identity = launcher_identity(path)?;
    if let Some((seen, output)) = cached().as_ref()
        && *seen == identity
    {
        return Some((identity, Probe::Ran(Some(output.clone()))));
    }
    let mut command = Command::new(path);
    command
        .arg(arg)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    let output = bounded_output(command, limit).filter(|output| complete(output));
    let after = launcher_identity(path)?;
    if after != identity {
        return Some((after, Probe::Replaced));
    }
    if let Some(output) = &output {
        *cached() = Some((identity, output.clone()));
    }
    Some((identity, Probe::Ran(output)))
}

/// The identity of the launcher at `path`, or None if it is missing.
fn launcher_identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some((
        meta.dev(),
        meta.ino(),
        meta.size(),
        [meta.mtime(), meta.mtime_nsec()],
        [meta.ctime(), meta.ctime_nsec()],
    ))
}

/// The standard output of `command` if it exits successfully before
/// `limit`; otherwise it is killed and this is None. A thread reads the
/// output while the command runs, so help text longer than a pipe's buffer
/// never blocks it. At most 1 MiB is kept.
fn bounded_output(mut command: Command, limit: Duration) -> Option<String> {
    use std::io::Read;
    let mut child = command.stdout(Stdio::piped()).spawn().ok()?;
    let deadline = Instant::now() + limit;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    // If a process the command started keeps the pipe open past the
    // deadline, this thread stays blocked until it closes; nothing waits
    // for it.
    let reader = std::thread::Builder::new().spawn(move || {
        let mut text = Vec::new();
        let read = (&mut stdout).take(1 << 20).read_to_end(&mut text);
        // Drain the rest so the writer never blocks on a full pipe.
        let _ = io::copy(&mut stdout, &mut io::sink());
        let _ = sender.send(read.map(|_| text));
    });
    if reader.is_err() {
        // No thread to read with: give up on the probe, as for a timeout.
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let text = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) if text.is_ok() => break status,
            Ok(None) if text.is_ok() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let text = String::from_utf8(text.ok()?.ok()?).ok()?;
    status.success().then_some(text)
}

/// What the host's Bubblewrap can do. Each sandbox command asks once and
/// makes all its choices from the answer, so they agree with each other, and a
/// Bubblewrap that hangs costs [PROBE_LIMIT] once.
struct Launcher {
    /// The output of `bwrap --help` and the file it is from, or None if
    /// Bubblewrap is missing or gave no answer.
    help: Option<(Identity, String)>,
}

impl Launcher {
    fn ask() -> Self {
        static HELP: Cached = Mutex::new(None);
        Self::ask_at(Path::new(launcher_path()), &HELP, PROBE_LIMIT)
    }

    fn ask_at(path: &Path, cell: &Cached, limit: Duration) -> Self {
        // It may be replaced while it runs. If it keeps changing, there is no
        // answer.
        for _ in 0..3 {
            match launcher_output(path, "--help", is_complete, cell, limit) {
                Some((_, Probe::Replaced)) => continue,
                Some((identity, Probe::Ran(Some(help)))) => {
                    return Self {
                        help: Some((identity, help)),
                    };
                }
                _ => break,
            }
        }
        Self { help: None }
    }

    /// Whether it has `option`. None if it gave no answer.
    fn has(&self, option: &str) -> Option<bool> {
        self.help.as_ref().map(|(_, help)| lists(help, option))
    }
}

/// Whether `help` is all of what `bwrap --help` prints. Every sandbox passes
/// `--cap-drop`, so each release that can be used lists it. It is near the
/// end, after everything but `--perms`, `--size` and `--chmod`.
fn is_complete(help: &str) -> bool {
    help.ends_with('\n') && lists(help, "--cap-drop")
}

/// Whether `help`, the output of `bwrap --help`, lists `option`.
fn lists(help: &str, option: &str) -> bool {
    help.lines()
        .any(|line| line.split_whitespace().next() == Some(option))
}

/// Refuse a command that passes an option the host's Bubblewrap lacks,
/// naming the release that added it, rather than let Bubblewrap fail with
/// "Unknown option". `hidden` names options passed outside the command line,
/// through `--args`. Options are read from `bwrap --help`, which also lists
/// those a distribution backported. If Bubblewrap gave no answer, launching
/// the command reports what happens.
fn require_options(
    launcher: &Launcher,
    command: &Command,
    hidden: &[&str],
) -> Result<(), SandboxError> {
    static VERSION: Cached = Mutex::new(None);
    let Some((identity, help)) = &launcher.help else {
        return Ok(());
    };
    let Some((option, since)) = missing_option(command, hidden, help) else {
        return Ok(());
    };
    // Name only the version of the file whose help lacked the option. If
    // Bubblewrap was replaced since, the launch reports what happens.
    match launcher_output(
        Path::new(launcher_path()),
        "--version",
        |_| true,
        &VERSION,
        PROBE_LIMIT,
    ) {
        Some((seen, Probe::Ran(version))) if seen == *identity => Err(SandboxError::Outdated {
            version: version
                .map(|version| version.trim().to_owned())
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "an unknown version".to_owned()),
            option,
            since,
        }),
        _ => Ok(()),
    }
}

/// How many arguments Bubblewrap counts for `command`, with `more` that it
/// reads through `--args` or that the caller adds later.
fn count_arguments(command: &Command, more: usize) -> usize {
    let mut args = command.get_args();
    if !BUBBLEWRAP.is(command.get_program()) {
        args.by_ref().find(|arg| BUBBLEWRAP.is(arg));
    }
    args.count() + more
}

/// Refuse a command with more than [MAX_ARGUMENTS] before it starts.
fn check_arguments(count: usize, paths: usize) -> Result<(), BuildError> {
    if count > MAX_ARGUMENTS {
        return Err(BuildError::Unsupported(format!(
            "a sandbox with {paths} store paths that takes {count} Bubblewrap arguments, \
             more than its limit of {MAX_ARGUMENTS}"
        )));
    }
    Ok(())
}

/// Room for all options of [StorePlan::relocated_dev_command] that don't depend on the
/// shell. Far fewer are in use.
#[cfg(target_os = "linux")]
const DEV_ARGUMENTS: usize = 500;

/// Whether a shell can have `options` mounts, files and variables, with three arguments
/// for each. `Unsupported` if not, for a caller that has a way with fewer mounts.
#[cfg(target_os = "linux")]
pub(crate) fn check_dev_options(options: usize) -> io::Result<()> {
    if options * 3 + DEV_ARGUMENTS > MAX_ARGUMENTS {
        let many = format!(
            "a sandbox with {options} mounts, files and variables can take more than \
             Bubblewrap's limit of {MAX_ARGUMENTS} arguments"
        );
        return Err(io::Error::new(io::ErrorKind::Unsupported, many));
    }
    Ok(())
}

/// How many operands a Bubblewrap option takes, from bwrap(1) in
/// Bubblewrap 0.11, or None for an option it doesn't have.
fn operands(option: &str) -> Option<usize> {
    Some(match option {
        "--overlay" => 3,
        "--setenv" | "--bind" | "--bind-try" | "--dev-bind" | "--dev-bind-try" | "--ro-bind"
        | "--ro-bind-try" | "--bind-fd" | "--ro-bind-fd" | "--file" | "--bind-data"
        | "--ro-bind-data" | "--symlink" | "--chmod" => 2,
        "--args" | "--argv0" | "--userns" | "--userns2" | "--pidns" | "--uid" | "--gid"
        | "--hostname" | "--chdir" | "--unsetenv" | "--lock-file" | "--sync-fd"
        | "--remount-ro" | "--overlay-src" | "--tmp-overlay" | "--ro-overlay" | "--exec-label"
        | "--file-label" | "--proc" | "--dev" | "--tmpfs" | "--mqueue" | "--dir" | "--seccomp"
        | "--add-seccomp-fd" | "--block-fd" | "--userns-block-fd" | "--info-fd"
        | "--json-status-fd" | "--cap-add" | "--cap-drop" | "--perms" | "--size" => 1,
        "--unshare-all"
        | "--share-net"
        | "--unshare-user"
        | "--unshare-user-try"
        | "--unshare-ipc"
        | "--unshare-pid"
        | "--unshare-net"
        | "--unshare-uts"
        | "--unshare-cgroup"
        | "--unshare-cgroup-try"
        | "--disable-userns"
        | "--assert-userns-disabled"
        | "--clearenv"
        | "--new-session"
        | "--die-with-parent"
        | "--as-pid-1"
        | "--level-prefix" => 0,
        _ => return None,
    })
}

/// The first of [NEWER_OPTIONS] among the Bubblewrap options of `command`,
/// or in `hidden`, that `help` does not list. A command such as
/// `prlimit … -- bwrap …` starts Bubblewrap through another program; its
/// arguments start after [launcher_path]. Each option's operands are skipped, so
/// `--setenv FLAG --size` passes no `--size`. Options end at `--` or the
/// sandboxed command, or at an option Bubblewrap doesn't have, whose operands
/// can't be told apart; Bubblewrap then reports that option itself.
fn missing_option(
    command: &Command,
    hidden: &[&str],
    help: &str,
) -> Option<(&'static str, &'static str)> {
    let mut args = command.get_args();
    if !BUBBLEWRAP.is(command.get_program()) {
        args.by_ref().find(|arg| BUBBLEWRAP.is(arg))?;
    }
    let mut options = hidden.to_vec();
    while let Some(option) = args.next().and_then(OsStr::to_str) {
        let Some(count) = operands(option) else {
            break;
        };
        options.push(option);
        args.by_ref().take(count).for_each(drop);
    }
    options
        .into_iter()
        .filter_map(|arg| NEWER_OPTIONS.iter().find(|(option, _)| *option == arg))
        .find(|(option, _)| !lists(help, option))
        .copied()
}

/// util-linux's program that sets a personality.
#[cfg(target_os = "linux")]
const SETARCH: HostProgram =
    HostProgram::new("/usr/bin/setarch", "/run/current-system/sw/bin/setarch");

/// The path of [SETARCH], for tests elsewhere.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn setarch() -> &'static str {
    SETARCH.path()
}

/// Whether a command from [linux32] can run here.
#[cfg(target_os = "linux")]
pub(crate) fn check_linux32() -> Result<(), BuildError> {
    let setarch = SETARCH.path();
    if !Path::new(setarch).exists() {
        return Err(BuildError::Unsupported(format!(
            "system {} without {setarch} (install util-linux to build it){}",
            crate::derivation::LINUX32,
            host_program::refusals(&[SETARCH])
        )));
    }
    Ok(())
}

/// `program` with the 32-bit personality, under which the kernel reports an
/// i686 machine. [SETARCH] sets it and then executes `program` in the same
/// process, so its descriptors, process group and parent stay as set here.
#[cfg(target_os = "linux")]
pub(crate) fn linux32(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(SETARCH.path());
    command.arg("i686").arg(program);
    command
}

fn sandbox_command() -> Command {
    guarded_sandbox(Command::new(launcher_path()))
}

/// The first descriptor for files and library mounts. Lower ones have fixed
/// uses: 3 and 4 in shells and Go vendoring, and the others in [watch] and
/// [view], whose shells can only close descriptors of one digit.
#[cfg(target_os = "linux")]
const FREE_FD: i32 = 10;

/// How a sandbox gets its closure.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Closure {
    /// Bubblewrap mounts every object itself.
    Direct,
    /// The sandbox starts inside a [view::View].
    View,
    /// The same, with the view's network.
    Networked,
}

/// What a development shell gets besides its inputs and the project.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Default)]
pub(crate) struct ShellData<'a> {
    /// The contents of `/mise-shell-hook`, without the last NUL.
    pub(crate) hook: Option<&'a [u8]>,
    /// Where Bubblewrap writes about its processes, for [files::Setup].
    pub(crate) info: Option<&'a fs::File>,
    /// What `/build` holds instead of the files that the derivation declares.
    pub(crate) files: Option<&'a files::Files>,
}

/// A complete command before its descriptors are attached.
#[cfg(target_os = "linux")]
struct Launch {
    command: Command,
    mappings: Vec<command_fds::FdMapping>,
    /// Arguments that are not in `command`, as for [count_arguments].
    more: usize,
    /// Options passed through `--args`, as for [require_options].
    hidden: &'static [&'static str],
}

/// Builds with at least this many store paths start faster in a view.
/// Bubblewrap reads all mounts again after each one it makes, so its time
/// grows with the square of their number.
#[cfg(target_os = "linux")]
const VIEW_PATHS: usize = 250;

/// The only place that decides how a sandbox gets its closure: through a view
/// of `objects` in `directory` if Bubblewrap doesn't take the usual command,
/// or if that is a faster way to the same mounts. `build` makes the whole
/// command for either way. A host that can't make a view, or has a low limit
/// on namespaces, still gets every sandbox that Bubblewrap can start directly.
#[cfg(target_os = "linux")]
fn launch(
    launcher: &Launcher,
    directory: Option<&Path>,
    objects: &[(&str, &Path)],
    build: impl Fn(Closure) -> Result<Launch, BuildError>,
) -> Result<Command, BuildError> {
    let count = |launch: &Launch| count_arguments(&launch.command, launch.more);
    let through_view = || -> Result<Launch, BuildError> {
        let mut launch = build(Closure::View)?;
        check_arguments(count(&launch), objects.len())?;
        require_options(launcher, &launch.command, launch.hidden)?;
        let view = view::View::new(directory, objects)?;
        launch.mappings.extend(view.mappings());
        Ok(launch)
    };
    // Without a directory of its own, a view shows `/nix/store` as one more
    // mount than Bubblewrap makes.
    let faster = directory.is_some()
        && objects.len() >= VIEW_PATHS
        && view::namespaces_to_spare(|path| fs::read_to_string(path).ok());
    #[cfg(test)]
    let faster = tests::FORCED.get().unwrap_or(faster);
    let direct = build(Closure::Direct)?;
    let launch = if count(&direct) > MAX_ARGUMENTS {
        through_view()?
    } else if faster && let Ok(launch) = through_view() {
        launch
    } else {
        require_options(launcher, &direct.command, direct.hidden)?;
        direct
    };
    watched(
        launcher,
        launch.command,
        launch.mappings,
        launch.more,
        directory.is_some(),
    )
}

/// The last step for every sandbox that runs a program of a package.
#[cfg(target_os = "linux")]
fn watched(
    launcher: &Launcher,
    sandbox: Command,
    mut mappings: Vec<command_fds::FdMapping>,
    more: usize,
    build: bool,
) -> Result<Command, BuildError> {
    settings::check()?;
    let sandbox = devices::protect(sandbox, &mut mappings)?;
    Ok(watch::watched(launcher, sandbox, mappings, more, build)?)
}

/// What `prepare` makes with the filter of system calls, or without it if the
/// host has none. The filter's own arguments can also be too many for a closure
/// that just fits. `prepare` may run twice, so it starts nothing.
#[cfg(target_os = "linux")]
fn with_filter_if_possible<T>(
    prepare: impl Fn(bool) -> Result<T, BuildError>,
) -> Result<T, BuildError> {
    match filter::chosen().then(|| prepare(true)) {
        Some(Ok(prepared)) => Ok(prepared),
        _ => prepare(false),
    }
}

/// Bubblewrap started through `program`, which ends with [launcher_path].
#[cfg(target_os = "linux")]
fn closure_sandbox(closure: Closure, program: &[&str]) -> Command {
    match closure {
        Closure::Direct => {
            let mut command = Command::new(program[0]);
            command.args(&program[1..]);
            guarded_sandbox(command)
        }
        Closure::View | Closure::Networked => {
            let networked = closure == Closure::Networked;
            let mut sandbox = guarded_sandbox(view::View::command(program, networked));
            sandbox.arg("--clearenv");
            if networked {
                // Takes back that part of --unshare-all.
                sandbox.arg("--share-net");
            }
            sandbox
        }
    }
}

/// Bind the objects of a view without a directory of its own. The caller
/// makes `/nix/store` read-only after adding the last mount.
#[cfg(target_os = "linux")]
fn bind_view(sandbox: &mut Command) {
    sandbox.args(["--bind", view::SCRATCH, "/nix/store"]);
}

fn guarded_sandbox(mut command: Command) -> Command {
    command.env_clear().args(ISOLATION);
    #[cfg(target_os = "linux")]
    command.args(settings::options()).args(nodes::options());
    // Mark ambient descriptors before adding any explicit mount mappings.
    #[cfg(target_os = "linux")]
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    command
}

/// Give `path`, which the sandbox made, the mode it has in Nix's sandbox. A
/// builder can copy these modes into its output, as an initrd does with
/// `/nix`. Bubblewrap before 0.5.0 can't, and then `path` keeps its own mode.
/// If Bubblewrap gave no answer, the option is passed: one that lacks it then
/// refuses to start, while leaving it out could change an output silently.
/// `path` must not be a mount of a host directory.
fn chmod(launcher: &Launcher, sandbox: &mut Command, mode: &str, path: &str) {
    if launcher.has("--chmod") != Some(false) {
        sandbox.args(["--chmod", mode, path]);
    }
}

/// Make the directories that hold `paths`. Bubblewrap would give those it
/// makes for a mount mode 0700, but these get 0755 as in Nix's sandbox. One
/// that exists stays as it is.
fn make_parents<'a>(sandbox: &mut Command, paths: impl IntoIterator<Item = &'a str>) {
    let parents: std::collections::BTreeSet<_> = paths
        .into_iter()
        .flat_map(|path| Path::new(path).ancestors().skip(1))
        .filter(|parent| parent.parent().is_some())
        .collect();
    for parent in parents {
        sandbox.arg("--dir").arg(parent);
    }
}

/// The last steps for a sandbox with `/etc`: modes, and a read-only root.
fn finish_root(launcher: &Launcher, sandbox: &mut Command) {
    chmod(launcher, sandbox, "0555", "/etc");
    chmod(launcher, sandbox, "0750", "/");
    sandbox.args(["--remount-ro", "/"]);
}

fn run_probe(system: bool, program: &str, _filter: bool) -> io::Result<std::process::Output> {
    let mut command = sandbox_command();
    #[cfg(target_os = "linux")]
    if _filter {
        use command_fds::CommandFdExt;
        command.args(["--seccomp", &filter::FD.to_string()]);
        command
            .fd_mappings(vec![filter::mapping()?])
            .map_err(io::Error::other)?;
    }
    if system {
        for dir in ["/usr", "/bin", "/lib", "/lib64"] {
            command.args(["--ro-bind-try", dir, dir]);
        }
        // The programs of NixOS are links into its store.
        if Path::new(program).starts_with(host_program::NIXOS_PROGRAMS) {
            command
                .args(["--ro-bind", "/nix/store", "/nix/store", "--symlink"])
                .arg(fs::read_link(host_program::NIXOS_SYSTEM)?)
                .arg(host_program::NIXOS_SYSTEM);
        }
    }
    command
        .args(["--remount-ro", "/", "--", program])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
}

pub(super) fn isolate(plan: &BuildPlan, builder: &Command) -> Result<Command, BuildError> {
    let launcher = &Launcher::ask();
    let mut sandbox = sandbox_command();
    for path in &plan.inputs {
        if path.is_symlink() {
            sandbox.arg("--symlink").arg(path.read_link()?).arg(path);
        } else {
            sandbox.arg("--ro-bind").arg(path).arg(path);
        }
    }
    sandbox
        .arg("--bind")
        .arg(&plan.directory)
        .arg(&plan.directory)
        .args(["--remount-ro", "/", "--chdir"])
        .arg(plan.directory.join("work"));
    // Apply derivation variables only inside the sandbox. In particular,
    // loader settings must never reach the host's Bubblewrap executable.
    for (key, value) in builder.get_envs() {
        if let Some(value) = value {
            sandbox.arg("--setenv").arg(key).arg(value);
        }
    }
    sandbox
        .arg("--")
        .arg(builder.get_program())
        .args(builder.get_args());
    check_arguments(count_arguments(&sandbox, 0), plan.inputs.len())?;
    require_options(launcher, &sandbox, &[])?;
    #[cfg(target_os = "linux")]
    let sandbox = watched(launcher, sandbox, Vec::new(), 0, true)?;
    Ok(sandbox)
}

#[cfg(target_os = "linux")]
pub(crate) fn program_command(
    executable: &Path,
    objects: &[crate::LocalObject],
    args: &[impl AsRef<OsStr>],
) -> Result<Command, BuildError> {
    let named = objects
        .iter()
        .map(|object| {
            let name = crate::derivation::store::store_name(&object.store_path)?;
            Ok((name, object.path.as_path()))
        })
        .collect::<Result<Vec<_>, BuildError>>()?;
    launch(&Launcher::ask(), None, &named, |closure| {
        let mut sandbox = closure_sandbox(closure, &[launcher_path()]);
        sandbox.args([
            "--clearenv",
            "--remount-ro",
            "/proc",
            "--dir",
            "/nix",
            "--dir",
            "/nix/store",
            "--size",
            "67108864",
            "--tmpfs",
            "/tmp",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "TMPDIR",
            "/tmp",
        ]);
        match closure {
            Closure::Direct => mount_verified_objects(&mut sandbox, objects)?,
            Closure::View | Closure::Networked => {
                bind_view(&mut sandbox);
                sandbox.args(["--remount-ro", "/nix/store"]);
            }
        }
        sandbox
            .args(["--remount-ro", "/", "--chdir", "/tmp", "--"])
            .arg(executable)
            .args(args);
        Ok(Launch {
            command: sandbox,
            mappings: Vec::new(),
            more: 0,
            hidden: &[],
        })
    })
}

#[cfg(target_os = "linux")]
fn mount_verified_objects(
    sandbox: &mut Command,
    objects: &[crate::LocalObject],
) -> Result<(), BuildError> {
    for entry in objects {
        let meta = entry.path.symlink_metadata()?;
        if meta.is_symlink() {
            sandbox
                .arg("--symlink")
                .arg(fs::read_link(&entry.path)?)
                .arg(&entry.store_path);
            continue;
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err(BuildError::Invalid(format!(
                "expected a regular store object at {}",
                entry.path.display()
            )));
        }
        sandbox
            .arg("--ro-bind")
            .arg(&entry.path)
            .arg(&entry.store_path);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
const PRLIMIT: HostProgram =
    HostProgram::new("/usr/bin/prlimit", "/run/current-system/sw/bin/prlimit");

#[cfg(target_os = "linux")]
fn vendor_tmpfs_size(limit: u64) -> Result<u64, BuildError> {
    // Linux rounds size up to a page, and a zero size removes the limit.
    let page = rustix::param::page_size() as u64;
    if limit < page {
        return Err(BuildError::Invalid(format!(
            "Go vendor tmpfs requires at least one page ({page} bytes)"
        )));
    }
    Ok(limit - limit % page)
}

#[cfg(target_os = "linux")]
pub(crate) fn go_vendor_command(
    executable: &Path,
    objects: &[crate::LocalObject],
    inputs: (&Path, &Path),
    work: &Path,
    env: &crate::closure::GoVendorEnv<'_>,
    limits: crate::GoVendorLimits,
) -> Result<(Command, GoVendorMount), BuildError> {
    use command_fds::FdMapping;
    use std::os::unix::process::CommandExt;

    let (source, proxy) = inputs;
    let capacity = vendor_tmpfs_size(limits.work_bytes)?;
    let status = tempfile::NamedTempFile::new_in(work)?;
    let marker = Path::new("/output").join(status.path().file_name().unwrap());
    let (reader, release) = io::pipe()?;
    let launcher = &Launcher::ask();
    if let Some(refusal) = PRLIMIT.refusal() {
        return Err(BuildError::Unsupported(format!(
            "Go vendoring without prlimit ({refusal})"
        )));
    }
    let mut limited = Command::new(PRLIMIT.path());
    limited
        .arg(format!("--as={}", limits.address_space_bytes))
        .arg(format!("--cpu={}", limits.cpu_seconds))
        .arg(format!("--fsize={}", limits.file_bytes))
        .args(["--core=0", "--", launcher_path()]);
    let mut sandbox = guarded_sandbox(limited);
    sandbox.args([
        "--clearenv",
        "--disable-userns",
        "--remount-ro",
        "/proc",
        "--dir",
        "/nix",
        "--dir",
        "/nix/store",
        "--size",
        "536870912",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/tmp/home",
    ]);
    for (key, value) in [
        ("HOME", "/tmp/home"),
        ("TMPDIR", "/tmp"),
        ("GOPATH", "/tmp/gopath"),
        ("GOMODCACHE", "/tmp/modcache"),
        ("GOCACHE", "/tmp/gocache"),
        ("GOPROXY", "file:///proxy"),
        ("GOSUMDB", "off"),
        ("GOVCS", "*:off"),
        ("GOTOOLCHAIN", "local"),
        ("GOENV", "off"),
        ("GO111MODULE", "on"),
        ("GOWORK", "off"),
        ("GOOS", "linux"),
        ("GOARCH", env.arch),
        ("CGO_ENABLED", env.cgo),
        ("GOMAXPROCS", "2"),
    ] {
        sandbox.args(["--setenv", key, value]);
    }
    sandbox
        .args(["--setenv", "GOROOT"])
        .arg(env.root.join("share/go"))
        .args(["--setenv", "PATH"])
        .arg(env.root.join("bin"));
    mount_verified_objects(&mut sandbox, objects)?;
    sandbox
        .arg("--ro-bind")
        .arg(source)
        .arg("/project")
        .arg("--ro-bind")
        .arg(proxy)
        .arg("/proxy")
        .arg("--size")
        .arg(capacity.to_string())
        .args(["--tmpfs", "/output", "--dir"])
        .arg(&marker)
        .args(["--info-fd", "3", "--block-fd", "4"])
        .args(["--remount-ro", "/", "--chdir", "/project", "--"])
        .arg(executable)
        .args(["mod", "vendor", "-o", "/output/vendor"]);
    check_arguments(count_arguments(&sandbox, 0), objects.len())?;
    require_options(launcher, &sandbox, &[])?;
    let mut sandbox = watched(
        launcher,
        sandbox,
        vec![
            FdMapping {
                parent_fd: status.as_file().try_clone()?.into(),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: reader.into(),
                child_fd: 4,
            },
        ],
        0,
        true,
    )?;
    sandbox.process_group(0).stdin(Stdio::null());
    Ok((
        sandbox,
        GoVendorMount {
            status,
            release,
            limit: capacity,
        },
    ))
}

/// Pin the sandbox's output filesystem before letting Go run. A directory
/// descriptor keeps it readable even after the mount namespace disappears.
#[cfg(target_os = "linux")]
pub(crate) struct GoVendorMount {
    status: tempfile::NamedTempFile,
    release: io::PipeWriter,
    limit: u64,
}

#[cfg(target_os = "linux")]
impl GoVendorMount {
    pub(crate) fn try_open(&self) -> Result<Option<fs::File>, BuildError> {
        use std::os::unix::fs::FileExt;

        #[derive(serde::Deserialize)]
        struct Status {
            #[serde(rename = "child-pid")]
            pid: u32,
        }
        // Bubblewrap writes the PID before switching roots. Wait for the
        // unique marker created on the new tmpfs, under the same deadline.
        let mut buf = [0; 4096];
        let n = self.status.as_file().read_at(&mut buf, 0)?;
        let status: Status = match serde_json::from_slice(&buf[..n]) {
            Ok(status) => status,
            Err(e) if e.is_eof() && n < buf.len() => return Ok(None),
            Err(_) => return Err(BuildError::Invalid("invalid Bubblewrap status".into())),
        };
        let path = Path::new(&format!("/proc/{}/root", status.pid)).join("output");
        let marker = path.join(self.status.path().file_name().unwrap());
        if !marker.try_exists()? {
            return Ok(None);
        }
        let output = fs::File::open(path)?;
        let volume = rustix::fs::fstatfs(&output).map_err(io::Error::from)?;
        // Linux TMPFS_MAGIC. Zero blocks indicates an unlimited tmpfs.
        if volume.f_type != 0x0102_1994
            || volume.f_bsize <= 0
            || volume.f_blocks == 0
            || volume.f_blocks > self.limit / volume.f_bsize as u64
        {
            return Err(BuildError::Invalid(
                "invalid Go vendor tmpfs capacity".into(),
            ));
        }
        Ok(Some(output))
    }

    pub(crate) fn release(&mut self) -> io::Result<()> {
        use std::io::Write;
        self.release.write_all(&[1])
    }
}

#[cfg(target_os = "linux")]
fn dev_file(child_fd: i32, contents: &[u8], terminate: bool) -> io::Result<command_fds::FdMapping> {
    use rustix::fs::{MemfdFlags, memfd_create};
    use std::io::{Seek, Write};

    let fd = memfd_create(c"mise-develop", MemfdFlags::CLOEXEC).map_err(io::Error::from)?;
    let mut body = fs::File::from(fd);
    body.write_all(contents)?;
    if terminate {
        body.write_all(&[0])?;
    }
    body.rewind()?;
    Ok(command_fds::FdMapping {
        parent_fd: body.into(),
        child_fd,
    })
}

/// Show the store object at `from`, which can itself be a link, at `to`.
fn mount_object(sandbox: &mut Command, from: &Path, to: &Path) -> io::Result<()> {
    match from.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => {
            sandbox.arg("--symlink").arg(fs::read_link(from)?).arg(to);
        }
        _ => {
            sandbox.arg("--ro-bind").arg(from).arg(to);
        }
    }
    Ok(())
}

impl StorePlan {
    /// The objects to mount, by store name.
    #[cfg(target_os = "linux")]
    fn objects(&self) -> Vec<(&str, &Path)> {
        self.closure
            .iter()
            .map(|(name, object)| (name.as_str(), object.path.as_path()))
            .collect()
    }

    /// Mount the closure read-only at its original store paths, over a
    /// writable private `/nix/store` that receives the output. Bubblewrap
    /// creates empty mount points for the objects in that directory, and so
    /// does [view::View] for a large closure.
    ///
    /// Start the command only once: Bubblewrap reads the filter for system
    /// calls from a descriptor whose offset all starts share, so a second one
    /// would find an empty filter and fail.
    pub(crate) fn isolate(
        &self,
        store: &Path,
        build: &Path,
        etc: &Path,
    ) -> Result<Command, BuildError> {
        let launcher = &Launcher::ask();
        #[cfg(target_os = "linux")]
        let prepare = |filter: bool| {
            launch(launcher, Some(store), &self.objects(), |closure| {
                self.build_launch(launcher, store, build, etc, closure, filter)
            })
        };
        // No sandbox has started yet.
        #[cfg(target_os = "linux")]
        return with_filter_if_possible(prepare);
        #[cfg(not(target_os = "linux"))]
        {
            let mut sandbox = sandbox_command();
            self.mount_build(launcher, &mut sandbox, store, build, true)?;
            let command = self.command(launcher, sandbox, etc);
            check_arguments(count_arguments(&command, 0), self.closure.len())?;
            require_options(launcher, &command, &[])?;
            Ok(command)
        }
    }

    /// Like [Self::isolate], in a network that `helper` connects for as long
    /// as the caller keeps the [network::Network]. `servers` are its
    /// [network::name_servers].
    #[cfg(target_os = "linux")]
    pub(crate) fn isolate_networked(
        &self,
        store: &Path,
        build: &Path,
        etc: &Path,
        helper: &network::NetworkHelper,
        servers: &[String],
    ) -> Result<(Command, network::Network), BuildError> {
        let objects = self.objects();
        let launcher = &Launcher::ask();
        // The network only starts once this is settled.
        let mut launch = with_filter_if_possible(|filter| {
            let launch =
                self.build_launch(launcher, store, build, etc, Closure::Networked, filter)?;
            let count = count_arguments(&launch.command, launch.more);
            check_arguments(count, objects.len())?;
            require_options(launcher, &launch.command, launch.hidden)?;
            Ok(launch)
        })?;
        let (view, network) = view::View::networked(store, &objects, helper, servers)?;
        launch.mappings.extend(view.mappings());
        let command = watched(launcher, launch.command, launch.mappings, launch.more, true)?;
        Ok((command, network))
    }

    #[cfg(target_os = "linux")]
    fn build_launch(
        &self,
        launcher: &Launcher,
        store: &Path,
        build: &Path,
        etc: &Path,
        closure: Closure,
        filter: bool,
    ) -> Result<Launch, BuildError> {
        // The personality Nix gives this plan's builder. Bubblewrap and
        // everything it starts inherit it.
        let program: &[&str] = if self.linux32 {
            &[SETARCH.path(), "i686", launcher_path()]
        } else {
            &[launcher_path()]
        };
        let mut sandbox = closure_sandbox(closure, program);
        let mut mappings = Vec::new();
        if filter {
            sandbox.args(["--seccomp", &filter::FD.to_string()]);
            mappings.push(filter::mapping()?);
        }
        self.mount_build(
            launcher,
            &mut sandbox,
            store,
            build,
            closure == Closure::Direct,
        )?;
        if closure == Closure::Networked {
            for file in ["resolv.conf", "nsswitch.conf", "services"] {
                sandbox
                    .arg("--ro-bind")
                    .arg(etc.join(file))
                    .arg(format!("/etc/{file}"));
            }
        }
        Ok(Launch {
            command: self.command(launcher, sandbox, etc),
            mappings,
            more: 0,
            hidden: &[],
        })
    }

    fn mount_build(
        &self,
        launcher: &Launcher,
        sandbox: &mut Command,
        store: &Path,
        build: &Path,
        closure: bool,
    ) -> io::Result<()> {
        // Provide a private writable /tmp before mounting sandbox_paths so
        // any caller-configured path under /tmp mounts on top of it, matching
        // Nix's Linux sandbox and preventing ENOENT for builders/tests that
        // hardcode /tmp instead of $TMPDIR.
        sandbox.args(["--tmpfs", "/tmp"]);
        chmod(launcher, sandbox, "1777", "/tmp");
        chmod(launcher, sandbox, "1777", "/dev/shm");
        sandbox.args(["--dir", "/nix"]);
        // A view brings the closure with this mount, so nothing may come
        // between the two.
        sandbox.arg("--bind").arg(store).arg("/nix/store");
        if closure {
            self.mount_closure(sandbox)?;
        }
        self.mount_sandbox_paths(sandbox);
        sandbox.arg("--bind").arg(build).arg("/build");
        Ok(())
    }

    /// The caller adds exactly `more` arguments to the command.
    #[cfg(target_os = "linux")]
    pub(crate) fn dev_command(
        &self,
        etc: &Path,
        checkout: Option<&Workspace<'_>>,
        data: ShellData<'_>,
        libraries: Option<&crate::DevShellLibraries>,
        more: usize,
    ) -> Result<(Command, Option<snapshot::Lower>), BuildError> {
        // Stage a large snapshot first, once for either way. Check the overlay
        // options before that, so a refusal leaves nothing behind.
        let launcher = &Launcher::ask();
        let mut overlay = Command::new(launcher_path());
        let mut lower = None;
        if let Some(Workspace::Snapshot(source)) = checkout
            && source.entries().nth(512 + 1).is_some()
        {
            require_options(launcher, &overlay, &["--overlay-src", "--tmp-overlay"])?;
            lower = Some(snapshot::overlay(source, &mut overlay)?);
        }
        let staged = lower.is_some().then_some(&overlay);
        let command = launch(launcher, None, &self.objects(), |closure| {
            let mut launch =
                self.dev_launch(launcher, checkout, staged, data, libraries, closure)?;
            launch.command = self.command(launcher, launch.command, etc);
            launch.more += more;
            Ok(launch)
        });
        match (command, lower) {
            (Ok(command), lower) => Ok((command, lower)),
            (Err(refusal), None) => Err(refusal),
            // Remove the staged tree as the caller would, and report what is
            // left.
            (Err(refusal), Some(lower)) => {
                let directory = lower.path().to_owned();
                match lower.close() {
                    Ok(()) => Err(refusal),
                    Err(source) => Err(crate::SnapshotCleanup {
                        directory,
                        started: false,
                        outcome: Err(io::Error::other(refusal.to_string())),
                        source,
                    }
                    .into()),
                }
            }
        }
    }

    /// The mounts of [Self::dev_command]. `overlay` holds the arguments that
    /// mount a staged snapshot.
    #[cfg(target_os = "linux")]
    fn dev_launch(
        &self,
        launcher: &Launcher,
        checkout: Option<&Workspace<'_>>,
        overlay: Option<&Command>,
        data: ShellData<'_>,
        libraries: Option<&crate::DevShellLibraries>,
        closure: Closure,
    ) -> Result<Launch, BuildError> {
        use command_fds::FdMapping;
        let mut sandbox = closure_sandbox(closure, &[launcher_path()]);
        sandbox.args(["--tmpfs", "/build", "--dir", "/nix", "--dir", "/nix/store"]);
        chmod(launcher, &mut sandbox, "0700", "/build");
        chmod(launcher, &mut sandbox, "1777", "/dev/shm");
        let mut mappings = Vec::new();
        match closure {
            Closure::Direct => self.mount_closure(&mut sandbox)?,
            Closure::View | Closure::Networked => bind_view(&mut sandbox),
        }
        // Without a store of its own, a sandbox made this directory.
        chmod(launcher, &mut sandbox, "1775", "/nix/store");
        let mut fd = FREE_FD;
        self.mount_sandbox_paths(&mut sandbox);
        let (mut more, mut hidden): (usize, &[&str]) = (0, &[]);
        if let Some(info) = data.info {
            mappings.push(FdMapping {
                parent_fd: info.try_clone()?.into(),
                child_fd: fd,
            });
            sandbox.args(["--info-fd", &fd.to_string()]);
            fd += 1;
        }
        if let Some(data) = data.hook {
            mappings.push(dev_file(fd, data, true)?);
            sandbox.args(["--ro-bind-data", &fd.to_string(), "/mise-shell-hook"]);
            fd += 1;
        }
        // Copy into the sandbox's fresh tmpfs before setup. Only the
        // hashed names and descriptor numbers appear in launcher argv.
        // Those that setup left include them.
        let declared = data.files.is_none().then_some(&self.build_files);
        if let Some(files) = data.files {
            (fd, more) = files.mount(launcher, fd, &mut sandbox, &mut mappings)?;
        }
        for (name, text) in declared.into_iter().flatten() {
            mappings.push(dev_file(fd, text.as_bytes(), false)?);
            sandbox.args(["--file", &fd.to_string(), &format!("/build/{name}")]);
            fd = fd
                .checked_add(1)
                .ok_or_else(|| BuildError::Unsupported("too many development files".into()))?;
        }
        match checkout {
            Some(Workspace::ReadOnly(root)) => {
                mappings.push(FdMapping {
                    parent_fd: root.try_clone()?,
                    child_fd: 3,
                });
                sandbox.args(["--ro-bind-fd", "3", "/workspace"]);
                if let Some(group) = libraries {
                    group
                        .mounts
                        .attach(&self.closure, &mut sandbox, &mut mappings, FREE_FD - 1)?;
                }
            }
            // Skip the root. Keep the descriptor path for small snapshots
            // even on systems without unprivileged OverlayFS.
            Some(Workspace::Snapshot(source)) => {
                if let Some(overlay) = overlay {
                    sandbox.args(overlay.get_args());
                } else {
                    // A small snapshot passes --perms inside its --args blob.
                    let (perms, count) = snapshot::mount(source, fd, &mut sandbox, &mut mappings)?;
                    more += count;
                    hidden = if perms { &["--perms"] } else { &[] };
                }
            }
            None => {}
        }
        if closure == Closure::View {
            sandbox.args(["--remount-ro", "/nix/store"]);
        }
        if data.files.is_some() {
            files::check_descriptors(&mappings)?;
        }
        Ok(Launch {
            command: sandbox,
            mappings,
            more,
            hidden,
        })
    }

    /// A development command over inputs relocated into `inputs`, mounted
    /// read-only at its own path instead of the original store paths.
    /// `builder`, `env` and `files` must already name the relocated paths.
    /// The builder is also mounted as `/bin/sh`, as for [Self::dev_command].
    /// The caller adds exactly `more` arguments to the command.
    #[cfg(target_os = "linux")]
    pub(crate) fn relocated_dev_command(
        &self,
        etc: &Path,
        inputs: &[&Path],
        builder: &str,
        env: &std::collections::BTreeMap<String, String>,
        files: &[(String, String)],
        more: usize,
    ) -> Result<Command, BuildError> {
        let launcher = &Launcher::ask();
        let mut sandbox = sandbox_command();
        sandbox.args(["--tmpfs", "/build"]);
        chmod(launcher, &mut sandbox, "0700", "/build");
        chmod(launcher, &mut sandbox, "1777", "/dev/shm");
        for path in inputs {
            mount_object(&mut sandbox, path, path)?;
        }
        make_parents(&mut sandbox, ["/bin/sh"]);
        sandbox.arg("--ro-bind").arg(builder).arg("/bin/sh");
        let mut mappings = Vec::new();
        for (index, (name, text)) in files.iter().enumerate() {
            let fd = i32::try_from(index)
                .ok()
                .and_then(|index| index.checked_add(FREE_FD))
                .ok_or_else(|| BuildError::Unsupported("too many development files".into()))?;
            mappings.push(dev_file(fd, text.as_bytes(), false)?);
            sandbox.args(["--file", &fd.to_string(), &format!("/build/{name}")]);
        }
        for file in ["passwd", "group", "hosts"] {
            sandbox
                .arg("--ro-bind")
                .arg(etc.join(file))
                .arg(format!("/etc/{file}"));
        }
        finish_root(launcher, &mut sandbox);
        sandbox.args(["--chdir", "/build"]);
        for (key, value) in env {
            sandbox.arg("--setenv").arg(key).arg(value);
        }
        sandbox.arg("--").arg(builder).args(&self.args);
        let options = inputs.len() + files.len() + env.len();
        debug_assert!(count_arguments(&sandbox, more) + 100 <= options * 3 + DEV_ARGUMENTS);
        watched(launcher, sandbox, mappings, more, false)
    }

    fn mount_closure(&self, sandbox: &mut Command) -> io::Result<()> {
        for (name, object) in &self.closure {
            mount_object(sandbox, &object.path, format!("/nix/store/{name}").as_ref())?;
        }
        Ok(())
    }

    fn mount_sandbox_paths(&self, sandbox: &mut Command) {
        make_parents(sandbox, self.sandbox_paths.iter().map(|(path, _)| &**path));
        for (target, source) in &self.sandbox_paths {
            sandbox.arg("--ro-bind").arg(source).arg(target);
        }
    }

    fn command(&self, launcher: &Launcher, mut sandbox: Command, etc: &Path) -> Command {
        for file in ["passwd", "group", "hosts"] {
            sandbox
                .arg("--ro-bind")
                .arg(etc.join(file))
                .arg(format!("/etc/{file}"));
        }
        finish_root(launcher, &mut sandbox);
        sandbox.args(["--chdir", "/build"]);
        for (key, value) in &self.env {
            sandbox.arg("--setenv").arg(key).arg(value);
        }
        sandbox.arg("--").arg(&self.builder).args(&self.args);
        sandbox
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Many tests of this workspace stop early on a host that lacks something.
    /// With `JDIX_TEST_REQUIRE_SETUP` set, for a host that has everything, this
    /// one fails there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_required_setup_is_complete() {
        if std::env::var_os("JDIX_TEST_REQUIRE_SETUP").is_none() {
            return;
        }
        let path = std::env::var_os("PATH").unwrap();
        let mut missing: Vec<_> = ["bwrap", "cc", "cmake", "pkg-config", "script", "strace"]
            .into_iter()
            .filter(|program| !std::env::split_paths(&path).any(|dir| dir.join(program).exists()))
            .collect();
        missing.extend(
            [
                "/bin/bash",
                "/usr/bin/flock",
                "/usr/bin/prlimit",
                "/usr/bin/python3",
                "/usr/bin/setsid",
            ]
            .into_iter()
            .filter(|program| !Path::new(program).exists()),
        );
        assert!(missing.is_empty(), "this host lacks {missing:?}");
        assert_eq!(crate::check_sandbox().unwrap(), SandboxCheck::Verified);
        view::check_programs().unwrap();
        assert!(
            network::ip().is_some(),
            "this host lacks the ip of iproute2"
        );
        assert!(filter::chosen(), "no filter for system calls");
        assert!(umask::own_umask());
        let temp = tempfile::tempdir().unwrap();
        assert!(crate::test_support::terminal::compile_probe(
            &temp.path().join("probe")
        ));
        // Being there is not enough: a host can refuse to let it trace.
        let traces = temp.path().join("traces");
        std::fs::create_dir(&traces).unwrap();
        let output = crate::test_support::trace::file_calls(&traces.join("trace"))
            .arg("/bin/true")
            .output()
            .unwrap();
        let traced = std::fs::read_dir(&traces)
            .unwrap()
            .any(|file| file.unwrap().metadata().unwrap().len() > 0);
        assert!(
            output.status.success() && traced,
            "strace cannot trace here: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vendor_output_fits_the_requested_byte_limit() {
        let page = rustix::param::page_size() as u64;
        assert!(vendor_tmpfs_size(page - 1).is_err());
        assert_eq!(vendor_tmpfs_size(page).unwrap(), page);
        assert_eq!(vendor_tmpfs_size(2 * page - 1).unwrap(), page);
    }

    #[test]
    fn environment_is_forwarded_only_to_the_inner_process() {
        let plan = BuildPlan {
            id: "fixture".into(),
            isolated: true,
            directory: "/private/build".into(),
            builder: "/private/tool/bin/build".into(),
            builder_sha256: None,
            args: vec!["--bind".into(), "two words".into()],
            env: Default::default(),
            inputs: vec!["/private/tool".into()],
        };
        let mut builder = Command::new(&plan.builder);
        builder
            .env_clear()
            .env("LD_PRELOAD", "inside")
            .args(&plan.args);
        let sandbox = plan.isolate(&builder).unwrap();
        assert_eq!(sandbox.get_envs().count(), 0);
        let args = bubblewrap_arguments(&sandbox);
        // The probe checks exactly the namespaces and mounts builds request.
        assert!(args.starts_with(&ISOLATION));
        assert!(args.contains(&"--unshare-all"));
        // Builds and the check request a user namespace explicitly, so a
        // setuid Bubblewrap cannot silently skip it.
        assert!(args.contains(&"--unshare-user"));
        for expected in [
            ["--uid", "1000"],
            ["--gid", "100"],
            ["--hostname", "localhost"],
        ] {
            assert!(args.windows(2).any(|a| a == expected), "{expected:?}");
        }
        assert!(
            args.windows(3)
                .any(|a| a == ["--ro-bind", "/private/tool", "/private/tool"])
        );
        assert!(args.ends_with(&[
            "--setenv",
            "LD_PRELOAD",
            "inside",
            "--",
            "/private/tool/bin/build",
            "--bind",
            "two words"
        ]));
    }

    /// Whether the host's `/bin/sh` runs in the sandboxes that tests make up.
    /// On NixOS it needs the host's store, and they have one of their own.
    pub(super) fn shell_runs_in_fixtures() -> bool {
        !fs::canonicalize("/bin/sh").is_ok_and(|shell| shell.starts_with("/nix/store"))
    }

    /// What starts `command`, without the watcher.
    pub(super) fn starter(command: &Command) -> &str {
        let mut args = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_str().unwrap());
        match args.next() {
            // The shell, `-c`, scripts and a process ID.
            Some("/bin/sh") => args.find(|arg| arg.starts_with('/')).unwrap(),
            program => program.unwrap(),
        }
    }

    /// The arguments Bubblewrap gets, without the watcher's.
    pub(super) fn bubblewrap_arguments(command: &Command) -> Vec<&str> {
        let args: Vec<_> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_str().unwrap())
            .skip_while(|arg| *arg != launcher_path())
            .skip(1)
            .collect();
        match args.strip_prefix(&["--clearenv", "--json-status-fd", "7"]) {
            Some(args) => args.to_vec(),
            None => args,
        }
    }

    #[cfg(target_os = "linux")]
    thread_local! {
        /// Whether [launch] tries a view for what fits without one, in place
        /// of its own choice.
        pub(super) static FORCED: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
        /// What [shell] finds in this thread, in place of the host's.
        pub(super) static FORCED_SHELL: std::cell::Cell<Option<Option<super::Shell>>> =
            const { std::cell::Cell::new(None) };
    }

    /// Files that this process has open without close-on-exec, as a program that
    /// uses jdix can. Only for a test that runs [alone](crate::test_support::alone):
    /// what a concurrent one starts would inherit them.
    #[cfg(target_os = "linux")]
    pub(super) struct OpenFiles {
        reader: io::PipeReader,
        files: Vec<std::os::fd::OwnedFd>,
    }

    #[cfg(target_os = "linux")]
    impl OpenFiles {
        /// One end of a pipe, at the numbers of all descriptors that jdix gives
        /// to a sandbox, and as [Self::last] far above them.
        pub(super) fn new() -> Self {
            use rustix::io::{FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};
            let (reader, writer) = io::pipe().unwrap();
            let numbers = std::iter::repeat_n(3, 30).chain([300]);
            let files: Vec<_> = numbers
                .map(|least| fcntl_dupfd_cloexec(&writer, least).unwrap())
                .collect();
            for file in &files {
                fcntl_setfd(file, FdFlags::empty()).unwrap();
            }
            Self { reader, files }
        }

        pub(super) fn last(&self) -> i32 {
            std::os::fd::AsRawFd::as_raw_fd(self.files.last().unwrap())
        }

        /// Close them here. Whether no other process has one, or closes it
        /// within the time: `spawn` can return while the kernel still closes the
        /// files of the new program. One that ended has none, so whatever could
        /// have inherited them must still run.
        pub(super) fn only_here(&mut self, seconds: i64) -> bool {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            self.files.clear();
            let mut fds = [PollFd::new(&self.reader, PollFlags::IN)];
            let limit = Timespec {
                tv_sec: seconds,
                tv_nsec: 0,
            };
            poll(&mut fds, Some(&limit)).unwrap();
            fds[0].revents().contains(PollFlags::HUP)
        }
    }

    /// The other sandboxes have such a test in [watch].
    #[cfg(target_os = "linux")]
    #[test]
    fn a_probe_gets_no_file_that_jdix_has_open() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::test_support::alone() {
            return;
        }
        let open = OpenFiles::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bwrap");
        let script = format!(
            "#!/bin/sh\n[ -e /proc/$$/fd/{} ] || echo none\n",
            open.last()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let cell = Mutex::new(None);
        let probe = launcher_output(&path, "--help", |_| true, &cell, Duration::from_secs(60));
        let Some((_, Probe::Ran(Some(output)))) = probe else {
            panic!("no output");
        };
        assert_eq!(output, "none\n");
    }

    pub(super) fn store_plan(name: &str) -> StorePlan {
        StorePlan {
            id: "fixture".into(),
            directory: "/private/builds/fixture".into(),
            outputs: [("out".into(), "cccccccccccccccccccccccccccccccc-out".into())].into(),
            builder: format!("/nix/store/{name}/bin/sh"),
            linux32: false,
            args: vec!["-c".into(), "two words".into()],
            env: [("LD_PRELOAD".to_owned(), "inside".to_owned())].into(),
            build_files: Vec::new(),
            graphs: None,
            build_paths: Default::default(),
            checks: Default::default(),
            closure: [(
                name.to_owned(),
                crate::LocalObject {
                    store_path: format!("/nix/store/{name}"),
                    nar_hash: String::new(),
                    path: "/private/objects/tool".into(),
                    references: Default::default(),
                },
            )]
            .into(),
            sandbox_paths: vec![("/bin/sh".into(), "/private/objects/tool/bin/sh".into())],
            derived: Default::default(),
            kept: Default::default(),
            kept_closure: Default::default(),
            configd: false,
            pin: None,
            host_variables: Vec::new(),
            go: None,
            downloader: None,
            channel: None,
            #[cfg(target_os = "linux")]
            network: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn shell_data(hook: Option<&[u8]>) -> ShellData<'_> {
        ShellData {
            hook,
            ..Default::default()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_explicit_hook_calls_mount_code_and_keep_it_off_argv() {
        let plan = store_plan("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool");
        for hook in [None, Some(b"echo private-hook-marker".as_slice())] {
            let (command, _lower) = plan
                .dev_command(Path::new("/etc"), None, shell_data(hook), None, 0)
                .unwrap();
            assert_eq!(command.get_envs().count(), 0);
            assert!(
                !command
                    .get_args()
                    .any(|arg| arg.to_string_lossy().contains("private-hook-marker"))
            );
            assert_eq!(
                command.get_args().any(|arg| arg == "--ro-bind-data"),
                hook.is_some()
            );
        }
    }

    /// Only the program that starts Bubblewrap differs for i686-linux: the
    /// isolation, mounts and checked options are the same.
    #[cfg(target_os = "linux")]
    #[test]
    fn i686_plans_set_the_personality_before_bubblewrap() {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let dir = Path::new("/private/builds/fixture");
        let command = |linux32| {
            let mut plan = store_plan(name);
            plan.linux32 = linux32;
            plan.isolate(&dir.join("store"), &dir.join("build"), &dir.join("etc"))
                .unwrap()
        };
        let (native, wrapped) = (command(false), command(true));
        assert_eq!(starter(&native), launcher_path());
        assert_eq!(starter(&wrapped), setarch());
        let args: Vec<_> = wrapped.get_args().collect();
        assert!(
            args.windows(2)
                .any(|args| args == ["i686", launcher_path()])
        );
        assert_eq!(
            bubblewrap_arguments(&native),
            bubblewrap_arguments(&wrapped)
        );
        assert_eq!(wrapped.get_envs().count(), 0);
        let view = closure_sandbox(Closure::View, &[setarch(), "i686", launcher_path()]);
        let view: Vec<_> = view.get_args().collect();
        assert!(
            view.windows(4)
                .any(|args| args == ["sh", setarch(), "i686", launcher_path()])
        );
    }

    #[test]
    fn store_builds_mount_objects_at_their_original_paths() {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let plan = store_plan(name);
        let dir = Path::new("/private/builds/fixture");
        let sandbox = plan
            .isolate(&dir.join("store"), &dir.join("build"), &dir.join("etc"))
            .unwrap();
        assert_eq!(sandbox.get_envs().count(), 0);
        let args = bubblewrap_arguments(&sandbox);
        assert!(args.starts_with(&ISOLATION));
        let tool = format!("/nix/store/{name}");
        for expected in [
            ["--uid", "1000", "--gid"].as_slice(),
            &["--gid", "100", "--hostname", "localhost"],
            &["--bind", "/private/builds/fixture/store", "/nix/store"],
            &["--tmpfs", "/tmp"],
            &["--ro-bind", "/private/objects/tool", &tool],
            &["--ro-bind", "/private/objects/tool/bin/sh", "/bin/sh"],
            &["--bind", "/private/builds/fixture/build", "/build"],
            &[
                "--ro-bind",
                "/private/builds/fixture/etc/passwd",
                "/etc/passwd",
            ],
            &["--dir", "/nix"],
            &["--dir", "/bin"],
            &["--remount-ro", "/", "--chdir", "/build"],
        ] {
            assert!(
                args.windows(expected.len()).any(|w| w == expected),
                "{expected:?}"
            );
        }
        // The writable store comes first so objects mount on top of it.
        let position = |needle: &str| args.iter().position(|a| *a == needle).unwrap();
        assert!(position("/nix/store") < position(&tool));
        let builder = format!("/nix/store/{name}/bin/sh");
        assert!(args.ends_with(&[
            "--setenv",
            "LD_PRELOAD",
            "inside",
            "--",
            &builder,
            "-c",
            "two words"
        ]));
    }

    #[test]
    fn store_builds_mount_symlink_root_inputs_with_symlink_flag() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dep_name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep";
        let link_name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-wrapper";
        let dep_dir = tmp.path().join("dep");
        fs::create_dir(&dep_dir).unwrap();
        let link_path = tmp.path().join("wrapper");
        let target = format!("/nix/store/{dep_name}/bin/sh");
        symlink(&target, &link_path).unwrap();

        let mut plan = store_plan(dep_name);
        plan.closure.get_mut(dep_name).unwrap().path = dep_dir.clone();
        plan.closure.insert(
            link_name.to_owned(),
            crate::LocalObject {
                store_path: format!("/nix/store/{link_name}"),
                nar_hash: String::new(),
                path: link_path,
                references: [format!("/nix/store/{dep_name}")].into(),
            },
        );
        let dir = Path::new("/private/builds/fixture");
        let sandbox = plan
            .isolate(&dir.join("store"), &dir.join("build"), &dir.join("etc"))
            .unwrap();
        let args = bubblewrap_arguments(&sandbox);
        let mounted_link = format!("/nix/store/{link_name}");
        assert!(
            args.windows(3)
                .any(|w| w == ["--symlink", &target, &mounted_link]),
            "{args:?}"
        );
        let mounted_dep = format!("/nix/store/{dep_name}");
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", dep_dir.to_str().unwrap(), &mounted_dep]),
            "{args:?}"
        );
    }

    fn classify(files: &[(&str, &str)]) -> SandboxHint {
        classify_failure("", files)
    }

    fn classify_failure(stderr: &str, files: &[(&str, &str)]) -> SandboxHint {
        SandboxHint::classify(
            stderr,
            |path| files.iter().any(|(p, _)| *p == path),
            |path| {
                files
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, v)| (*v).into())
            },
        )
    }

    #[test]
    fn hints_name_the_detected_restriction() {
        let apparmor = (
            "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "1\n",
        );
        assert_eq!(classify(&[]), SandboxHint::Unknown);
        assert_eq!(
            classify(&[("/.dockerenv", ""), apparmor]),
            SandboxHint::Docker
        );
        assert_eq!(
            classify(&[("/run/.containerenv", ""), apparmor]),
            SandboxHint::Container
        );
        assert_eq!(classify(&[apparmor]), SandboxHint::AppArmor);
        assert_eq!(
            classify(&[(
                "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
                "0\n"
            )]),
            SandboxHint::Unknown
        );
        assert_eq!(
            classify(&[("/proc/sys/kernel/unprivileged_userns_clone", "0\n")]),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify(&[("/proc/sys/user/max_user_namespaces", "0\n")]),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify(&[("/proc/sys/user/max_user_namespaces", "63000\n")]),
            SandboxHint::Unknown
        );
        // Relaxing Docker's profiles cannot lift a disabled sysctl.
        assert_eq!(
            classify(&[
                ("/.dockerenv", ""),
                ("/proc/sys/user/max_user_namespaces", "0\n")
            ]),
            SandboxHint::UserNamespacesDisabled
        );
    }

    /// Messages and labels recorded with Bubblewrap 0.11.1 on Ubuntu 26.04
    /// (Linux 7.0) by tools/linux-sandbox-matrix.sh.
    #[test]
    fn hints_use_bubblewrap_messages_and_apparmor_labels() {
        let apparmor = (
            "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "1\n",
        );
        let label = "/proc/self/attr/apparmor/current";
        // Inside `bwrap --disable-userns`, the sysctl this process reads is
        // not zero, but clone(2) fails with ENOSPC.
        let enospc = "bwrap: Creating new namespace failed: nesting depth or \
                      /proc/sys/user/max_*_namespaces exceeded (ENOSPC)";
        assert_eq!(
            classify_failure(
                enospc,
                &[("/proc/sys/user/max_user_namespaces", "2147483647\n")]
            ),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify_failure(enospc, &[("/.dockerenv", "")]),
            SandboxHint::UserNamespacesDisabled
        );
        // A bwrap without an AppArmor profile, started by an unconfined
        // process: the namespace is created without capabilities.
        let unprofiled = "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted";
        assert_eq!(
            classify_failure(unprofiled, &[apparmor, (label, "unconfined\n")]),
            SandboxHint::AppArmor
        );
        // A bwrap inside a Bubblewrap sandbox on Ubuntu.
        let nested = "bwrap: No permissions to create a new namespace, likely because \
                      the kernel does not allow non-privileged user namespaces.";
        for current in [
            "bwrap//&unpriv_bwrap (enforce)\n",
            "unprivileged_userns (enforce)\n",
            "unpriv_bwrap (enforce)\n",
            "custom profile//&unpriv_bwrap (enforce)\n",
        ] {
            assert_eq!(
                classify_failure(nested, &[apparmor, (label, current)]),
                SandboxHint::Nested,
                "{current}"
            );
        }
        // Another profile whose name only contains "unpriv" is not one of
        // them, so the kernel's restriction is the hint.
        for current in [
            "unpriv-dev (enforce)\n",
            "my_unprivileged_userns (complain)\n",
            "unpriv_bwrap helper (enforce)\n",
        ] {
            assert_eq!(
                classify_failure(nested, &[apparmor, (label, current)]),
                SandboxHint::AppArmor,
                "{current}"
            );
        }
        // Container markers still win: the runtime's policy comes first.
        assert_eq!(
            classify_failure(
                nested,
                &[
                    ("/.dockerenv", ""),
                    (label, "unprivileged_userns (enforce)\n")
                ]
            ),
            SandboxHint::Docker
        );
    }

    /// Bubblewrap's stand-in: the script counts its runs in `runs`.
    struct StandIn(tempfile::TempDir);

    impl StandIn {
        fn new(script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            // Another process writes the file: one that this process has open
            // to write can't be executed while a child of another test that
            // was forked meanwhile still holds it.
            let text = format!(
                "#!/bin/sh\ncd '{}'\necho >>runs\n{script}\n",
                dir.path().display()
            );
            let status = Command::new("/bin/sh")
                .args(["-c", "printf %s \"$1\" >bwrap && chmod 755 bwrap", "sh"])
                .arg(text)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
            Self(dir)
        }

        fn ask(&self, cell: &Cached, limit: Duration) -> Launcher {
            Launcher::ask_at(&self.0.path().join("bwrap"), cell, limit)
        }

        fn runs(&self) -> usize {
            let runs = fs::read_to_string(self.0.path().join("runs"));
            runs.unwrap_or_default().lines().count()
        }
    }

    /// The modes that a build's command sets.
    fn modes(launcher: &Launcher) -> Vec<String> {
        let plan = store_plan("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool");
        let mut sandbox = sandbox_command();
        let (store, build) = (Path::new("/private/store"), Path::new("/private/build"));
        plan.mount_build(launcher, &mut sandbox, store, build, true)
            .unwrap();
        let command = plan.command(launcher, sandbox, Path::new("/private/etc"));
        bubblewrap_arguments(&command)
            .windows(3)
            .filter(|args| args[0] == "--chmod")
            .map(|args| args[1..].join(" "))
            .collect()
    }

    const MODES: [&str; 4] = ["1777 /tmp", "1777 /dev/shm", "0555 /etc", "0750 /"];
    const HELP_LINE: &str = "echo '    --cap-drop CAP    Drop CAP'
        echo '    --chmod OCTAL PATH    Change permissions'";

    /// All files of a Nix store have the same modification time, and two
    /// releases can have the same size.
    #[test]
    fn a_launcher_replaced_with_the_same_size_and_time_is_asked_again() {
        let stand_in = StandIn::new(HELP_LINE);
        let cell = Mutex::new(None);
        let limit = Duration::from_secs(20);
        assert_eq!(stand_in.ask(&cell, limit).has("--chmod"), Some(true));
        let path = stand_in.0.path().join("bwrap");
        let before = launcher_identity(&path).unwrap();
        // The clock of a file system has coarse steps.
        std::thread::sleep(Duration::from_millis(50));
        let other = fs::read_to_string(&path)
            .unwrap()
            .replace("--chmod", "--other");
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                "touch -r bwrap time && printf %s \"$1\" >bwrap && touch -r time bwrap",
                "sh",
            ])
            .arg(other)
            .current_dir(stand_in.0.path())
            .status()
            .unwrap();
        assert!(status.success());
        let after = launcher_identity(&path).unwrap();
        assert_eq!(
            (before.0, before.1, before.2, before.3),
            (after.0, after.1, after.2, after.3)
        );
        assert_eq!(stand_in.ask(&cell, limit).has("--chmod"), Some(false));
    }

    #[test]
    fn a_failed_probe_is_asked_again_by_the_next_command() {
        for failure in [
            "exit 1",
            "exec sleep 30",
            // It ends well, but with nothing or only a part.
            "exit 0",
            "echo '    --args FD    Parse args'; exit 0",
            "printf '    --args FD    Parse args\n    --cap-drop C'; exit 0",
        ] {
            let script = format!("[ -e slow ] || {{ : >slow; {failure}; }}\n{HELP_LINE}");
            let stand_in = StandIn::new(&script);
            let cell = Mutex::new(None);
            // Enough for the shell to start on a busy host.
            let first = stand_in.ask(&cell, Duration::from_secs(3));
            assert_eq!(first.has("--chmod"), None, "{failure}");
            assert_eq!(modes(&first), MODES, "{failure}");
            assert_eq!(stand_in.runs(), 1);
            let second = stand_in.ask(&cell, Duration::from_secs(20));
            assert_eq!(second.has("--chmod"), Some(true), "{failure}");
            assert_eq!(second.has("--perms"), Some(false));
            assert_eq!(modes(&second), MODES);
            assert_eq!(stand_in.runs(), 2);
            // An answer is kept.
            assert_eq!(
                stand_in.ask(&cell, Duration::from_secs(20)).has("--chmod"),
                Some(true)
            );
            assert_eq!(stand_in.runs(), 2);
        }
    }

    #[test]
    fn a_probe_that_always_fails_runs_once_per_command_and_keeps_the_modes() {
        let stand_in = StandIn::new("exec sleep 30");
        let cell = Mutex::new(None);
        for command in 1..=2 {
            let start = Instant::now();
            let launcher = stand_in.ask(&cell, Duration::from_millis(500));
            assert_eq!(modes(&launcher), MODES);
            let mut newer = Command::new(launcher_path());
            newer.args(["--clearenv", "--perms", "0700"]);
            assert!(require_options(&launcher, &newer, &[]).is_ok());
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(stand_in.runs() <= command);
        }
        assert!(cell.lock().unwrap().is_none());
    }

    #[test]
    fn modes_are_left_out_only_if_the_help_lacks_the_option() {
        let stand_in = StandIn::new("echo '    --cap-drop CAP    see --chmod'");
        let launcher = stand_in.ask(&Mutex::new(None), Duration::from_secs(20));
        assert_eq!(launcher.has("--chmod"), Some(false));
        assert!(modes(&launcher).is_empty());
        assert_eq!(stand_in.runs(), 1);
        // No Bubblewrap at all: nothing starts either way.
        let missing = Launcher::ask_at(
            &stand_in.0.path().join("missing"),
            &Mutex::new(None),
            Duration::from_secs(20),
        );
        assert_eq!(missing.has("--chmod"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_shell_that_runs_is_used() {
        for (index, shell) in SHELLS.into_iter().enumerate() {
            let found = first_shell(|path| SHELLS[index..].iter().any(|shell| shell[0] == path));
            assert_eq!(found, Some(shell));
        }
        assert_eq!(first_shell(|_| false), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_shell_must_be_a_file_that_this_user_may_execute() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        assert!(!can_run(dir.path().to_str().unwrap()));
        let path = dir.path().join("sh");
        assert!(!can_run(path.to_str().unwrap()));
        fs::write(&path, "").unwrap();
        // With 611, everybody may execute it but its owner, who runs this. Root
        // may execute what anybody may.
        let root = rustix::process::geteuid().is_root();
        for (mode, runs) in [(0o644, false), (0o611, root), (0o700, true)] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(can_run(path.to_str().unwrap()), runs, "{mode:o}");
        }
    }

    #[test]
    fn launcher_probes_stop_at_their_deadline() {
        let mut echo = Command::new("/bin/sh");
        echo.args(["-c", "echo ' 0.11.1 '"]);
        assert_eq!(
            bounded_output(echo, Duration::from_secs(5)).as_deref(),
            Some(" 0.11.1 \n")
        );
        let mut hang = Command::new("/bin/sh");
        hang.args(["-c", "sleep 30"]);
        let start = Instant::now();
        assert_eq!(bounded_output(hang, Duration::from_millis(100)), None);
        assert!(start.elapsed() < Duration::from_secs(5));
        let mut fail = Command::new("/bin/sh");
        fail.args(["-c", "echo text; exit 1"]);
        assert_eq!(bounded_output(fail, Duration::from_secs(5)), None);
        // Output far beyond a pipe's buffer is read while the command runs.
        let mut long = Command::new("/bin/sh");
        long.args(["-c", "head -c 300000 /dev/zero | tr '\\0' a"]);
        let text = bounded_output(long, Duration::from_secs(5)).unwrap();
        assert_eq!(text.len(), 300_000);
    }

    #[test]
    fn setup_errors_include_bwrap_output_and_hint() {
        let error = SandboxError::Setup {
            message: "bwrap: Can't mount proc on /newroot/proc: Operation not permitted".into(),
            hint: SandboxHint::Docker,
        };
        let text = BuildError::from(error).to_string();
        assert!(text.starts_with("Bubblewrap could not create the build sandbox: bwrap: Can't"));
        for flag in [
            "seccomp=unconfined",
            "apparmor=unconfined",
            "systempaths=unconfined",
        ] {
            assert!(text.contains(flag), "{text}");
        }
        let hostname = SandboxError::Setup {
            message: "bwrap: Can't set hostname to localhost: Operation not permitted".into(),
            hint: SandboxHint::for_failure(
                "bwrap: Can't set hostname to localhost: Operation not permitted",
            ),
        };
        let text = hostname.to_string();
        assert!(
            text.contains("seccomp filter here refuses sethostname"),
            "{text}"
        );
        assert!(text.contains("must allow sethostname"), "{text}");
        for hint in [
            SandboxHint::Docker,
            SandboxHint::Container,
            SandboxHint::AppArmor,
            SandboxHint::Nested,
            SandboxHint::UserNamespacesDisabled,
            SandboxHint::Hostname,
        ] {
            let text = hint.to_string();
            assert!(
                text.starts_with(". Installs from a binary cache need no sandbox, "),
                "{text}"
            );
            assert!(
                text.ends_with("/crates/jdix-nix-build#linux-sandbox-requirements"),
                "{text}"
            );
        }
        assert!(SandboxHint::AppArmor.to_string().contains("Ubuntu 24.04"));
        let plain = SandboxError::Setup {
            message: "bwrap exited with exit status: 1".into(),
            hint: SandboxHint::Unknown,
        };
        assert_eq!(
            plain.to_string(),
            "Bubblewrap could not create the build sandbox: bwrap exited with exit status: 1"
        );
        let launch = SandboxError::Launch(io::ErrorKind::NotFound.into()).to_string();
        let (launcher, advice) = match host_program::is_nixos() {
            true => (launcher_path(), launch_advice()),
            false => (
                "/usr/bin/bwrap",
                " (install Bubblewrap to build locally)".into(),
            ),
        };
        let start = format!("could not launch {launcher} for isolated build{advice}: ");
        assert!(launch.starts_with(&start), "{launch}");
    }

    /// `bwrap --help` lines in the format of every release, without the
    /// options `missing` names.
    fn help_without(missing: &[&str]) -> String {
        let mut help = String::from("usage: bwrap [OPTIONS...] [--] COMMAND [ARGS...]\n\n");
        for option in ISOLATION
            .iter()
            .chain(&[
                "--ro-bind",
                "--bind",
                "--remount-ro",
                "--setenv",
                "--ro-bind-data",
            ])
            .chain(NEWER_OPTIONS.iter().map(|(option, _)| option))
        {
            if option.starts_with("--") && !missing.contains(option) {
                help.push_str(&format!("    {option:<28} Description\n"));
            }
        }
        help
    }

    #[test]
    fn missing_options_name_the_release_that_added_them() {
        let mut vendor = Command::new("/usr/bin/prlimit");
        vendor
            .args(["--core=0", "--", launcher_path()])
            .args([
                "--clearenv",
                "--disable-userns",
                "--size",
                "1",
                "--tmpfs",
                "/tmp",
            ])
            .args(["--", "/nix/store/go/bin/go", "--size"]);
        // Ubuntu 22.04 ships 0.6.1, without --size or --disable-userns.
        let old = help_without(&["--size", "--disable-userns", "--ro-bind-fd"]);
        assert_eq!(
            missing_option(&vendor, &[], &old),
            Some(("--disable-userns", "0.8.0"))
        );
        assert_eq!(missing_option(&vendor, &[], &help_without(&[])), None);
        // Ubuntu 24.04 ships 0.9.0, without overlays.
        let noble = help_without(&["--ro-bind-fd", "--overlay-src", "--tmp-overlay"]);
        let mut shell = sandbox_command();
        shell.args([
            "--overlay-src",
            "/a",
            "--tmp-overlay",
            "/workspace",
            "--",
            "true",
        ]);
        assert_eq!(
            missing_option(&shell, &[], &noble),
            Some(("--overlay-src", "0.11.0"))
        );
        // Arguments of the sandboxed command don't count.
        let mut build = sandbox_command();
        build.args(["--", "/bin/sh", "--overlay-src"]);
        assert_eq!(missing_option(&build, &[], &noble), None);
        // Nor do operands: a derivation may set FLAG to "--size".
        let mut env = sandbox_command();
        env.args(["--setenv", "FLAG", "--size", "--chdir", "--overlay-src"])
            .args(["--", "true"]);
        assert_eq!(missing_option(&env, &[], &old), None);
        // Options passed through --args count once the caller names them.
        // Bubblewrap 0.4.0, in Ubuntu 20.04, lacks --perms.
        let focal = help_without(&["--perms", "--clearenv", "--size", "--disable-userns"]);
        let mut snapshot = Command::new(launcher_path());
        snapshot.args(["--args", "3", "--", "true"]);
        assert_eq!(missing_option(&snapshot, &[], &focal), None);
        assert_eq!(
            missing_option(&snapshot, &["--perms"], &focal),
            Some(("--perms", "0.5.0"))
        );
        // Neither does a program that never starts Bubblewrap.
        let mut other = Command::new("/usr/bin/env");
        other.arg("--size");
        assert_eq!(missing_option(&other, &[], &old), None);
        // A description that mentions an option doesn't list it.
        assert_eq!(
            missing_option(&shell, &[], "    --tmpfs DEST   see --overlay-src\n"),
            Some(("--overlay-src", "0.11.0"))
        );
        let error = SandboxError::Outdated {
            version: "bubblewrap 0.9.0".into(),
            option: "--overlay-src",
            since: "0.11.0",
        };
        assert_eq!(
            error.to_string(),
            format!(
                "{} is bubblewrap 0.9.0, which lacks --overlay-src (added in Bubblewrap \
                 0.11.0). {}. Installs from a binary cache need no sandbox",
                launcher_path(),
                update_advice("0.11.0")
            )
        );
        assert_eq!(
            update_advice_for("/usr/bin/bwrap", "0.11.0"),
            "Install Bubblewrap 0.11.0 or later as /usr/bin/bwrap"
        );
        assert_eq!(
            update_advice_for("/run/current-system/sw/bin/bwrap", "0.11.0"),
            "Update NixOS to a release with Bubblewrap 0.11.0 or later"
        );
    }

    #[test]
    fn advice_depends_on_the_host() {
        assert_eq!(advice(None, None), " (install Bubblewrap to build locally)");
        let install = "add pkgs.bubblewrap to environment.systemPackages;";
        assert!(advice(None, Some(OnNixos::Missing)).contains(install));
        assert_eq!(advice(None, Some(OnNixos::Used)), "");
        assert!(advice(None, Some(OnNixos::Hidden)).contains("nothing is at this path"));
        for nixos in [None, Some(OnNixos::Missing), Some(OnNixos::Hidden)] {
            let refusal = "x is not used: others than root can write to /x";
            assert_eq!(advice(Some(refusal.into()), nixos), format!(" ({refusal})"));
        }
    }

    /// Whichever of the two is started, and also if the other one is there by
    /// the time that the arguments are examined.
    #[test]
    fn both_paths_of_bubblewrap_count() {
        let help = help_without(&["--size"]);
        for launcher in ["/usr/bin/bwrap", "/run/current-system/sw/bin/bwrap"] {
            let mut direct = Command::new(launcher);
            direct.args(["--clearenv", "--size", "1"]);
            let mut wrapped = Command::new("/usr/bin/prlimit");
            wrapped.args(["--core=0", "--", launcher, "--clearenv", "--size", "1"]);
            for command in [direct, wrapped] {
                assert_eq!(count_arguments(&command, 2), 5, "{command:?}");
                let missing = missing_option(&command, &[], &help);
                assert_eq!(missing, Some(("--size", "0.7.0")), "{command:?}");
            }
        }
        // One from `PATH` never is.
        let other = "/home/user/.nix-profile/bin/bwrap";
        assert!(!BUBBLEWRAP.is(OsStr::new(other)));
    }

    #[test]
    fn only_bwrap_setup_failures_refuse_builds() {
        assert_eq!(
            setup_failure(
                Some(1),
                "bwrap: Can't mount proc on /newroot/proc: Operation not permitted\n"
            ),
            Some("bwrap: Can't mount proc on /newroot/proc: Operation not permitted".into())
        );
        assert_eq!(
            setup_failure(Some(1), ""),
            Some("bwrap exited with status 1".into())
        );
        // The sandbox was set up, but the command could not run in it.
        assert_eq!(
            setup_failure(
                Some(1),
                "bwrap: execvp /usr/bin/true: No such file or directory\n"
            ),
            None
        );
        assert_eq!(setup_failure(Some(0), ""), None);
        assert_eq!(
            setup_failure(Some(127), "true: error while loading shared libraries\n"),
            None
        );
        assert_eq!(setup_failure(None, ""), None);
    }
}
