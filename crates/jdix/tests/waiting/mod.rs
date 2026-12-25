//! What one command does while another one has the root locked.
use crate::sharing::{COPY, build, collecting, command, edit, fixture, record, remove, shared};
use crate::support::{Fixture, HELLO, assert_success, stderr, stdout};
use jdix_core::FileLock;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// Far more than any wait here needs.
const LONG: Duration = Duration::from_secs(40);

/// As a build holds it, of any version.
fn hold(fx: &Fixture) -> FileLock {
    FileLock::exclusive(File::open(fx.root.join("runtime")).unwrap()).unwrap()
}

/// Kills what a failed test leaves waiting.
struct Running(Child, Receiver<String>);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(mut command: Command) -> Running {
    command.stdin(Stdio::null());
    let mut child = (command.stdout(Stdio::piped()).stderr(Stdio::piped()))
        .spawn()
        .unwrap();
    let (send, lines) = channel();
    let err = BufReader::new(child.stderr.take().unwrap());
    std::thread::spawn(move || {
        for line in err.lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    Running(child, lines)
}

#[test]
fn a_command_says_once_that_it_waits() {
    let Some(fx) = fixture(COPY) else { return };
    assert_success(&build(&fx));
    // No build has read this one yet.
    edit(&fx, "second");
    let held = hold(&fx);
    let mut waiting = start(command(&fx, "local"));
    let mut seen = Vec::new();
    while !seen
        .iter()
        .any(|line: &String| line.starts_with("waiting for "))
    {
        seen.push(waiting.1.recv_timeout(LONG).expect("nothing said"));
    }
    if cfg!(target_os = "linux") {
        let own = format!("(process {})", std::process::id());
        assert!(seen.last().unwrap().ends_with(&own), "{seen:?}");
    }
    drop(held);
    while let Ok(line) = waiting.1.recv_timeout(LONG) {
        assert!(!line.starts_with("waiting for "), "{line}");
    }
    assert!(waiting.0.wait().unwrap().success());
    let mut out = String::new();
    let pipe = waiting.0.stdout.as_mut().unwrap();
    pipe.read_to_string(&mut out).unwrap();
    // The path alone, as for a build that did not wait.
    let again = build(&fx);
    assert_success(&again);
    assert_eq!(out, stdout(&again));
    assert!(!stderr(&again).contains("waiting for "));
}

impl Running {
    /// The output of a command that has to end without waiting for the lock.
    fn finish(mut self) -> String {
        let mut err = Vec::new();
        while let Ok(line) = self.1.recv_timeout(LONG) {
            assert!(!line.starts_with("waiting for "), "{line}: {err:?}");
            err.push(line);
        }
        let mut out = String::new();
        let pipe = self.0.stdout.as_mut().unwrap();
        pipe.read_to_string(&mut out).unwrap();
        assert!(self.0.wait().unwrap().success(), "{err:?}");
        out
    }

    /// Wait until the command says that it waits.
    fn waits(&self) {
        let mut seen = Vec::new();
        loop {
            match self.1.recv_timeout(LONG) {
                Ok(line) if line.starts_with("waiting for ") => return,
                Ok(line) => seen.push(line),
                Err(_) => panic!("did not wait: {seen:#?}"),
            }
        }
    }
}

fn run(fx: &Fixture, attr: &str) -> Command {
    let mut command = fx.jdix();
    command.args(["run", "-v", &format!(".#{attr}")]);
    command
}

/// Everything in a directory, with what shows a change.
fn listing(dir: &Path) -> BTreeMap<PathBuf, (u64, i64, i64, u32)> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().unwrap();
        if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        found.insert(
            path,
            (meta.ino(), meta.ctime(), meta.ctime_nsec(), meta.mode()),
        );
    }
    found
}

/// The directories of the root that have a prefix.
fn prefixes(fx: &Fixture) -> usize {
    let entries = fs::read_dir(&fx.root).unwrap();
    entries
        .filter(|entry| entry.as_ref().unwrap().path().join("marker.json").exists())
        .count()
}

/// Its package `local` is a program that prints the source's line and the data of a
/// signed dependency, which it finds among the shared files.
const PROGRAM: &str = r##"read line < "$src"; read data < "$tool/data"
tool() { if [ -e "$tool/bin/mkdir" ]; then c=$1; shift; "$tool/bin/$c" "$@"; else "$tool/bin/busybox" "$@"; fi; }
tool mkdir -p "$out/bin"; program="$out/bin/${name%%-*}"
[ $data = data ] && echo "#!/bin/sh
read data < $tool/data
echo $line \$data" > "$program" && tool chmod 755 "$program""##;

/// A fixture with a root as short as a user's. The usual temporary directory has a long
/// name on macOS, which leaves no room for shared files.
struct Program {
    fx: Fixture,
    short: Option<tempfile::TempDir>,
}

impl std::ops::Deref for Program {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fx
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(short) = self.short.take() {
            let _ = jdix_relocate::remove_tree(short.path());
        }
    }
}

/// [PROGRAM], named so that `run` finds it.
fn program() -> Option<Program> {
    let mut fx = fixture(PROGRAM)?;
    let short = cfg!(target_os = "macos").then(|| {
        tempfile::Builder::new()
            .prefix("s")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
            .unwrap()
    });
    if let Some(short) = &short {
        fx.root = short.path().join("r");
    }
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let (before, after) = text
        .split_once("args = [ \"-c\" (builtins.readFile ./script) ];")
        .unwrap();
    let after = after.replacen("};", "} // { meta.mainProgram = \"local\"; };", 1);
    let named = format!("{before}args = [ \"-c\" (builtins.readFile ./script) ];{after}");
    assert_ne!(named, text);
    fs::write(&flake, named).unwrap();
    Some(Program { fx, short })
}

#[test]
fn a_finished_package_needs_no_lock() {
    let fx = Fixture::cached();
    let built = stdout(&command(&fx, "hello").output().unwrap());
    // `run` takes the prefix of the build, and the other way round.
    assert_success(&run(&fx, "hello").output().unwrap());
    assert_eq!(prefixes(&fx), 1);
    let _held = hold(&fx);
    assert_eq!(start(command(&fx, "hello")).finish(), built);
    assert_eq!(start(run(&fx, "hello")).finish().trim(), HELLO);
    assert_eq!(prefixes(&fx), 1);
}

#[test]
fn a_finished_build_needs_no_lock_and_writes_nothing() {
    let Some(fx) = program() else { return };
    assert_eq!(stdout(&run(&fx, "local").output().unwrap()), "first data\n");
    let built = stdout(&build(&fx));
    assert_eq!(prefixes(&fx), 1);
    let kept = ["local", "runtime", "jdixs"].map(|dir| fx.root.join(dir));
    let before = kept.each_ref().map(|dir| listing(dir));
    let _held = hold(&fx);
    assert_eq!(start(build_command(&fx)).finish(), built);
    assert_eq!(start(run(&fx, "local")).finish(), "first data\n");
    assert_eq!(kept.each_ref().map(|dir| listing(dir)), before);
}

fn build_command(fx: &Fixture) -> Command {
    command(fx, "local")
}

/// Whatever is missing or different, the command waits and repairs it.
#[test]
fn a_build_that_lost_something_waits() {
    let Some(fx) = program() else { return };
    let path = PathBuf::from(stdout(&build(&fx)).trim()).join("bin/local");
    let change = |file: &Path| {
        let mode = fs::metadata(file).unwrap().permissions();
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(file, "wrong\n").unwrap();
        fs::set_permissions(file, mode).unwrap();
    };
    let source = || {
        let found = listing(&fx.root.join("local"));
        let source = |path: &&PathBuf| {
            path.parent().unwrap().ends_with("store") && path.to_string_lossy().ends_with("-secret")
        };
        found.keys().find(source).unwrap().clone()
    };
    let data = |dir: &Path| {
        let found = listing(dir);
        found.keys().find(|p| p.ends_with("data")).unwrap().clone()
    };
    let losses: [(&str, &dyn Fn()); 8] = [
        ("prefix", &|| change(&path)),
        ("no prefix", &|| {
            let current = PathBuf::from(stdout(&build(&fx)).trim());
            remove(
                current
                    .ancestors()
                    .find(|p| p.ends_with("r"))
                    .unwrap()
                    .parent()
                    .unwrap(),
            );
        }),
        ("source", &|| change(&source())),
        ("no source", &|| remove(&source())),
        ("no build", &|| remove(&fx.root.join("local"))),
        ("shared", &|| change(&data(&fx.root.join("jdixs")))),
        // As jdix 1.5 and earlier wrote it.
        ("nothing about shared files", &|| {
            let text = fs::read_to_string(record(&fx)).unwrap();
            let mut old: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(old.as_object_mut().unwrap().remove("shared").is_some());
            fs::write(record(&fx), old.to_string()).unwrap();
        }),
        ("no signed objects", &|| {
            for entry in fs::read_dir(shared(&fx)).unwrap() {
                remove(&entry.unwrap().path());
            }
        }),
    ];
    for (what, lose) in losses {
        assert_success(&build(&fx));
        lose();
        println!("lost: {what}");
        let local = fx.root.join("local");
        let before = local.exists().then(|| listing(&local));
        let held = hold(&fx);
        let mut waiting = start(build_command(&fx));
        waiting.waits();
        assert_eq!(local.exists().then(|| listing(&local)), before, "{what}");
        drop(held);
        while waiting.1.recv_timeout(LONG).is_ok() {}
        assert!(waiting.0.wait().unwrap().success(), "{what}");
        let mut out = String::new();
        let pipe = waiting.0.stdout.as_mut().unwrap();
        pipe.read_to_string(&mut out).unwrap();
        let mut program = Command::new(PathBuf::from(out.trim()).join("bin/local"));
        let said = stdout(&program.output().unwrap());
        assert_eq!(said, "first data\n", "{what}");
    }
}

#[test]
fn a_finished_result_is_not_used_against_no_build() {
    let Some(fx) = program() else { return };
    assert_success(&run(&fx, "local").output().unwrap());
    let held = hold(&fx);
    let mut command = fx.jdix();
    command.args(["run", "--no-build", ".#local"]);
    let waiting = start(command);
    waiting.waits();
    drop(held);
}

/// What a collection could take from a command that has no lock: the prefix, what it
/// shares, the signed objects and the build's directory. With all of them going away
/// all the time, every command still gives the right result.
#[test]
fn collection_takes_nothing_from_a_finished_build() {
    let Some(fx) = program() else { return };
    let fx = &fx;
    fx.publish("hello", &crate::support::hello_tree(), &fx.trusted);
    assert_success(&run(fx, "local").output().unwrap());
    let end = Instant::now() + Duration::from_secs(12);
    let failed = AtomicBool::new(false);
    let going = || Instant::now() < end && !failed.load(Ordering::Relaxed);
    let (collected, passed) = (AtomicUsize::new(0), AtomicUsize::new(0));
    /// Ends the other threads, too.
    struct Failing<'a>(&'a AtomicBool);
    impl Drop for Failing<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.0.store(true, Ordering::Relaxed);
            }
        }
    }
    std::thread::scope(|scope| {
        // Someone builds nearly all the time.
        scope.spawn(|| {
            while going() {
                let held = hold(fx);
                std::thread::sleep(Duration::from_millis(400));
                drop(held);
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        scope.spawn(|| {
            let _failing = Failing(&failed);
            while going() {
                assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
                collected.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        for worker in 0..3 {
            let (going, failed, passed) = (&going, &failed, &passed);
            scope.spawn(move || {
                let _failing = Failing(failed);
                let link = fx.base.join(format!("link-{worker}"));
                while going() {
                    let mut linked = fx.shim();
                    linked
                        .args(["build", "-v", ".#local", "--out-link"])
                        .arg(&link);
                    let (command, want) = match worker {
                        0 => (run(fx, "local"), "first data\n"),
                        1 => (run(fx, "hello"), HELLO),
                        _ => (linked, ""),
                    };
                    let mut command = command;
                    // Also takes signed objects that nothing uses.
                    collecting(&mut command);
                    let out = command.output().unwrap();
                    assert_success(&out);
                    assert_eq!(stdout(&out).trim(), want.trim());
                    if worker == 2 {
                        // The link is a root, so this stays until it goes.
                        let program = Command::new(link.join("bin/local")).output();
                        assert_eq!(stdout(&program.unwrap()), "first data\n");
                        fs::remove_file(&link).unwrap();
                    }
                    if !stderr(&out).contains("waiting for ") {
                        passed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let (collected, passed) = (collected.into_inner(), passed.into_inner());
    println!("{collected} collections, {passed} commands that did not wait");
    assert!(collected > 2 && passed > 2, "{collected} {passed}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_finished_shell_needs_no_lock() {
    let fx = Fixture::new();
    crate::keep_dev_shell_of(
        &fx,
        serde_json::json!({ "TAG": { "type": "exported", "value": "mine" } }),
    );
    let runtime = fx.root.join("runtime");
    let before = listing(&runtime);
    let _held = hold(&fx);
    for args in [&["dev", "--", "printenv", "TAG"][..], &["env"]] {
        let mut command = fx.jdix();
        command.args(args);
        assert!(start(command).finish().contains("mine"), "{args:?}");
    }
    assert_eq!(listing(&runtime), before);
}
