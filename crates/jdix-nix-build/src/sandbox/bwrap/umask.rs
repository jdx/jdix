//! Starts a build with the umask Nix gives its builders where no shell can set
//! it.
//!
//! A umask belongs to the whole process, so jdix can't change its own while
//! other threads create files. Linux can give one thread a umask of its own
//! though, and a process that this thread starts inherits it.

use super::shell;
use nix::sched::{CloneFlags, unshare};
use rustix::{fs::Mode, process::umask};
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc::{Sender, channel};

/// A build that was started. Dropping this ends the thread that started it,
/// and Bubblewrap dies with that thread (`--die-with-parent`), so keep it until
/// the build has ended.
pub(crate) struct Started {
    pub(crate) child: Child,
    _thread: Option<Sender<()>>,
}

/// Start the `command` of a build. If the host has a [shell], that is part of
/// the command and sets the umask. Otherwise a thread does, unless a seccomp
/// filter refuses it: then the build keeps the caller's umask.
///
/// The build gets a process group of its own, as on macOS. Otherwise Ctrl-C in the
/// terminal also ends Bubblewrap, which can look like a failed build before the
/// caller has even seen the signal.
pub(crate) fn start_build(mut command: Command) -> io::Result<Started> {
    command.process_group(0);
    if shell().is_some() {
        let child = command.spawn()?;
        return Ok(Started {
            child,
            _thread: None,
        });
    }
    let (thread, end) = channel();
    let (sender, started) = channel();
    std::thread::Builder::new()
        .name("build umask".into())
        .spawn(move || {
            // Never change a umask that other threads share.
            if unshare(CloneFlags::CLONE_FS).is_ok() {
                umask(Mode::from_raw_mode(0o022));
            }
            let child = command.spawn();
            // Our copies of its pipes, so that they end with the build.
            drop(command);
            if sender.send(child).is_ok() {
                // Fails once the receiver of the child is done with it.
                let _ = end.recv();
            }
        })?;
    let child = started.recv().map_err(io::Error::other)??;
    Ok(Started {
        child,
        _thread: Some(thread),
    })
}

/// Give this thread a umask of its own, so that a test can change it. False on
/// a host that refuses this: skip the test there.
#[cfg(test)]
pub(crate) fn own_umask() -> bool {
    let own = unshare(CloneFlags::CLONE_FS).is_ok();
    if !own {
        eprintln!("skipped: no thread can have its own umask here");
    }
    own
}

/// Let this thread's sandboxes start as on a host without a shell.
#[cfg(test)]
pub(crate) fn hide_shells() {
    super::tests::FORCED_SHELL.set(Some(None));
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FORCED, FORCED_SHELL, shell_runs_in_fixtures, store_plan};
    use super::super::{SHELLS, can_run};
    use super::*;
    use crate::{LocalObject, StorePlan};
    use std::fs;
    use std::io::Read;
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// The umask of this thread, as the kernel shows it.
    fn current() -> String {
        let status = fs::read_to_string("/proc/thread-self/status").unwrap();
        let line = status.lines().find(|line| line.starts_with("Umask:"));
        line.unwrap().split_whitespace().last().unwrap().to_owned()
    }

    fn plan(root: &Path, script: &str) -> StorePlan {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let mut plan = store_plan(name);
        for dir in ["store", "build", "etc", "tool"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let object = LocalObject {
            store_path: format!("/nix/store/{name}"),
            nar_hash: String::new(),
            path: root.join("tool"),
            references: Default::default(),
        };
        plan.closure = [(name.to_owned(), object)].into();
        plan.sandbox_paths = ["/usr", "/bin", "/lib", "/lib64"]
            .into_iter()
            .filter(|path| Path::new(path).exists())
            .map(|path| (path.into(), path.into()))
            .collect();
        plan.builder = "/bin/sh".into();
        plan.args = vec!["-c".into(), script.into()];
        plan.env = [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into();
        StorePlan::write_etc(&root.join("etc")).unwrap();
        plan
    }

    fn command(plan: &StorePlan, root: &Path) -> Command {
        let mut command = plan
            .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
            .unwrap();
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        command
    }

    #[test]
    fn builds_get_the_umask_of_nix_with_any_shell_and_with_none() {
        if crate::check_sandbox().is_err() || !shell_runs_in_fixtures() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        // Long enough that the thread which started it must still be there.
        let script = "umask; touch made; mkdir dir; stat -c %a made dir; sleep 0.3; echo end";
        let plan = plan(root.path(), script);
        // A thread of its own, so that this umask reaches no other test.
        std::thread::scope(|scope| {
            let test = scope.spawn(|| {
                if !own_umask() {
                    return;
                }
                umask(Mode::from_raw_mode(0o077));
                let shells = SHELLS.into_iter().filter(|shell| can_run(shell[0]));
                let mut views = None;
                for shell in shells.map(Some).chain([None]) {
                    FORCED_SHELL.set(Some(shell));
                    for view in [false, true] {
                        FORCED.set(Some(view));
                        let build = root.path().join("build");
                        // Mount points of the run before.
                        let store = root.path().join("store");
                        fs::remove_dir_all(&store).unwrap();
                        fs::create_dir(&store).unwrap();
                        let command = command(&plan, root.path());
                        let first = shell.map_or(super::super::launcher_path(), |shell| shell[0]);
                        assert_eq!(command.get_program(), first);
                        // A view needs a shell. A host may refuse one anyway, but
                        // then with every shell.
                        let used = command
                            .get_args()
                            .any(|arg| arg == super::super::view::NSENTER.path());
                        if view && shell.is_some() {
                            assert_eq!(used, *views.get_or_insert(used), "{shell:?}");
                        } else {
                            assert!(!used, "{shell:?}");
                        }
                        let mut started = start_build(command).unwrap();
                        let mut text = String::new();
                        let mut stdout = started.child.stdout.take().unwrap();
                        stdout.read_to_string(&mut text).unwrap();
                        assert!(started.child.wait().unwrap().success(), "{shell:?} {view}");
                        assert_eq!(text, "0022\n644\n755\nend\n", "{shell:?} {view}");
                        assert_eq!(current(), "0077", "{shell:?} {view}");
                        fs::remove_file(build.join("made")).unwrap();
                        fs::remove_dir(build.join("dir")).unwrap();
                    }
                }
            });
            test.join().unwrap();
        });
    }

    /// So Ctrl-C reaches only the caller, which then ends the build.
    #[test]
    fn a_build_is_not_in_the_process_group_of_its_caller() {
        if crate::check_sandbox().is_err() || !shell_runs_in_fixtures() {
            return;
        }
        for shells in [true, false] {
            if !shells {
                hide_shells();
            }
            let root = tempfile::tempdir().unwrap();
            let plan = plan(root.path(), "echo started; exec sleep 60");
            let mut started = start_build(command(&plan, root.path())).unwrap();
            let build = rustix::process::Pid::from_child(&started.child);
            let group = rustix::process::getpgid(Some(build));
            started.child.kill().unwrap();
            started.child.wait().unwrap();
            assert_eq!(group, Ok(build), "with a shell: {shells}");
        }
    }

    #[test]
    fn a_build_that_nobody_waits_for_ends() {
        if crate::check_sandbox().is_err() || !shell_runs_in_fixtures() {
            return;
        }
        hide_shells();
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path(), "echo started; exec sleep 60");
        let mut started = start_build(command(&plan, root.path())).unwrap();
        let mut stdout = started.child.stdout.take().unwrap();
        let mut line = [0; 8];
        stdout.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"started\n");
        let begin = Instant::now();
        let Started { mut child, _thread } = started;
        drop(_thread);
        assert!(!child.wait().unwrap().success());
        assert!(begin.elapsed() < Duration::from_secs(30));
    }
}
