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
//! is killed, a sandbox starts and ends as it does without one.

use super::{HELP, LAUNCHER, MAX_ARGUMENTS, Probe, count_arguments, launcher_output};
use command_fds::{CommandFdExt, FdMapping};
use std::ffi::OsStr;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

/// The pipe with Bubblewrap's status. A POSIX shell only has to accept one
/// digit in a redirection.
const READ_FD: i32 = 6;
const WRITE_FD: i32 = 7;
const SHELL: &str = "/bin/sh";
/// The options a watched Bubblewrap gets. The shell may export variables of
/// its own, so Bubblewrap clears the environment.
const OPTIONS: [&str; 3] = ["--clearenv", "--json-status-fd", "7"];

/// Start [WATCH] beside the program and become the program. `$1` is [WATCH],
/// `$2` jdix's process ID. The watcher gets its own session if possible, so a
/// signal to jdix's process group doesn't reach it, and ignores the usual
/// ones until then. Descriptor 5 is this process's own `stat`. The watcher
/// keeps no descriptor that could hold a lock or a namespace.
const START: &str = r#"
exec 5</proc/self/stat
trap '' HUP INT QUIT TERM
s=/usr/bin/setsid; [ -x $s ] || s=
$s /bin/sh -c "$1" sh "$2" "$$" <&6 >/dev/null 2>&1 3<&- 4<&- 6<&- 7<&- 8<&- 9<&- &
trap - HUP INT QUIT TERM
shift 2
exec "$@" 5<&- 6<&-
"#;

/// `$1` is jdix's process ID and `$2` the outer Bubblewrap's. The status
/// starts with a line naming the inner process, before the first mount. It
/// ends with the outer process, after an exit code if the sandbox ended first.
///
/// An open `/proc/PID/stat` belongs to one process: once that is gone, reading
/// fails even if another process got its number. So both processes are only
/// killed right after such a read. The inner one's file is the right one
/// because it names a child of the outer process, which still lives then. If
/// the outer process is already dead, the name has to do.
///
/// If jdix died before `--die-with-parent` took effect, the outer process
/// lives on with another parent.
const WATCH: &str = r#"
trap '' HUP INT QUIT TERM
jdix=$1 outer=$2
read -r line || exit
inner=${line#*'"child-pid"'}
[ "$inner" != "$line" ] || exit
inner=${inner#"${inner%%[0-9]*}"}
inner=${inner%%[!0-9]*}
exec 4<"/proc/$inner/stat" || exit
read -r child <"/proc/$inner/stat" || exit
case $child in "$inner (bwrap) "*) ;; *) exit;; esac
child=${child##*) }
if read -r stat <&5; then
  [ "${stat%% *}" = "$outer" ] || exit
  stat=${stat##*) }
  case $stat in
    Z*) ;;
    ?" $jdix "*)
      case $child in ?" $outer "*) ;; *) exit;; esac
      while read -r line; do
        case $line in *'"exit-code"'*) exit;; esac
      done;;
    *) kill -9 "$outer";;
  esac
fi
read -r child <&4 && kill -9 "$inner"
"#;

/// `sandbox`, which starts Bubblewrap, with `mappings` attached and a watcher
/// beside it if that is possible. The process it starts still becomes
/// Bubblewrap. `more` is as for [count_arguments].
pub(super) fn watched(
    sandbox: Command,
    mut mappings: Vec<FdMapping>,
    more: usize,
) -> io::Result<Command> {
    let mut command = sandbox;
    if can_watch(&command, more) {
        let mut watched = Command::new(SHELL);
        watched.env_clear().args(["-c", START, "sh", WATCH]);
        watched.arg(std::process::id().to_string());
        let mut found = false;
        for arg in std::iter::once(command.get_program()).chain(command.get_args()) {
            watched.arg(arg);
            if !found && arg == OsStr::new(LAUNCHER) {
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
    }
    if !mappings.is_empty() {
        command.fd_mappings(mappings).map_err(io::Error::other)?;
    }
    Ok(command)
}

/// A sandbox that starts without a watcher must not fail with one: the host
/// needs no other program or Bubblewrap version, and a command with no room
/// for [OPTIONS] keeps its arguments.
fn can_watch(command: &Command, more: usize) -> bool {
    let help = match launcher_output("--help", &HELP) {
        Some((_, Probe::Ran(Some(help)))) => help,
        _ => return false,
    };
    let listed = |option: &str| {
        help.lines()
            .any(|line| line.split_whitespace().next() == Some(option))
    };
    listed(OPTIONS[0])
        && listed(OPTIONS[1])
        && Path::new(SHELL).exists()
        && Path::new("/proc/self/stat").exists()
        && count_arguments(command, more) + OPTIONS.len() <= MAX_ARGUMENTS
}

#[cfg(test)]
mod tests {
    use super::super::tests::{bubblewrap_arguments, starter, store_plan};
    use super::super::{Workspace, go_vendor_command, program_command};
    use super::*;
    use crate::{LocalObject, StorePlan};
    use rustix::process::{Pid, Signal, kill_process, kill_process_group};
    use std::fs;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    const TASK: &str = "JDIX_TEST_KILLED_SANDBOX";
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

    fn build(root: &Path, count: usize, script: &str) -> Command {
        plan(root, count, script)
            .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
            .unwrap()
    }

    /// Run by [Jdix::start] in its own process, in place of jdix. What the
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
        let mut plan = plan(root, count, "echo started; exec sleep 60");
        let objects: Vec<_> = plan.closure.values().cloned().collect();
        let mut vendor = None;
        let mut lower = None;
        let mut command = match kind {
            "build" => build(root, count, &plan.args[1]),
            "shell" => {
                let script = std::mem::replace(&mut plan.args, vec!["-c".into()]).remove(1);
                let checkout = Workspace::ReadOnly(fs::File::open(root).unwrap().into());
                let made = plan.dev_command(&root.join("etc"), Some(checkout), None, None, 1);
                let (mut command, made) = made.unwrap();
                lower = made;
                command.arg(script);
                command
            }
            "program" => program_command(Path::new("/started"), &objects, &["x"]).unwrap(),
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
                vendor = Some(mount);
                command
            }
            _ => panic!("{kind}"),
        };
        let log = fs::File::create(root.join("log")).unwrap();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        // Vendoring waits for its release here, which never comes.
        let _ = command.spawn().unwrap().wait();
        drop((vendor, lower));
    }

    fn unavailable() -> bool {
        let unavailable = crate::check_sandbox().is_err();
        if unavailable {
            eprintln!("skipped: no sandbox here");
        }
        unavailable
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn read(pid: u32, file: &str) -> String {
        let text = fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        String::from_utf8_lossy(&text).replace('\0', " ")
    }

    fn parent(pid: u32) -> Option<u32> {
        let stat = read(pid, "stat");
        let (_, fields) = stat.rsplit_once(") ")?;
        fields.split(' ').nth(1)?.parse().ok()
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

    /// The process that a test kills, and its files.
    struct Jdix {
        root: tempfile::TempDir,
        child: Child,
    }

    impl Jdix {
        fn start(kind: &str, count: usize) -> Self {
            let root = tempfile::tempdir().unwrap();
            let task = format!("{kind} {count} {}", root.path().display());
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--ignored"])
                .arg("sandbox::bwrap::watch::tests::runs_until_killed")
                .env(TASK, task)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            Self { root, child }
        }

        /// The process jdix started that becomes Bubblewrap's outer one.
        fn sandbox(&self) -> Option<u32> {
            let mut threads = fs::read_dir(format!("/proc/{}/task", self.child.id())).ok()?;
            threads.find_map(|thread| {
                fs::read_to_string(thread.ok()?.path().join("children"))
                    .ok()?
                    .split_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                    .find(|pid| read(*pid, "cmdline").contains("--json-status-fd"))
            })
        }

        /// Wait until the process `outer` is Bubblewrap and mounts things.
        /// Killed a moment earlier, before it names its inner process, it can
        /// leave that one waiting forever, without a watcher or with one.
        fn mounts(&self, outer: u32) {
            wait_until("no mounts", || {
                all().into_iter().any(|pid| {
                    parent(pid) == Some(outer)
                        && read(pid, "comm") == "bwrap\n"
                        && !read(pid, "uid_map").trim().is_empty()
                })
            });
            // The mounts take far longer than this.
            std::thread::sleep(Duration::from_millis(15));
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

        /// Kill jdix and check that no process stays. Returns whether the
        /// sandbox got to its command.
        fn end(mut self, signal: Signal, group: bool, then: impl FnOnce()) -> bool {
            let pid = Pid::from_child(&self.child);
            if group {
                kill_process_group(pid, signal).unwrap();
            } else {
                kill_process(pid, signal).unwrap();
            }
            assert!(self.child.wait().unwrap().signal().is_some());
            then();
            let mut left = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(20);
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
        if kind == "vendor" || !Path::new("/usr/bin/nsenter").exists() {
            &[SMALL]
        } else {
            &[SMALL, LARGE]
        }
    }

    const KINDS: [&str; 4] = ["build", "shell", "program", "vendor"];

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
                    let jdix = Jdix::start(kind, count);
                    let mut sandbox = None;
                    wait_until("no sandbox", || {
                        sandbox = jdix.sandbox();
                        sandbox.is_some()
                    });
                    jdix.mounts(sandbox.unwrap());
                    let ran = jdix.end(signal, group, || {});
                    assert!(!ran, "{kind} {count} {signal:?} {group}");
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
                let mut stopped = false;
                while !stopped {
                    assert!(Instant::now() < deadline, "{kind} {count}: never caught");
                    let jdix = Jdix::start(kind, count);
                    let sandbox = loop {
                        assert!(Instant::now() < deadline, "{kind} {count}: no sandbox");
                        if let Some(pid) = jdix.sandbox() {
                            break pid;
                        }
                    };
                    send(sandbox, Signal::STOP);
                    wait_until("not stopped", || {
                        let stat = read(sandbox, "stat");
                        stat.is_empty() || stat.contains(") T ")
                    });
                    stopped = read(sandbox, "comm") != "bwrap\n";
                    if !stopped {
                        send(sandbox, Signal::CONT);
                        jdix.mounts(sandbox);
                    }
                    let ran = jdix.end(Signal::KILL, false, || send(sandbox, Signal::CONT));
                    assert!(!ran, "{kind} {count}");
                }
            }
        }
    }

    #[test]
    fn nothing_stays_if_jdix_dies_while_a_view_is_mounted() {
        if unavailable() || sizes("build").len() == 1 {
            return;
        }
        for kind in ["build", "shell", "program"] {
            let jdix = Jdix::start(kind, LARGE);
            let id = jdix.child.id();
            wait_until("no mount", || {
                all()
                    .into_iter()
                    .any(|pid| parent(pid) == Some(id) && read(pid, "comm") == "mount\n")
            });
            assert!(!jdix.end(Signal::KILL, false, || {}), "{kind}");
        }
    }

    #[test]
    fn a_running_command_ends_with_jdix() {
        if unavailable() {
            return;
        }
        for kind in ["build", "shell"] {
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
            args.get(2) == Some(&WATCH.as_bytes()) && args.get(5) == Some(&outer.as_bytes())
        })
    }

    /// `command` with another program in place of [SHELL] in both places.
    fn with_shell(command: &Command, shell: &Path) -> Command {
        let mut other = Command::new(shell);
        other.env_clear();
        for arg in command.get_args() {
            other.arg(arg.to_str().unwrap().replace(
                "/bin/sh -c \"$1\"",
                &format!("{} -c \"$1\"", shell.display()),
            ));
        }
        other
    }

    #[test]
    fn a_sandbox_shows_no_trace_of_its_watcher() {
        if unavailable() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let script = "env | sort; ls /proc/self/fd; ls /proc | grep '^[0-9]'; trap; cat; \
                      grep Sig[IC] /proc/self/status; exit 7";
        let watched = build(root.path(), 10, script);
        assert_eq!(watched.get_program(), SHELL);
        assert_eq!(starter(&watched), LAUNCHER);
        let mut plain = Command::new(LAUNCHER);
        plain.env_clear().args(bubblewrap_arguments(&watched));
        let run = |mut command: Command| {
            let input = root.path().join("input");
            fs::write(&input, "input").unwrap();
            let input = fs::File::open(input).unwrap();
            let output = command.stdin(input).output().unwrap();
            assert_eq!(output.status.code(), Some(7), "{output:?}");
            (output.stdout, output.stderr)
        };
        let watched = run(watched);
        assert!(watched.0.windows(5).any(|text| text == b"input"));
        // Its own mount points are in the way of nothing.
        assert_eq!(run(plain), watched);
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
        let watcher = watcher(child.id()).unwrap();
        send(watcher, Signal::KILL);
        wait_until("the watcher lives", || {
            let stat = read(watcher, "stat");
            stat.is_empty() || stat.contains(") Z ")
        });
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn the_watcher_works_in_every_common_shell() {
        if unavailable() {
            return;
        }
        let tools = tempfile::tempdir().unwrap();
        let busybox = tools.path().join("sh");
        std::os::unix::fs::symlink("/usr/bin/busybox", &busybox).unwrap();
        let bash = tools.path().join("bash/sh");
        fs::create_dir(tools.path().join("bash")).unwrap();
        std::os::unix::fs::symlink("/bin/bash", &bash).unwrap();
        for shell in ["/bin/dash".into(), "/bin/bash".into(), bash, busybox] {
            let shell: PathBuf = shell;
            if !shell.exists() {
                eprintln!("skipped: no {}", shell.display());
                continue;
            }
            // Killing only the outer process while its parent lives is what
            // the watcher sees when jdix dies during the mounts.
            let root = tempfile::tempdir().unwrap();
            let command = build(root.path(), SMALL, "echo started > /build/started");
            let mut command = with_shell(&command, &shell);
            let (reader, writer) = io::pipe().unwrap();
            let mapping = |fd, child_fd| FdMapping {
                parent_fd: fd,
                child_fd,
            };
            let fds = vec![
                mapping(reader.into(), READ_FD),
                mapping(writer.into(), WRITE_FD),
            ];
            command.fd_mappings(fds).unwrap();
            let mut child = command.spawn().unwrap();
            drop(command);
            let store = root.path().join("store");
            wait_until("no mounts", || fs::read_dir(&store).unwrap().count() > 50);
            child.kill().unwrap();
            child.wait().unwrap();
            let name = root.path().to_str().unwrap();
            wait_until("the sandbox stays", || {
                !all()
                    .into_iter()
                    .any(|pid| read(pid, "cmdline").contains(name))
            });
            assert!(!root.path().join("build/started").exists(), "{shell:?}");
        }
    }
}
