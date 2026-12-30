//! What a signal to jdix does to the builds that it runs, on macOS.
use crate::sharing::{COPY, build, command, edit, fixture};
use crate::support::{Fixture, assert_success};
use crate::waiting::{Running, start};
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process_group};
use std::fs;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

/// Ignores signals, has a child that does, too, and never ends.
const DEAF: &str = r#"trap '' INT TERM HUP
printf x > "$out"
"$tool/bin/sh" -c 'while :; do :; done' &
echo "builder $$ $out $NIX_BUILD_TOP"
while :; do :; done"#;

/// [DEAF] for one test. The same builder would be the same derivation, and the builds of
/// that wait for each other and use the same directories.
fn deaf(test: &str) -> String {
    format!(": {test}\n{DEAF}")
}

/// Longer than anything here takes.
const LONG: Duration = Duration::from_secs(60);

/// What a builder of [DEAF] says about itself. Kills it if the test fails.
struct Builder {
    group: Pid,
    /// What it alone uses: its build directory, and its store directory or, in the one
    /// that builds share, its output.
    dirs: [PathBuf; 2],
    /// The process of [KEEPER], which is in no group of the builder. Always killed, as
    /// jdix builds nothing at these paths as long as it runs.
    keeper: Option<Pid>,
}

impl Builder {
    fn is_running(&self) -> bool {
        kill_process_group(self.group, Signal::CONT).is_ok()
    }

    /// Nothing of it is left.
    fn is_gone(&self) -> bool {
        test_kill_process_group(self.group) == Err(rustix::io::Errno::SRCH)
            && self.dirs.iter().all(|dir| dir.symlink_metadata().is_err())
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = kill_process_group(self.group, Signal::KILL);
        }
        if let Some(keeper) = self.keeper {
            let _ = kill_process(keeper, Signal::KILL);
        }
    }
}

/// Start `command` in a process group of its own, like a shell with a terminal, and
/// wait until `count` builders run.
fn started(mut command: Command, count: usize) -> (Running, Vec<Builder>) {
    command.process_group(0);
    let running = start(command);
    let mut builders = Vec::new();
    let mut seen = Vec::new();
    let mut keeper = None;
    while builders.len() < count {
        let Ok(line) = running.1.recv_timeout(LONG) else {
            panic!("no builder: {seen:#?}");
        };
        if let Some((_, pid)) = line.split_once("keeper ") {
            keeper = Pid::from_raw(pid.parse().unwrap());
        }
        // With more than one, the name of the build comes first.
        if let Some((_, said)) = line.split_once("builder ") {
            let words: Vec<&str> = said.split(' ').collect();
            if let [pid, out, top] = words[..]
                && let Ok(pid) = pid.parse()
            {
                let store = Path::new(out).parent().unwrap();
                let store = match store.ends_with("ujdix") {
                    true => Path::new(out),
                    false => store,
                };
                builders.push(Builder {
                    group: Pid::from_raw(pid).unwrap(),
                    dirs: [store.into(), top.into()],
                    keeper: keeper.take(),
                });
            }
        }
        seen.push(line);
    }
    (running, builders)
}

/// Keep the directory that builds share at its place, with what a killed build left in it.
/// Otherwise any build that is the last to end puts it away and removes that, also one of
/// another test. Only for a builder that runs: its jdix has the same lock, so this needs no
/// waiting, and nobody who waits for all builds to end can hold up its start.
/// None if the builder has a store directory of its own.
fn stay(builder: &Builder) -> Option<fs::File> {
    if !builder.dirs[0].parent().unwrap().ends_with("ujdix") {
        return None;
    }
    let uid = rustix::process::getuid().as_raw();
    let lock = format!("/private/var/tmp/jdix-builds-{uid}/running");
    let lock = fs::File::open(lock).unwrap();
    lock.try_lock_shared().unwrap();
    Some(lock)
}

/// As Ctrl-C in a terminal, which signals the whole group of the command.
fn send(running: &Running, signal: Signal) {
    kill_process_group(Pid::from_child(&running.0), signal).unwrap();
}

/// How it ended, and what it said since it was started.
fn ended(mut running: Running) -> (ExitStatus, Vec<String>) {
    let started = Instant::now();
    let status = loop {
        if let Some(status) = running.0.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < LONG, "still runs");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = Vec::new();
    while let Ok(line) = running.1.recv_timeout(Duration::from_secs(1)) {
        said.push(line);
    }
    (status, said)
}

/// The builds of `local` and `twin`, which need nothing of each other.
fn two(fx: &Fixture) {
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let text = text
        .replacen(
            "      local = derivation {",
            r#"      twin = derivation {
        name = "twin-${hello.name}";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" (builtins.readFile ./script) ];
        tool = "${sh}";
      };
      both = derivation {
        name = "both-${hello.name}";
        inherit system stdenv twin local;
        builder = "${sh}/bin/sh";
        args = [ "-c" (builtins.readFile ./script) ];
        tool = "${sh}";
      };
      local = derivation {"#,
            1,
        )
        .replacen("stdenv local;", "stdenv local both;", 1);
    assert!(text.contains("stdenv local both;"), "{text}");
    fs::write(&flake, text).unwrap();
}

#[test]
fn a_signal_ends_the_builds_before_it_ends_jdix() {
    let Some(fx) = fixture(&deaf("one")) else {
        return;
    };
    two(&fx);
    for (signal, attr, count) in [
        (Signal::INT, "local", 1),
        (Signal::TERM, "both", 2),
        (Signal::HUP, "local", 1),
    ] {
        let mut command = command(&fx, attr);
        command.args(["--max-jobs", "2"]);
        let (running, builders) = started(command, count);
        send(&running, signal);
        let (status, said) = ended(running);
        assert_eq!(
            status.signal(),
            Some(signal.as_raw()),
            "{status}: {said:#?}"
        );
        assert!(builders.iter().all(Builder::is_gone), "{said:#?}");
        // The user has stopped it, so nothing failed.
        assert!(
            !said
                .iter()
                .any(|line| line.contains("error") || line.contains("failed")),
            "{said:#?}"
        );
    }
    // The next build starts anew.
    fs::write(fx.flake.join("script"), COPY).unwrap();
    edit(&fx, "second");
    assert_success(&build(&fx));
}

/// `nohup` and scripts let a command go on this way.
#[test]
fn an_ignored_signal_does_not_end_the_builds() {
    let Some(fx) = fixture(&deaf("ignored")) else {
        return;
    };
    let jdix = command(&fx, "local");
    let mut shell = Command::new("/bin/sh");
    shell
        .env_clear()
        .args(["-c", "trap '' INT HUP; exec \"$0\" \"$@\""])
        .arg(jdix.get_program())
        .args(jdix.get_args());
    if let Some(dir) = jdix.get_current_dir() {
        shell.current_dir(dir);
    }
    for (name, value) in jdix.get_envs() {
        match value {
            Some(value) => shell.env(name, value),
            None => shell.env_remove(name),
        };
    }
    let (mut running, builders) = started(shell, 1);
    send(&running, Signal::INT);
    send(&running, Signal::HUP);
    std::thread::sleep(Duration::from_secs(1));
    assert!(running.0.try_wait().unwrap().is_none());
    assert!(builders[0].is_running());
    send(&running, Signal::TERM);
    let (status, said) = ended(running);
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{said:#?}");
    assert!(builders[0].is_gone());
}

/// Leaves the builder's group a process that has ended but that nothing waits for, so
/// that a stopped build can't end before this does. The builder goes on only once this has
/// left the group, or stopping the build would end this, too. By then it has said its
/// number, which [started] needs before the builder's.
const KEEPER: &str = r#"#include <stdio.h>
#include <unistd.h>
int main(void) {
  int left[2];
  char byte;
  if (pipe(left)) return 1;
  if (fork()) {
    close(left[1]);
    return read(left[0], &byte, 1) != 1;
  }
  if (!fork()) return 0;
  setsid();
  printf("keeper %d\n", getpid());
  fflush(stdout);
  write(left[1], "", 1);
  return sleep(60);
}"#;

#[test]
fn a_second_signal_does_not_wait_for_the_builds() {
    let Some(fx) = fixture(&format!("\"$src\" || exit 1\n{DEAF}")) else {
        return;
    };
    let source = fx.base.join("keeper.c");
    fs::write(&source, KEEPER).unwrap();
    let compiled = Command::new("/usr/bin/cc")
        .arg(&source)
        .arg("-o")
        .arg(fx.flake.join("secret"))
        .status()
        .unwrap();
    assert!(compiled.success());
    let (mut running, builders) = started(command(&fx, "local"), 1);
    let _stay = stay(&builders[0]);
    send(&running, Signal::INT);
    std::thread::sleep(Duration::from_secs(2));
    assert!(running.0.try_wait().unwrap().is_none());
    let second = Instant::now();
    let jdix = running.0.id();
    send(&running, Signal::INT);
    let (status, said) = ended(running);
    assert_eq!(status.signal(), Some(Signal::INT.as_raw()), "{said:#?}");
    assert!(second.elapsed() < Duration::from_secs(5));
    assert!(builders[0].keeper.is_some());
    // The builder is gone, and its directories wait for the next build.
    assert!(!builders[0].is_running());
    for dir in &builders[0].dirs {
        assert!(dir.exists());
        jdix_relocate::remove_tree(dir).unwrap();
    }
    // So does its marker, for a build of anything.
    fs::write(fx.flake.join("script"), COPY).unwrap();
    edit(&fx, "second");
    assert_success(&build(&fx));
    let marker = format!("mise-pkg-marker-{jdix}-");
    let mut left = fs::read_dir("/tmp").unwrap();
    assert!(!left.any(|entry| {
        let name = entry.unwrap().file_name();
        name.to_string_lossy().starts_with(&marker)
    }));
}
