//! Ends a sandbox whose jdix died while Bubblewrap was still setting it up.
//!
//! `--die-with-parent` kills Bubblewrap's outer process with jdix once that
//! process has asked for it, but the process it starts inside the new
//! namespaces only dies with it once every mount is made. Until then, which
//! takes seconds for a large closure, that process would live on and run the
//! builder to its end. A small shell outside the sandbox waits for the outer
//! process and then kills the inner one, which takes everything in its PID
//! namespace with it.
//!
//! The watcher only adds to `--die-with-parent`. Where it can't run, or if it
//! is killed, a sandbox starts and ends as it does without one. A program that
//! was about to start when jdix died can still run for some milliseconds in its
//! sandbox, until this has ended it.

use super::{ISOLATION, Launcher, MAX_ARGUMENTS, Shell, count_arguments, shell};
use command_fds::{CommandFdExt, FdMapping};
use jdix_core::host_program::{BUBBLEWRAP, HostProgram};
use std::ffi::OsStr;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

/// The pipe with Bubblewrap's status. A POSIX shell only has to accept one
/// digit in a redirection.
const READ_FD: i32 = 6;
const WRITE_FD: i32 = 7;
/// The options a watched Bubblewrap gets. The shell may export variables of
/// its own, so Bubblewrap clears the environment.
const OPTIONS: [&str; 3] = ["--clearenv", "--json-status-fd", "7"];

const SETSID: HostProgram =
    HostProgram::new("/usr/bin/setsid", "/run/current-system/sw/bin/setsid");
/// What [WATCH] starts. Without one of these it kills nothing.
const HEAD: HostProgram = HostProgram::new("/usr/bin/head", "/run/current-system/sw/bin/head");
const READLINK: HostProgram =
    HostProgram::new("/usr/bin/readlink", "/run/current-system/sw/bin/readlink");

/// A script that becomes the program in its arguments, without descriptors
/// that `closed` closes. It passes on none of the variables that shells export:
/// a sandbox can read the first environment of its PID 1, and `PWD` names the
/// directory jdix was started in.
pub(super) fn become_program(closed: &str) -> String {
    format!(
        "unset PWD OLDPWD SHLVL PATH
         [ -z \"$BASH_VERSION\" ] || exec -c \"$@\" {closed}
         exec \"$@\" {closed}"
    )
}

/// Start [WATCH] beside the program and become the program. `$1` is [WATCH],
/// `$2` jdix's process ID. The watcher gets its own session if possible, so a
/// signal to jdix's process group doesn't reach it, and ignores the usual
/// ones until then. Descriptor 5 is this process's own `stat`. The watcher
/// keeps no descriptor that could hold a lock or a namespace. A shell that
/// can't start another process ends, and then its trap starts the program, or
/// goes on without one. Bash first tries for 15 seconds, so without a watcher
/// the program only starts if jdix is still the parent.
fn start(umask: &str, shell: Shell) -> String {
    let shell = shell.join(" ");
    let program = become_program("5<&- 6<&-");
    let setsid = SETSID.path();
    format!(
        r#"
{umask}
run() {{
if [ -z "$!" ] && read -r stat </proc/self/stat; then
  case $stat in "$$ "*") "?" $jdix "*) ;; "$$ "*) trap - EXIT; exit 1;; esac
fi
trap - EXIT HUP INT QUIT TERM
{program}
}}
watch=$1 jdix=$2
shift 2
trap 'run "$@"' EXIT
exec 5</proc/self/stat
trap '' HUP INT QUIT TERM
s={setsid}; [ -x $s ] || s=
$s {shell} -c "$watch" sh "$jdix" "$$" <&6 >/dev/null 2>&1 3<&- 4<&- 6<&- 7<&- 8<&- 9<&- &
run "$@"
"#
    )
}

/// `$1` is jdix's process ID and `$2` the outer Bubblewrap's. The status
/// starts with a line naming the inner process, before the first mount. It
/// ends with the outer process, after an exit code if the sandbox ended first,
/// and then nothing is killed.
///
/// An open `/proc/PID/stat` belongs to one process: once that is gone, reading
/// fails even if another process got its number. So both processes are only
/// killed right after such a read. The inner one's file is the right one if it
/// names a child of the outer process, whose own file can still be read.
///
/// Otherwise the outer process is gone or about to be: its child gets another
/// parent before it shows as a zombie. Or the inner number was reused. Then the
/// process must be in the PID namespace that the status names, whose
/// number may also have been reused, and it must be a watched Bubblewrap
/// without its outer process. No sandbox still in use looks like that. When
/// any of this can't be read, nothing is killed.
///
/// If jdix died before `--die-with-parent` took effect, the outer process
/// lives on with another parent.
const WATCH: &str = r#"
trap '' HUP INT QUIT TERM
jdix=$1 outer=$2 known=
number() {
  n=${line#*"\"$1\""}
  [ "$n" != "$line" ] || exit
  n=${n#"${n%%[0-9]*}"}
  n=${n%%[!0-9]*}
}
read -r line || exit
number child-pid; inner=$n
exec 4<"/proc/$inner/stat" || exit
read -r child <"/proc/$inner/stat" || exit
if read -r stat <&5; then
  [ "${stat%% *}" = "$outer" ] || exit
  case $child in "$inner (bwrap) "?" $outer "*) known=1;; esac
  case ${stat##*) } in
    Z*|?" $jdix "*) ;;
    *) kill -9 "$outer";;
  esac
fi
[ "$known" ] || number pid-namespace
while read -r line; do
  case $line in *'"exit-code"'*) exit;; esac
done
if [ -z "$known" ]; then
  [ "$("$readlink" "/proc/$inner/ns/pid")" = "pid:[$n]" ] || exit
  # Shells drop the zero bytes. Some read thousands of arguments slowly.
  line=$("$head" -c "$length" "/proc/$inner/cmdline")
  case $line in "$start"*) ;; *) exit;; esac
  read -r child <"/proc/$inner/stat" || exit
  case $child in "$inner (bwrap) "*) ;; *) exit;; esac
  child=${child##*) }
  child=${child#* }
  child=${child%% *}
  if [ "$child" != 1 ]; then
    read -r stat <"/proc/$child/stat" || exit
    case $stat in "$child (bwrap) "*) exit;; esac
  fi
fi
read -r child <&4 && kill -9 "$inner"
"#;

/// [WATCH] for a Bubblewrap that was started as `launcher`.
fn watch(launcher: &str) -> String {
    let words = std::iter::once(launcher)
        .chain(OPTIONS)
        .chain([ISOLATION[0]]);
    let start = words.clone().collect::<String>();
    // With the zero byte after each.
    let length = start.len() + words.count();
    let (head, readlink) = (HEAD.in_shell(), READLINK.in_shell());
    format!("start={start} length={length} head={head} readlink={readlink}{WATCH}")
}

/// `sandbox`, which starts Bubblewrap, with `mappings` attached and a watcher
/// beside it if that is possible. The process it starts still becomes
/// Bubblewrap. `more` is as for [count_arguments]. A `build` runs with the umask
/// Nix gives its builders, whatever jdix's own is. Anything else inherits it.
/// On a host without a [shell] there is no watcher, and [super::umask] sets the
/// umask of a build when it starts.
pub(super) fn watched(
    launcher: &Launcher,
    sandbox: Command,
    mut mappings: Vec<FdMapping>,
    more: usize,
    build: bool,
) -> io::Result<Command> {
    let umask = if build { "umask 022" } else { "" };
    let mut command = sandbox;
    let shell = shell();
    if let Some(shell) = shell.filter(|_| can_watch(launcher, &command, more)) {
        let words = || std::iter::once(command.get_program()).chain(command.get_args());
        let launcher = words()
            .find(|word| BUBBLEWRAP.is(word))
            .and_then(OsStr::to_str)
            .unwrap_or_else(|| BUBBLEWRAP.path());
        let mut watched = Command::new(shell[0]);
        watched.env_clear().args(&shell[1..]).args([
            "-c",
            &start(umask, shell),
            "sh",
            &watch(launcher),
        ]);
        watched.arg(std::process::id().to_string());
        let mut found = false;
        for arg in words() {
            watched.arg(arg);
            if !found && BUBBLEWRAP.is(arg) {
                found = true;
                watched.args(OPTIONS);
            }
        }
        agent_bridle_fdguard::deny_inherited_fds(&mut watched);
        let (reader, writer) = io::pipe()?;
        // Bubblewrap's own end can also read, so that it never writes to a
        // pipe without a reader, which would kill it, if the watcher is gone.
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/self/fd/{}", writer.as_raw_fd()))?;
        for (fd, child_fd) in [(reader.into(), READ_FD), (writer.into(), WRITE_FD)] {
            mappings.push(FdMapping {
                parent_fd: fd,
                child_fd,
            });
        }
        command = watched;
    } else if let Some(shell) = shell.filter(|_| build) {
        let mut first = Command::new(shell[0]);
        first
            .env_clear()
            .args(&shell[1..])
            .args(["-c", &format!("{umask}\n{}", become_program("")), "sh"])
            .arg(command.get_program())
            .args(command.get_args());
        agent_bridle_fdguard::deny_inherited_fds(&mut first);
        command = first;
    }
    if !mappings.is_empty() {
        command.fd_mappings(mappings).map_err(io::Error::other)?;
    }
    Ok(command)
}

/// A sandbox that starts without a watcher must not fail with one: the host
/// needs no other program or Bubblewrap version, and a command with no room
/// for [OPTIONS] keeps its arguments. Nor is there one if Bubblewrap gave no
/// answer: the watcher only adds to `--die-with-parent`.
fn can_watch(launcher: &Launcher, command: &Command, more: usize) -> bool {
    launcher.has(OPTIONS[0]) == Some(true)
        && launcher.has(OPTIONS[1]) == Some(true)
        && Path::new("/proc/self/stat").exists()
        && count_arguments(command, more) + OPTIONS.len() <= MAX_ARGUMENTS
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        FORCED, FORCED_SHELL, OpenFiles, bubblewrap_arguments, shell_runs_in_fixtures, starter,
        store_plan,
    };
    use super::super::view::NSENTER;
    use super::super::{
        SHELLS, Workspace, can_run, go_vendor_command, launcher_path, program_command,
    };
    use super::*;
    use crate::{LocalObject, StorePlan};
    use rustix::process::{
        Pid, PidfdFlags, Signal, WaitOptions, kill_process, kill_process_group, pidfd_open,
        pidfd_send_signal,
    };
    use std::any::Any;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::os::fd::OwnedFd;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdout, Stdio};
    use std::time::{Duration, Instant};

    const SHELL: &str = "/bin/sh";
    const TASK: &str = "JDIX_TEST_KILLED_SANDBOX";
    /// Precedes what [waits_for_jdix] prints, unlike the test harness.
    const MARK: &str = "JDIX_TEST_NUMBER=";
    /// Closures below and above what Bubblewrap mounts one by one.
    const SMALL: usize = 1200;
    const LARGE: usize = 3100;

    fn plan(root: &Path, count: usize, script: &str) -> StorePlan {
        let mut plan = store_plan("unused");
        plan.closure.clear();
        for index in 0..count {
            let name = format!("{index:032}-dir");
            let path = root.join("objects").join(&name);
            fs::create_dir_all(&path).unwrap();
            let object = LocalObject {
                store_path: format!("/nix/store/{name}"),
                nar_hash: String::new(),
                path,
                references: Default::default(),
            };
            plan.closure.insert(name, object);
        }
        plan.sandbox_paths = ["/usr", "/bin", "/lib", "/lib64"]
            .into_iter()
            .filter(|path| Path::new(path).exists())
            .map(|path| (path.into(), path.into()))
            .collect();
        plan.builder = "/bin/sh".into();
        plan.args = vec!["-c".into(), script.into()];
        plan.env = [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into();
        for dir in ["store", "build", "etc"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        StorePlan::write_etc(&root.join("etc")).unwrap();
        plan
    }

    /// The object that a sandboxed app starts from here.
    fn first_object(plan: &StorePlan) -> &LocalObject {
        plan.closure.values().next().unwrap()
    }

    fn build(root: &Path, count: usize, script: &str) -> Command {
        plan(root, count, script)
            .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
            .unwrap()
    }

    /// Run by [Jdix::start] as the parent of the process in place of jdix,
    /// like a user's shell. It prints that process's number, and its signal
    /// once it is dead.
    ///
    /// It also becomes the parent of what that process leaves behind. If all of
    /// a process group lost its parents in the session, the kernel would send
    /// HUP and CONT to a stopped sandbox in there, with or without a watcher.
    /// So this process stays in the session, but outside of their groups.
    #[test]
    #[ignore = "a helper process of the tests below"]
    fn waits_for_jdix() {
        use std::io::Write;
        if std::env::var_os(TASK).is_none() {
            return;
        }
        let print = |number: i32| {
            let mut stdout = io::stdout();
            writeln!(stdout, "{MARK}{number}").unwrap();
            stdout.flush().unwrap();
        };
        let own = Pid::from_raw(std::process::id() as i32);
        rustix::process::set_child_subreaper(own).unwrap();
        let mut jdix = helper("runs_until_killed")
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        print(jdix.id() as i32);
        print(jdix.wait().unwrap().signal().unwrap_or(0));
        // Wait for the others too, until none is left.
        while rustix::process::wait(WaitOptions::empty()).is_ok() {}
    }

    fn helper(test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "--ignored"])
            .arg(format!("sandbox::bwrap::watch::tests::{test}"))
            .stderr(Stdio::null());
        command
    }

    /// Run by [waits_for_jdix] in its own process, in place of jdix. What the
    /// sandbox prints shows whether it got to its command: the script prints
    /// a word, and Bubblewrap names an executable that isn't there.
    #[test]
    #[ignore = "a helper process of the tests below"]
    fn runs_until_killed() {
        let Ok(task) = std::env::var(TASK) else {
            return;
        };
        let [kind, count, root] = task.splitn(3, ' ').collect::<Vec<_>>()[..] else {
            panic!("{task}");
        };
        let (root, count) = (Path::new(root), count.parse().unwrap());
        let (kind, way) = kind.split_once('/').unwrap_or((kind, ""));
        FORCED.set(Some(way == "view"));
        let mut plan = plan(root, count, "echo started; exec sleep 300");
        let (mut command, held) = sandbox(kind, root, &mut plan);
        let log = fs::File::create(root.join("log")).unwrap();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        // Vendoring waits for its release here, which never comes.
        let _ = match kind {
            "build" => super::super::start_build(command).unwrap().child.wait(),
            _ => command.spawn().unwrap().wait(),
        };
        drop(held);
    }

    /// The command that runs `plan` as a `kind` of sandbox, and what must stay
    /// until it ended.
    fn sandbox(kind: &str, root: &Path, plan: &mut StorePlan) -> (Command, Box<dyn Any>) {
        let objects: Vec<_> = plan.closure.values().cloned().collect();
        match kind {
            "build" => {
                let [store, build, etc] = ["store", "build", "etc"].map(|dir| root.join(dir));
                (plan.isolate(&store, &build, &etc).unwrap(), Box::new(()))
            }
            "shell" => {
                let script = std::mem::replace(&mut plan.args, vec!["-c".into()]).remove(1);
                let checkout = Workspace::ReadOnly(fs::File::open(root).unwrap().into());
                let made = plan.dev_command(
                    &root.join("etc"),
                    Some(&checkout),
                    Default::default(),
                    None,
                    1,
                );
                let (mut command, lower) = made.unwrap();
                command.arg(script);
                (command, Box::new(lower))
            }
            "program" => {
                let executable = Path::new(&objects[0].store_path).join("started");
                let command = program_command(&executable, &objects, &["x"]).unwrap();
                (command, Box::new(()))
            }
            "vendor" => {
                let env = crate::closure::GoVendorEnv {
                    root: Path::new("/tool"),
                    arch: "amd64",
                    cgo: "0",
                };
                let (command, mount) = go_vendor_command(
                    Path::new("/started"),
                    &objects,
                    (root, root),
                    root,
                    &env,
                    crate::GoVendorLimits::default(),
                )
                .unwrap();
                (command, Box::new(mount))
            }
            _ => panic!("{kind}"),
        }
    }

    fn unavailable() -> bool {
        let unavailable = crate::check_sandbox().is_err() || !shell_runs_in_fixtures();
        if unavailable {
            eprintln!("skipped: no sandbox here");
        }
        unavailable
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn read(pid: u32, file: &str) -> String {
        let text = fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        String::from_utf8_lossy(&text).replace('\0', " ")
    }

    fn all() -> Vec<u32> {
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }

    fn send(pid: u32, signal: Signal) {
        let _ = kill_process(Pid::from_raw(pid as i32).unwrap(), signal);
    }

    fn children(pid: u32) -> Vec<u32> {
        read(pid, &format!("task/{pid}/children"))
            .split_whitespace()
            .filter_map(|pid| pid.parse().ok())
            .collect()
    }

    /// A process that is killed when a test is done with it, or panics. The
    /// descriptor belongs to this one process, even if its number is reused.
    struct Guard {
        pid: u32,
        fd: OwnedFd,
    }

    impl Guard {
        /// None if the process is gone.
        fn new(pid: u32) -> Option<Self> {
            let id = Pid::from_raw(pid as i32)?;
            let fd = pidfd_open(id, PidfdFlags::empty()).ok()?;
            Some(Self { pid, fd })
        }

        fn send(&self, signal: Signal) {
            let _ = pidfd_send_signal(&self.fd, signal);
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.send(Signal::KILL);
        }
    }

    /// The same for a child, which it also waits for.
    struct ChildGuard(Child);

    impl ChildGuard {
        fn end(&mut self) {
            let _ = self.0.kill();
            self.0.wait().unwrap();
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Whether `pid` has ended, also if nothing has waited for it yet.
    fn ended(pid: u32) -> bool {
        let stat = read(pid, "stat");
        stat.is_empty() || stat.contains(") Z ")
    }

    /// Stop `pid`. It may have ended instead.
    fn stop(pid: u32) {
        send(pid, Signal::STOP);
        wait_until("not stopped", || {
            ended(pid) || read(pid, "stat").contains(") T ")
        });
    }

    /// Stop the inner process of the Bubblewrap `outer` while it mounts
    /// things, so that its program can't start however late a test gets to
    /// its next step. None if that came too late, see [until_caught].
    ///
    /// Killed a moment earlier, before it names its inner process, the outer
    /// one can leave that waiting forever, without a watcher or with one.
    fn hold(outer: u32) -> Option<Guard> {
        let mounts = |pid| read(pid, "mountinfo").contains("newroot");
        let mut inner = None;
        wait_until("no mounts", || {
            inner = children(outer)
                .into_iter()
                .find(|pid| read(*pid, "comm") == "bwrap\n");
            ended(outer) || inner.is_some_and(|pid| mounts(pid) || !children(pid).is_empty())
        });
        let inner = inner?;
        stop(inner);
        // The program would be its child.
        if mounts(inner) && children(inner).is_empty() {
            return Guard::new(inner);
        }
        send(inner, Signal::CONT);
        None
    }

    /// Wait until the process from [hold] was killed. If nothing does that, it
    /// goes on, and the program shows that it does.
    fn release(inner: &Guard) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ended(inner.pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(200));
        }
        inner.send(Signal::CONT);
    }

    /// Repeat `round` until it caught the moment it tests.
    fn until_caught<T>(what: &str, mut round: impl FnMut() -> Option<T>) -> T {
        const ROUNDS: usize = 20;
        (0..ROUNDS)
            .find_map(|_| round())
            .unwrap_or_else(|| panic!("{what}: came too late in all {ROUNDS} rounds"))
    }

    /// The process that a test kills, and its files.
    struct Jdix {
        root: tempfile::TempDir,
        process: Guard,
        numbers: BufReader<ChildStdout>,
        /// Dropped last, so that it takes over what is still there.
        _parent: ChildGuard,
    }

    impl Jdix {
        fn start(kind: &str, count: usize) -> Self {
            let root = tempfile::tempdir().unwrap();
            let task = format!("{kind} {count} {}", root.path().display());
            let parent = helper("waits_for_jdix")
                .env(TASK, task)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut parent = ChildGuard(parent);
            let mut numbers = BufReader::new(parent.0.stdout.take().unwrap());
            let process = Guard::new(Self::number(&mut numbers)).unwrap();
            Self {
                root,
                process,
                numbers,
                _parent: parent,
            }
        }

        /// The next number that [waits_for_jdix] prints.
        fn number(numbers: &mut impl BufRead) -> u32 {
            let mut line = String::new();
            while !line.contains(MARK) {
                line.clear();
                let read = numbers.read_line(&mut line).unwrap();
                assert!(read > 0, "the parent of jdix ended");
            }
            let (_, number) = line.trim_end().split_once(MARK).unwrap();
            number.parse().unwrap()
        }

        /// The process jdix started that becomes Bubblewrap's outer one.
        fn sandbox(&self) -> Option<u32> {
            self.started(|pid| read(pid, "cmdline").contains("--json-status-fd"))
        }

        /// The process that jdix started and `is` describes.
        fn started(&self, is: impl Fn(u32) -> bool) -> Option<u32> {
            let mut threads = fs::read_dir(format!("/proc/{}/task", self.process.pid)).ok()?;
            threads.find_map(|thread| {
                fs::read_to_string(thread.ok()?.path().join("children"))
                    .ok()?
                    .split_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                    .find(|pid| is(*pid))
            })
        }

        /// The processes of the sandbox and its preparation: they name the
        /// test's directory in their arguments or their own mounts.
        fn processes(&self) -> Vec<String> {
            let root = self.root.path().to_str().unwrap();
            all()
                .into_iter()
                .filter(|pid| {
                    ["cmdline", "mountinfo"]
                        .iter()
                        .any(|f| read(*pid, f).contains(root))
                })
                .map(|pid| format!("{pid} {}", read(pid, "comm").trim()))
                .collect()
        }

        /// Kill jdix, do `then` once it is dead and check that no process
        /// stays. Returns whether the sandbox got to its command.
        fn end(mut self, signal: Signal, group: bool, then: impl FnOnce()) -> bool {
            let pid = Pid::from_raw(self.process.pid as i32).unwrap();
            if group {
                kill_process_group(pid, signal).unwrap();
            } else {
                kill_process(pid, signal).unwrap();
            }
            assert_eq!(Self::number(&mut self.numbers), signal.as_raw() as u32);
            then();
            let mut left = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                left = self.processes();
                if left.is_empty() {
                    let log = fs::read_to_string(self.root.path().join("log"));
                    return log.unwrap_or_default().contains("started");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the sandbox outlived jdix: {left:?}");
        }
    }

    /// Whether the closure is mounted one by one, or through a view.
    fn sizes(kind: &str) -> &'static [usize] {
        // Vendoring has no view: its closure is small.
        let view = Path::new(NSENTER.path()).exists();
        if kind == "build/view" {
            if view { &[SMALL] } else { &[] }
        } else if kind == "vendor" || !view {
            &[SMALL]
        } else {
            &[SMALL, LARGE]
        }
    }

    /// A build starts either way with [SMALL] paths.
    const KINDS: [&str; 5] = ["build", "build/view", "shell", "program", "vendor"];

    #[test]
    fn no_sandbox_starts_once_jdix_died_while_it_was_mounted() {
        if unavailable() {
            return;
        }
        // A closed terminal sends HUP to jdix's whole process group.
        let signals = [
            (Signal::KILL, false),
            (Signal::TERM, false),
            (Signal::HUP, true),
            (Signal::KILL, true),
        ];
        for kind in KINDS {
            for &count in sizes(kind) {
                for (signal, group) in signals {
                    let round = format!("{kind} {count} {signal:?} {group}");
                    let ran = until_caught(&round, || {
                        let jdix = Jdix::start(kind, count);
                        let mut sandbox = None;
                        wait_until("no sandbox", || {
                            sandbox = jdix.sandbox();
                            sandbox.is_some()
                        });
                        let inner = hold(sandbox?);
                        let ran = jdix.end(signal, group, || {
                            inner.as_ref().inspect(|inner| release(inner));
                        });
                        inner.map(|_| ran)
                    });
                    assert!(!ran, "{round}");
                }
            }
        }
    }

    #[test]
    fn no_sandbox_starts_once_jdix_died_before_bubblewrap() {
        if unavailable() {
            return;
        }
        for kind in KINDS {
            for &count in sizes(kind) {
                // Stop the process before it becomes Bubblewrap, which only
                // then asks to die with jdix.
                // That takes a millisecond, so try until it works.
                let deadline = Instant::now() + Duration::from_secs(60);
                loop {
                    assert!(Instant::now() < deadline, "{kind} {count}: never caught");
                    let jdix = Jdix::start(kind, count);
                    let sandbox = loop {
                        assert!(Instant::now() < deadline, "{kind} {count}: no sandbox");
                        if let Some(pid) = jdix.sandbox() {
                            break pid;
                        }
                    };
                    let _guard = Guard::new(sandbox);
                    stop(sandbox);
                    let stopped = !ended(sandbox) && read(sandbox, "comm") != "bwrap\n";
                    let mut inner = None;
                    if !stopped {
                        send(sandbox, Signal::CONT);
                        inner = hold(sandbox);
                    }
                    let ran = jdix.end(Signal::KILL, false, || {
                        if stopped {
                            send(sandbox, Signal::CONT);
                            // The watcher may be faster than this.
                            inner = hold(sandbox);
                        }
                        inner.as_ref().inspect(|inner| release(inner));
                    });
                    // If it wasn't held, its program may have been about to
                    // start when the watcher ended it.
                    assert!(!ran || inner.is_none(), "{kind} {count}");
                    if stopped && !ran {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn nothing_stays_if_jdix_dies_while_a_view_is_mounted() {
        if unavailable() || sizes("build").len() == 1 {
            return;
        }
        for (kind, count) in [
            ("build", LARGE),
            ("build/view", SMALL),
            ("shell", LARGE),
            ("program", LARGE),
        ] {
            let ran = until_caught(kind, || {
                let jdix = Jdix::start(kind, count);
                let is_mount = |pid| read(pid, "comm") == "mount\n";
                let mut mount = None;
                wait_until("no mount", || {
                    mount = jdix.started(is_mount);
                    mount.is_some() || jdix.sandbox().is_some() || ended(jdix.process.pid)
                });
                // jdix waits for it before it starts the sandbox.
                let mount = mount.and_then(Guard::new).filter(|mount| {
                    stop(mount.pid);
                    !ended(mount.pid)
                });
                let ran = jdix.end(Signal::KILL, false, || {
                    mount.as_ref().inspect(|mount| mount.send(Signal::CONT));
                });
                mount.map(|_| ran)
            });
            assert!(!ran, "{kind}");
        }
    }

    #[test]
    fn a_running_command_ends_with_jdix() {
        if unavailable() {
            return;
        }
        for kind in ["build", "build/view", "shell"] {
            for &count in sizes(kind) {
                let jdix = Jdix::start(kind, count);
                let log = jdix.root.path().join("log");
                wait_until("never started", || {
                    fs::read_to_string(&log).is_ok_and(|text| text.contains("started"))
                });
                assert!(jdix.end(Signal::KILL, false, || {}));
            }
        }
    }

    /// The watcher of the sandbox that `outer` started.
    fn watcher(outer: u32) -> Option<u32> {
        let outer = outer.to_string();
        all().into_iter().find(|pid| {
            let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let args: Vec<_> = line.split(|byte| *byte == 0).collect();
            args.get(2) == Some(&watch(launcher_path()).as_bytes())
                && args.get(5) == Some(&outer.as_bytes())
        })
    }

    /// `command` with another program in place of [SHELL] in both places.
    fn with_shell(command: &Command, shell: &Path) -> Command {
        let mut other = Command::new(shell);
        other.env_clear();
        for arg in command.get_args() {
            other.arg(arg.to_str().unwrap().replace(
                "/bin/sh -c \"$watch\"",
                &format!("{} -c \"$watch\"", shell.display()),
            ));
        }
        agent_bridle_fdguard::deny_inherited_fds(&mut other);
        other
    }

    /// Shells that may be `/bin/sh`, under that name where it matters.
    fn shells(tools: &Path) -> Vec<PathBuf> {
        let link = |name: &str, target: &str| {
            let path = tools.join(name).join("sh");
            fs::create_dir(tools.join(name)).unwrap();
            std::os::unix::fs::symlink(target, &path).unwrap();
            path
        };
        let mut shells = vec!["/bin/dash".into(), "/bin/bash".into()];
        shells.push(link("bash", "/bin/bash"));
        shells.push(link("busybox", "/usr/bin/busybox"));
        shells.retain(|shell: &PathBuf| {
            let exists = shell.exists();
            if !exists {
                eprintln!("skipped: no {}", shell.display());
            }
            exists
        });
        shells
    }

    /// `command`, made by [watched], with a status pipe, for another shell.
    fn attach(command: &mut Command) {
        let (reader, writer) = io::pipe().unwrap();
        // As in [watched].
        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/self/fd/{}", writer.as_raw_fd()))
            .unwrap();
        let fds = [(reader.into(), READ_FD), (writer.into(), WRITE_FD)];
        let fds = fds.map(|(parent_fd, child_fd)| FdMapping {
            parent_fd,
            child_fd,
        });
        let mut fds = Vec::from(fds);
        fds.extend(filter(command));
        command.fd_mappings(fds).unwrap();
    }

    /// The filter's program, if `command` names its descriptor.
    fn filter(command: &Command) -> Option<FdMapping> {
        command
            .get_args()
            .any(|arg| arg == "--seccomp")
            .then(|| super::super::filter::mapping().unwrap())
    }

    #[test]
    fn a_sandbox_shows_no_trace_of_its_watcher() {
        if unavailable() || !crate::test_support::alone() {
            return;
        }
        // Whatever starts the tests can leave more files open, as happened with
        // these two in a release job.
        let null = fs::File::open("/dev/null").unwrap();
        let _files = [142, 145].map(|number| {
            let file = rustix::io::fcntl_dupfd_cloexec(&null, number).unwrap();
            rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
            file
        });
        let root = tempfile::tempdir().unwrap();
        // What the command and PID 1 show, without counters and addresses.
        // The shell lists the processes itself: a program that did would be in
        // the list, and so would the next one of a pipeline, but only if it had
        // been started by then.
        let script = "env | sort; ls /proc/self/fd; \
                      for p in /proc/[0-9]*; do read -r name <$p/comm; echo $p $name; done; \
                      trap; cat; \
                      for p in 1 self; do \
                      grep -Ev 'ctxt|^Vm|^Rss|^Cpus|^Mems' /proc/$p/status; \
                      tr '\\0' '\\n' </proc/$p/environ; echo; cat /proc/$p/limits; \
                      cut -d' ' -f1-8 /proc/$p/stat; cat /proc/$p/oom_score_adj; done; \
                      for f in cwd root exe fd/0 fd/1 fd/2 fd/3 fd/4 fd/5 fd/6 fd/7; do \
                      echo $f $(readlink /proc/1/$f | sed 's@pipe:.*@pipe@'); done; ls /proc/1/fd; \
                       \
                      tr '\\0' '\\n' </proc/1/cmdline; exit 7";
        let first = build(root.path(), 10, script);
        assert_eq!(first.get_program(), SHELL);
        assert_eq!(starter(&first), launcher_path());
        let mut plain = Command::new(SHELL);
        plain
            .args(["-c", "umask 022; exec env -i \"$@\"", "sh", launcher_path()])
            .args(bubblewrap_arguments(&first));
        // As jdix does.
        agent_bridle_fdguard::deny_inherited_fds(&mut plain);
        let program = filter(&plain);
        plain.fd_mappings(program.into_iter().collect()).unwrap();
        let run = |mut command: Command| {
            let input = root.path().join("input");
            fs::write(&input, "input").unwrap();
            let input = fs::File::open(input).unwrap();
            let output = command.stdin(input).output().unwrap();
            assert_eq!(output.status.code(), Some(7), "{output:?}");
            (
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        let expected = run(plain);
        // Nothing but Bubblewrap's PID 1 and the command, then the input.
        let processes = "\n/proc/1 bwrap\n/proc/2 sh\ninput";
        assert!(expected.0.contains(processes), "{}", expected.0);
        // Only Bubblewrap's own arguments differ, as `/proc/1/cmdline` shows.
        let launcher = launcher_path();
        let options = format!("{launcher}\n{}\n", OPTIONS.join("\n"));
        let check = |command: Command, name: &str| {
            let (stdout, stderr) = run(command);
            assert!(stdout.contains(&options), "{name}: {stdout}");
            let stdout = stdout.replace(&options, &format!("{launcher}\n"));
            assert_eq!((stdout, stderr), expected, "{name}");
        };
        let tools = tempfile::tempdir().unwrap();
        for shell in shells(tools.path()) {
            let mut command = with_shell(&first, &shell);
            attach(&mut command);
            check(command, shell.to_str().unwrap());
        }
        check(first, SHELL);
    }

    /// A program that uses jdix can have files open that its children inherit,
    /// and so can another thread of it at any moment.
    #[test]
    fn no_sandbox_gets_a_file_that_jdix_has_open() {
        if unavailable() || !crate::test_support::alone() {
            return;
        }
        // Bubblewrap's PID 1 also keeps an eventfd of its own.
        let script = "ls /proc/$$/fd; readlink /proc/1/fd/* | grep -v eventfd | sed 's/:.*//'; \
                      echo done; exec sleep 300";
        let expected = "0\n1\n2\n/dev/null\npipe\n/dev/null\ndone\n";
        // Without the guard the same file does arrive.
        let mut open = OpenFiles::new();
        let mut child = Command::new("/bin/sleep").arg("300").spawn().unwrap();
        assert!(!open.only_here(1));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(open.only_here(60));

        // An app has no shell, so it gets a program that needs no other file.
        let tools = tempfile::tempdir().unwrap();
        let source = tools.path().join("lists.c");
        let lists = tools.path().join("lists");
        let code = "#include <fcntl.h>\n#include <stdio.h>\n#include <unistd.h>\n\
                    int main(void) { for (int fd = 0; fd < 1024; fd++) \
                    if (fcntl(fd, F_GETFD) != -1) printf(\"%d\\n\", fd); \
                    puts(\"done\"); fflush(stdout); pause(); }\n";
        fs::write(&source, code).unwrap();
        let mut compiler = Command::new("cc");
        compiler.arg("-static").arg(&source).arg("-o").arg(&lists);
        let compiled = compiler.status().is_ok_and(|status| status.success());

        let views = if sizes("build").len() == 1 { 1 } else { 2 };
        let kinds = [
            "build",
            "no shell",
            "shell",
            "program",
            "vendor",
            "unwatched",
            "umask",
        ];
        for kind in kinds {
            // A host without a shell has no views.
            let views = if kind == "no shell" { 1 } else { views };
            FORCED_SHELL.set((kind == "no shell").then_some(None));
            for view in [false, true].into_iter().take(views) {
                let case = format!("{kind} {view}");
                let root = tempfile::tempdir().unwrap();
                FORCED.set(Some(view));
                let mut plan = plan(root.path(), 10, script);
                if kind == "program" {
                    if !compiled {
                        eprintln!("skipped: {case}, as cc links no static program here");
                        continue;
                    }
                    fs::copy(&lists, first_object(&plan).path.join("started")).unwrap();
                }
                let mut open = OpenFiles::new();
                let (mut command, held) = if !["unwatched", "umask"].contains(&kind) {
                    let kind = if kind == "no shell" { "build" } else { kind };
                    sandbox(kind, root.path(), &mut plan)
                } else {
                    let mut command = super::super::sandbox_command();
                    for dir in ["/usr", "/bin", "/lib", "/lib64"] {
                        command.args(["--ro-bind-try", dir, dir]);
                    }
                    command.args(["--", "/bin/sh", "-c", script]);
                    let silent = Launcher { help: None };
                    let build = kind == "umask";
                    let command = super::watched(&silent, command, Vec::new(), 0, build);
                    (command.unwrap(), Box::new(()) as Box<dyn Any>)
                };
                if view && ["build", "shell", "program"].contains(&kind) {
                    assert_eq!(starter(&command), NSENTER.path(), "{case}");
                }
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut started = super::super::start_build(command).unwrap();
                let child = &mut started.child;
                assert!(open.only_here(60), "{case}: a process has the file");
                // Vendoring waits for its release here, which never comes.
                if kind == "vendor" {
                    assert!(child.try_wait().unwrap().is_none(), "{case}");
                } else {
                    let program = "0\n1\n2\ndone\n";
                    let expected = if kind == "program" { program } else { expected };
                    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                    let mut text = String::new();
                    while !text.ends_with("done\n") {
                        text += &(lines.next().expect(&case).unwrap() + "\n");
                    }
                    assert_eq!(text, expected, "{case}");
                }
                let _ = child.kill();
                child.wait().unwrap();
                drop(held);
            }
        }
        FORCED.set(None);
        FORCED_SHELL.set(None);
    }

    #[test]
    fn no_shell_runs_the_users_startup_file() {
        if unavailable() {
            return;
        }
        // Without a watcher no shell comes before a development shell.
        if !can_watch(&Launcher::ask(), &Command::new(launcher_path()), 0) {
            eprintln!("skipped: no watcher here");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mark = root.path().join("mark");
        fs::write(root.path().join(".bashrc"), ": >\"$HOME/mark\"\n").unwrap();
        // Whether the file ran, with a socket as input as under Node.
        let runs_it = |command: &mut Command| {
            let (input, _other) = std::os::unix::net::UnixStream::pair().unwrap();
            let output = command
                .env("HOME", root.path())
                .stdin(std::os::fd::OwnedFd::from(input))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            (fs::remove_file(&mark).is_ok(), output.stdout)
        };
        let plan = plan(root.path(), 3, "echo started");
        let objects: Vec<_> = plan.closure.values().cloned().collect();
        for shell in SHELLS {
            if !can_run(shell[0]) {
                continue;
            }
            if shell[0].ends_with("bash") {
                let mut bash = Command::new(shell[0]);
                if !runs_it(bash.env_clear().args(["-c", ":"])).0 {
                    eprintln!("skipped: {} never runs the file", shell[0]);
                    continue;
                }
            }
            FORCED_SHELL.set(Some(Some(shell)));
            for view in [false, true] {
                FORCED.set(Some(view));
                let made =
                    plan.dev_command(&root.path().join("etc"), None, Default::default(), None, 1);
                let (mut dev, _lower) = made.unwrap();
                let program = program_command(Path::new("/x"), &objects, &["x"]).unwrap();
                let (ran, output) = runs_it(&mut dev);
                assert_eq!(output, b"started\n");
                assert!(!ran, "{shell:?} {view}");
                for command in [&dev, &program] {
                    // The ones inside find the file through the user database.
                    let mut args = std::iter::once(command.get_program())
                        .chain(command.get_args())
                        .take_while(|arg| *arg != OsStr::new(launcher_path()));
                    let mut shells = 0;
                    while let Some(arg) = args.next() {
                        if arg == shell[0] {
                            shells += 1;
                            for option in &shell[1..] {
                                assert_eq!(args.next().unwrap(), *option);
                            }
                        }
                    }
                    let script = command
                        .get_args()
                        .nth(shell.len())
                        .unwrap()
                        .to_str()
                        .unwrap();
                    assert!(script.contains(&format!("$s {} -c", shell.join(" "))));
                    let used = command.get_args().any(|arg| arg == NSENTER.path());
                    assert_eq!(shells, 1 + usize::from(used));
                    // A host may refuse a view, which is then left out.
                    assert!(view || !used);
                }
            }
        }
    }

    #[test]
    fn the_first_environment_of_a_large_sandbox_is_empty() {
        if unavailable() || sizes("build").len() == 1 {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut command = build(root.path(), LARGE, "wc -c </proc/1/environ");
        assert_eq!(starter(&command), NSENTER.path());
        let output = command.output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "0");
    }

    #[test]
    fn a_shell_that_cannot_fork_still_starts_the_program() {
        let tools = tempfile::tempdir().unwrap();
        for shell in shells(tools.path()) {
            // Bash tries again for 15 seconds, but doesn't give up then.
            if fs::canonicalize(&shell).unwrap().ends_with("bash") {
                continue;
            }
            // Root has no such limit, and is not what this tests.
            if rustix::process::geteuid().is_root() || !Path::new("/usr/bin/prlimit").exists() {
                return;
            }
            // Without a watcher it must not start if jdix ended meanwhile.
            for (jdix, expected) in [(std::process::id(), "[a b][c]"), (1, "")] {
                let mut command = Command::new("/usr/bin/prlimit");
                command.args(["--nproc=1", "--"]).arg(&shell);
                command.args([
                    "-c",
                    &start("", &[SHELL]),
                    "sh",
                    &watch(launcher_path()),
                    &jdix.to_string(),
                ]);
                command.args(["/usr/bin/printf", "[%s]", "a b", "c"]);
                attach(&mut command);
                let output = command.output().unwrap();
                assert_eq!(output.stdout, expected.as_bytes(), "{shell:?} {output:?}");
                assert_eq!(output.status.success(), jdix != 1);
            }
        }
    }

    /// The outer process as a [late_watcher] finds it.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Outer {
        Gone,
        /// Its child already has another parent, but it isn't a zombie yet.
        Ending,
        /// The same, and jdix ended first.
        Orphan,
    }

    /// Run [WATCH] for a sandbox whose status holds `status`. A `sleep`
    /// stands in for the outer process, so the kernel's order of events
    /// doesn't matter.
    fn late_watcher(shell: &Path, status: &str, state: Outer) {
        use std::io::Write;
        let stand_in = Command::new("/usr/bin/sleep").arg("300").spawn();
        let mut stand_in = ChildGuard(stand_in.unwrap());
        let outer = stand_in.0.id();
        let stat = fs::File::open(format!("/proc/{outer}/stat")).unwrap();
        if state == Outer::Gone {
            stand_in.end();
        }
        let jdix = match state {
            Outer::Orphan => 1,
            _ => std::process::id(),
        };
        let (reader, mut writer) = io::pipe().unwrap();
        writeln!(writer, "{status}").unwrap();
        drop(writer);
        let mut command = Command::new(shell);
        command.args([
            "-c",
            &watch(launcher_path()),
            "sh",
            &jdix.to_string(),
            &outer.to_string(),
        ]);
        command.stdin(reader).stderr(Stdio::null());
        let fds = vec![FdMapping {
            parent_fd: stat.into(),
            child_fd: 5,
        }];
        command.fd_mappings(fds).unwrap();
        command.status().unwrap();
        // Only one that lost jdix is killed too.
        if state == Outer::Orphan {
            wait_until("the outer process stays", || {
                stand_in.0.try_wait().unwrap().is_some()
            });
        }
        let ended = stand_in.0.try_wait().unwrap().is_some();
        assert_eq!(ended, state != Outer::Ending, "{shell:?} {state:?}");
    }

    /// A late watcher recognizes Bubblewrap by how its command starts, which
    /// depends on the path.
    #[test]
    fn a_watcher_knows_bubblewrap_at_either_path() {
        for launcher in ["/usr/bin/bwrap", "/run/current-system/sw/bin/bwrap"] {
            let script = watch(launcher);
            let words = [
                launcher,
                "--clearenv",
                "--json-status-fd",
                "7",
                "--die-with-parent",
            ];
            let command = words.map(|word| format!("{word}\0")).concat();
            let expected = format!("start={} length={} ", words.concat(), command.len());
            assert!(script.starts_with(&expected), "{script}");
        }
    }

    #[test]
    fn a_late_watcher_only_kills_a_sandbox_without_its_outer_process() {
        if unavailable() {
            return;
        }
        let tools = tempfile::tempdir().unwrap();
        let states = [Outer::Gone, Outer::Ending, Outer::Orphan];
        let cases = shells(tools.path())
            .into_iter()
            .flat_map(|shell| states.map(|state| (shell.clone(), state)));
        for (shell, state) in cases {
            let late_watcher = |shell, status: &str| late_watcher(shell, status, state);
            let root = tempfile::tempdir().unwrap();
            FORCED.set(Some(false));
            let command = build(root.path(), SMALL, "echo started; exec sleep 300");
            let start = |dir: &str| {
                // Without a watcher of its own, but with its arguments.
                let mut other = Command::new(launcher_path());
                other.env_clear().args(OPTIONS);
                let store = root.path().join(dir);
                fs::create_dir(&store).unwrap();
                let old = root.path().join("store");
                other.args(bubblewrap_arguments(&command).into_iter().map(|arg| {
                    if Path::new(arg) == old {
                        store.as_os_str()
                    } else {
                        OsStr::new(arg)
                    }
                }));
                let status = fs::File::create(root.path().join("status")).unwrap();
                other
                    .fd_mappings(vec![FdMapping {
                        parent_fd: status.into(),
                        child_fd: WRITE_FD,
                    }])
                    .unwrap();
                other.stdout(Stdio::null());
                let child = ChildGuard(other.spawn().unwrap());
                let mut line = String::new();
                wait_until("no status", || {
                    line = fs::read_to_string(root.path().join("status")).unwrap();
                    line.ends_with('\n')
                });
                (child, line.trim_end().to_owned())
            };
            let pid = |line: &str| -> u32 {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["child-pid"].as_u64().unwrap() as u32
            };
            let alive = |pid| !ended(pid);

            // Its numbers were reused by a sandbox that is in use.
            let mut round = 0;
            let (mut child, line, inner) = until_caught("a held sandbox", || {
                round += 1;
                let (child, line) = start(&format!("used{round}"));
                hold(child.0.id()).map(|inner| (child, line, inner))
            });
            assert_eq!(inner.pid, pid(&line));
            late_watcher(&shell, &line);
            assert!(alive(pid(&line)), "{shell:?}");
            child.end();
            // It ended before, or its number names another namespace.
            late_watcher(&shell, &format!("{line}\n{{ \"exit-code\": 0 }}"));
            late_watcher(
                &shell,
                &line.replace("\"pid-namespace\": ", "\"pid-namespace\": 1"),
            );
            late_watcher(&shell, &line.replace("pid-namespace", "other"));
            assert!(alive(pid(&line)), "{shell:?}");
            // The one it is looking for.
            late_watcher(&shell, &line);
            wait_until("the sandbox stays", || !alive(pid(&line)));
        }
    }

    #[test]
    fn a_sandbox_ends_as_usual_without_its_watcher() {
        if unavailable() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let script = "echo started; read -r _; exit 7";
        let mut command = build(root.path(), 10, script);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = [0; 8];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut line).unwrap();
        let mut found = None;
        wait_until("no watcher", || {
            found = watcher(child.id());
            found.is_some()
        });
        let watcher = found.unwrap();
        send(watcher, Signal::KILL);
        wait_until("the watcher lives", || ended(watcher));
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn the_watcher_works_in_every_common_shell() {
        if unavailable() {
            return;
        }
        let tools = tempfile::tempdir().unwrap();
        for shell in shells(tools.path()) {
            // Killing only the outer process while its parent lives is what
            // the watcher sees when jdix dies during the mounts.
            until_caught(shell.to_str().unwrap(), || {
                let root = tempfile::tempdir().unwrap();
                FORCED.set(Some(false));
                let command = build(root.path(), SMALL, "echo started > /build/started");
                let mut command = with_shell(&command, &shell);
                attach(&mut command);
                let mut child = ChildGuard(command.spawn().unwrap());
                drop(command);
                let inner = hold(child.0.id());
                child.end();
                inner.as_ref().inspect(|inner| release(inner));
                let name = root.path().to_str().unwrap();
                wait_until("the sandbox stays", || {
                    !all()
                        .into_iter()
                        .any(|pid| read(pid, "cmdline").contains(name))
                });
                let ran = root.path().join("build/started").exists();
                assert!(!ran || inner.is_none(), "{shell:?}");
                inner
            });
        }
    }
}
