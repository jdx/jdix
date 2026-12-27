//! The directory of a local build says which output of which project used it
//! last, and when. Nothing depends on these notes, so without them, or if one
//! can't be written, everything works as before.
use crate::sharing::{COPY, build, collecting, command, edit, fixture, text};
use crate::support::{Fixture, assert_success, stderr, stdout};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Every version since 1.0 leaves this in the directory of a build.
const STATE: &str = ".mise-pkg-state-store";

fn list(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap();
    let mut paths: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
    paths.sort();
    paths
}

/// The directories of local builds.
fn works(fx: &Fixture) -> Vec<PathBuf> {
    list(&fx.root.join("local"))
}

fn is_note(path: &Path) -> bool {
    path.file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("used")
}

fn notes(work: &Path) -> Vec<PathBuf> {
    list(work)
        .into_iter()
        .filter(|path| is_note(path))
        .collect()
}

fn age(note: &Path) {
    let file = fs::File::options().write(true).open(note).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
}

fn is_old(note: &Path) -> bool {
    fs::metadata(note).unwrap().modified().unwrap() == SystemTime::UNIX_EPOCH
}

#[test]
fn a_build_notes_each_use() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let first = works(&fx).remove(0);
    let [note] = &notes(&first)[..] else {
        panic!("{:?}", list(&first));
    };
    // Nothing of the project is in it but a digest.
    let name = note.file_name().unwrap().to_str().unwrap();
    let digest = name.strip_prefix("used-").unwrap();
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    let meta = fs::symlink_metadata(note).unwrap();
    assert!(meta.is_file() && meta.len() == 0);
    assert_eq!(meta.mode() & 0o777, 0o600);
    age(note);

    // Another build has a note by the same name, and leaves this one alone.
    edit(&fx, "second");
    assert_eq!(text(&build(&fx)), "second\n");
    let second = works(&fx).into_iter().find(|work| *work != first).unwrap();
    assert!(second.join(name).is_file());
    assert!(is_old(note));
    age(&second.join(name));

    // Going back uses the first again.
    edit(&fx, "first");
    let out = build(&fx);
    assert_eq!(text(&out), "first\n");
    assert!(!stderr(&out).contains("will be built"), "{}", stderr(&out));
    assert!(!is_old(note));
    assert!(is_old(&second.join(name)));
}

#[test]
fn checkouts_with_the_same_files_have_a_note_each() {
    let Some(fx) = fixture(COPY) else { return };
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    for path in list(&fx.flake) {
        fs::copy(&path, other.join(path.file_name().unwrap())).unwrap();
    }
    assert_eq!(text(&build(&fx)), "first\n");
    let work = works(&fx).remove(0);
    let first = notes(&work).remove(0);
    age(&first);
    let out = command(&fx, "local").current_dir(&other).output().unwrap();
    assert_eq!(text(&out), "first\n");
    assert_eq!(works(&fx), [&*work]);
    assert_eq!(notes(&work).len(), 2);
    assert!(is_old(&first));

    // Also while another command builds, which holds this.
    let second = notes(&work).into_iter().find(|note| *note != first);
    fs::remove_file(second.unwrap()).unwrap();
    let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
    runtime.lock().unwrap();
    let out = command(&fx, "local").current_dir(&other).output().unwrap();
    assert_eq!(text(&out), "first\n");
    assert_eq!(notes(&work).len(), 2);
    assert!(is_old(&first));
    runtime.unlock().unwrap();
}

/// As jdix 1.5 and earlier leave a build.
#[test]
fn a_build_without_a_note_gets_one() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let work = works(&fx).remove(0);
    let note = notes(&work).remove(0);
    fs::remove_file(&note).unwrap();
    let out = build(&fx);
    assert_eq!(text(&out), "first\n");
    assert!(!stderr(&out).contains("will be built"), "{}", stderr(&out));
    assert_eq!(notes(&work), [note]);
}

#[test]
fn a_note_that_fails_fails_no_build() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let work = works(&fx).remove(0);
    let note = notes(&work).remove(0);
    let reopens = |what: &str| {
        let out = build(&fx);
        assert_eq!(text(&out), "first\n", "{what}");
        let err = stderr(&out);
        assert!(!err.contains("will be built"), "{what}: {err}");
        assert!(err.contains("noting the use of "), "{what}: {err}");
        assert!(!err.contains("warning"), "{what}: {err}");
    };
    fs::remove_file(&note).unwrap();
    fs::create_dir(&note).unwrap();
    reopens("a directory");
    fs::remove_dir(&note).unwrap();
    symlink(fx.flake.join("secret"), &note).unwrap();
    reopens("a link");
    assert_eq!(
        fs::read_to_string(fx.flake.join("secret")).unwrap(),
        "first\n"
    );
    fs::remove_file(&note).unwrap();
    // Root may write there all the same.
    if fs::metadata(&fx.base).unwrap().uid() != 0 {
        fs::set_permissions(&work, fs::Permissions::from_mode(0o500)).unwrap();
        reopens("a read-only directory");
        assert!(notes(&work).is_empty());
        fs::set_permissions(&work, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Without -v, not a word.
    fs::create_dir(&note).unwrap();
    let mut quiet = fx.shim();
    quiet.args(["build", "--no-link", ".#local"]);
    let out = quiet.output().unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
}

/// Everything below `dir`, and when it was changed.
fn state(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut found = Vec::new();
    for path in list(dir) {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            found.extend(state(&path));
        }
        found.push((path, meta.modified().unwrap()));
    }
    found
}

#[test]
fn a_dry_run_counts_old_local_builds() {
    let Some(fx) = fixture(COPY) else { return };
    let dry_run = |options: &[&str]| {
        let mut command = fx.jdix();
        command.args(["store", "gc", "--dry-run"]).args(options);
        let out = command.output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        let scan = "finding garbage collector roots...\n";
        (stdout(&out), err.replacen(scan, "", 1))
    };
    let link = fx.base.join("kept");
    let mut first = fx.shim();
    first.args(["build", ".#local", "-o"]).arg(&link);
    assert_success(&first.output().unwrap());
    let first = works(&fx).remove(0);
    for text in ["second", "third"] {
        edit(&fx, text);
        assert_success(&build(&fx));
    }
    let before = state(&fx.root);
    let (out, err) = dry_run(&["-v"]);
    assert_eq!(state(&fx.root), before);
    // The third is the last one, and the first has a link.
    assert!(out.ends_with("\n2 store paths would be deleted\n"), "{out}");
    let (second, err) = err.split_once('\n').unwrap();
    let second = Path::new(second.strip_prefix("old local build: ").unwrap());
    assert!(works(&fx).contains(&second.to_owned()) && second != first);
    let freed = err.strip_prefix("1 old local build would be deleted too, ");
    assert!(freed.unwrap().ends_with("iB freed\n"), "{err}");

    fs::remove_file(&link).unwrap();
    let (out, err) = dry_run(&[]);
    assert!(out.ends_with("\n3 store paths would be deleted\n"), "{out}");
    let start = "2 old local builds would be deleted too, ";
    assert!(err.starts_with(start), "{err}");
    assert_eq!(dry_run(&["--quiet"]), (out.clone(), String::new()));

    // A build in another process holds this.
    let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
    runtime.lock().unwrap();
    let (busy, err) = dry_run(&[]);
    assert_eq!(busy, out);
    let start = "not looking for old local builds while another jdix uses them\n";
    assert!(err.starts_with(start), "{err}");
    // Closing is not enough: a command that another test starts now can still share it.
    runtime.unlock().unwrap();

    let records = list(&fx.root.join("runtime"));
    for record in records.iter().filter(|path| path.is_file()) {
        fs::write(record, "{").unwrap();
    }
    let (unread, err) = dry_run(&[]);
    assert_eq!(unread, out);
    let start = format!(
        "warning: not deleting old local builds: cannot read {}/runtime/",
        fx.canonical_root().display()
    );
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with(&start), "{err}");
}

/// `store gc` with `options`: its stdout, and its stderr without the steps.
fn gc(fx: &Fixture, options: &[&str]) -> (String, String) {
    let out = (fx.jdix().args(["store", "gc"]).args(options))
        .output()
        .unwrap();
    assert_success(&out);
    let err = stderr(&out);
    let said = err.lines().filter(|line| !line.ends_with("..."));
    let said = said.map(|line| format!("{line}\n")).collect();
    (stdout(&out), said)
}

/// The directory that `run` adds.
fn added(fx: &Fixture, run: impl FnOnce()) -> PathBuf {
    let before = match fx.root.join("local").exists() {
        true => works(fx),
        false => Vec::new(),
    };
    run();
    let mut works = works(fx);
    works.retain(|work| !before.contains(work));
    assert_eq!(works.len(), 1);
    works.remove(0)
}

/// How many records of local builds there are.
fn records(fx: &Fixture) -> usize {
    let records = list(&fx.root.join("runtime")).into_iter();
    let records = records.filter(|path| path.is_file());
    records
        .filter(|path| fs::read_to_string(path).unwrap().contains("\"pin\""))
        .count()
}

fn left_over(fx: &Fixture) -> usize {
    let root = list(&fx.root);
    root.iter()
        .filter(|path| path.to_str().unwrap().contains("/.gc-removing-"))
        .count()
}

#[test]
fn collection_deletes_what_the_dry_run_says() {
    let Some(fx) = fixture(COPY) else { return };
    let link = fx.base.join("kept");
    let linked = added(&fx, || {
        let mut command = fx.shim();
        command.args(["build", ".#local", "-o"]).arg(&link);
        assert_success(&command.output().unwrap());
    });
    let builds = ["second", "third", "fourth"].map(|text| {
        edit(&fx, text);
        added(&fx, || assert_success(&build(&fx)))
    });
    let (_, dry) = gc(&fx, &["--dry-run", "-v"]);
    let listed: Vec<_> = dry
        .lines()
        .filter_map(|line| line.strip_prefix("old local build: "))
        .map(PathBuf::from)
        .collect();
    let mut expected = builds[..2].to_vec();
    expected.sort();
    assert_eq!(listed, expected);
    let said = dry.lines().last().unwrap();
    let said = said.replace("would be deleted too", "deleted");
    assert!(said.starts_with("2 old local builds deleted, "), "{said}");
    let (out, err) = gc(&fx, &[]);
    assert!(out.starts_with("3 store paths deleted, "), "{out}");
    assert!(err.ends_with(&format!("\n{said}\n")), "{err}\n{said}");
    let mut kept = vec![linked.clone(), builds[2].clone()];
    kept.sort();
    assert_eq!(works(&fx), kept);
    assert_eq!((records(&fx), left_over(&fx)), (2, 0));
    // Nothing is left to do, and nothing is said.
    assert_eq!(gc(&fx, &["--dry-run"]).1, "");
    assert_eq!(gc(&fx, &[]).1, "");
    assert_eq!(fs::read_to_string(&link).unwrap(), "first\n");

    // The last one opens without a build, and a deleted one is built again.
    let out = build(&fx);
    assert_eq!(text(&out), "fourth\n");
    assert!(!stderr(&out).contains("will be built"), "{}", stderr(&out));
    edit(&fx, "second");
    let out = build(&fx);
    assert_eq!(text(&out), "second\n");
    assert!(stderr(&out).contains("will be built"), "{}", stderr(&out));
}

#[test]
fn a_failed_build_does_not_replace_a_good_one() {
    let Some(fx) = fixture(COPY) else { return };
    let good = added(&fx, || assert_success(&build(&fx)));
    let script = fx.flake.join("script");
    let failing = |n: usize| {
        fs::write(&script, format!("{COPY}; exit {n}")).unwrap();
        added(&fx, || assert!(!build(&fx).status.success()))
    };
    let failed = [failing(1), failing(2)];
    gc(&fx, &[]);
    // The last failed one can have downloads.
    assert!(good.exists() && !failed[0].exists() && failed[1].exists());
    fs::write(&script, COPY).unwrap();
    let out = build(&fx);
    assert_eq!(text(&out), "first\n");
    assert!(!stderr(&out).contains("will be built"), "{}", stderr(&out));
}

/// So a later collection knows that jdix made it.
#[test]
fn a_build_that_fails_before_its_first_object_can_go() {
    let Some(fx) = fixture(COPY) else { return };
    fs::remove_dir_all(fx.cache.join("nar")).unwrap();
    let failed = ["first", "second"].map(|text| {
        edit(&fx, text);
        let failed = added(&fx, || assert!(!build(&fx).status.success()));
        assert!(list(&failed.join("store")).is_empty());
        let mode = fs::metadata(failed.join(STATE)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o700);
        failed
    });
    let (_, err) = gc(&fx, &[]);
    assert!(err.starts_with("1 old local build deleted, "), "{err}");
    assert_eq!(works(&fx), [&*failed[1]]);
}

#[test]
fn a_directory_that_jdix_did_not_make_is_only_counted() {
    let Some(fx) = fixture(COPY) else { return };
    let build = added(&fx, || assert_success(&build(&fx)));
    let state = build.join(STATE);
    assert!(state.is_dir());
    let foreign = build.with_file_name("a".repeat(64));
    fs::create_dir_all(foreign.join("store")).unwrap();
    fs::write(foreign.join("store/file"), "text").unwrap();
    let before = self::state(&foreign);
    for options in [&["--dry-run"][..], &[]] {
        let (_, err) = gc(&fx, options);
        let local = fx.root.join("local");
        let said = format!(
            "keeping 1 directory in {} that jdix can't identify, ",
            local.display()
        );
        assert!(err.lines().last().unwrap().starts_with(&said), "{err}");
        assert_eq!(self::state(&foreign), before);
    }
}

/// jdix 1.4 and earlier don't record the prefix of a build, and leave no note.
#[test]
fn a_linked_build_of_an_earlier_version_stays() {
    let Some(fx) = fixture(COPY) else { return };
    let link = fx.base.join("kept");
    let old = added(&fx, || {
        let mut command = fx.shim();
        command.args(["build", ".#local", "-o"]).arg(&link);
        assert_success(&command.output().unwrap());
    });
    for path in list(&fx.root.join("runtime")) {
        if path.is_file()
            && let text = fs::read_to_string(&path).unwrap()
            && text.contains("\"pin\"")
        {
            let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
            record.as_object_mut().unwrap().remove("prefix").unwrap();
            fs::write(&path, record.to_string()).unwrap();
        }
    }
    fs::remove_file(notes(&old).remove(0)).unwrap();
    let see = || {
        fs::write(old.join("seen"), "").unwrap();
        age(&old.join("seen"));
        let old = fs::File::open(&old).unwrap();
        old.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    };
    age(&old.join("receipt.json"));
    see();
    gc(&fx, &[]);
    assert_eq!(works(&fx), [&*old]);
    // That counts as a use.
    assert!(!is_old(&old.join("seen")));
    fs::remove_file(&link).unwrap();
    see();
    // It can be the last one of its project, which nobody can tell.
    for options in [&["--dry-run"][..], &[]] {
        let (_, err) = gc(&fx, options);
        let said = "keeping 1 local build of jdix 1.5 or earlier, ";
        assert!(err.contains(said), "{err}");
        let then = "iB: the automatic collection deletes it after 7 unused days\n";
        assert!(err.ends_with(then), "{err}");
        assert_eq!(works(&fx), [&*old]);
    }
    let mut off = fx.jdix();
    off.args(["store", "gc"]).env("JDIX_AUTO_GC", "false");
    let err = stderr(&off.output().unwrap());
    assert!(err.contains("iB: it stays while auto-gc is off\n"), "{err}");
    // The prefix that went said when it was used, too.
    see();
    let mut other = command(&fx, "other");
    let out = collecting(&mut other).output().unwrap();
    let said = "auto-gc: deleted 1 old local build, ";
    assert!(stderr(&out).contains(said), "{}", stderr(&out));
    assert!(works(&fx).is_empty());
}

/// As for somebody who never had any deleted, with the limit that macOS sets.
#[test]
fn hundreds_of_old_builds_go_with_few_open_files() {
    let Some(fx) = fixture(COPY) else { return };
    let first = added(&fx, || assert_success(&build(&fx)));
    let note = notes(&first).remove(0);
    for n in 0..400 {
        let work = fx.root.join("local").join(format!("{n:064x}"));
        fs::create_dir_all(work.join("store")).unwrap();
        fs::create_dir(work.join(STATE)).unwrap();
        fs::write(work.join("store/file"), [1; 5000]).unwrap();
        let note = work.join(note.file_name().unwrap());
        fs::write(&note, "").unwrap();
        age(&note);
        let work = fs::File::open(&work).unwrap();
        work.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    }
    // Nothing finished these, so the last of them stays beside the finished one.
    let last = fx.root.join("local").join(format!("{:064x}", 400));
    fs::create_dir_all(last.join("store")).unwrap();
    fs::create_dir(last.join(STATE)).unwrap();
    fs::write(last.join(note.file_name().unwrap()), "").unwrap();
    let run = |options: &[&str]| {
        let jdix = fx.jdix();
        let mut command = fx.command("/bin/sh");
        command.args(["-c", "ulimit -n 256 && exec \"$@\"", "sh"]);
        command.arg(jdix.get_program()).args(["store", "gc"]);
        let out = command.args(options).output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        assert!(!err.contains("warning"), "{err}");
        let said = err.lines().find(|line| line.starts_with("400 "));
        said.unwrap_or_else(|| panic!("{err}")).to_owned()
    };
    let dry = run(&["--dry-run"]);
    let expected = dry.replace("would be deleted too", "deleted");
    assert_ne!(dry, expected);
    assert_eq!(run(&[]), expected);
    let mut kept = vec![first, last];
    kept.sort();
    assert_eq!(works(&fx), kept);
    assert_eq!(left_over(&fx), 0);
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_collection_leaves_nothing_wrong() {
    for step in ["detached a build", "forgot a build", "deleted a build"] {
        // The next command is a build or another collection.
        for collected in [false, true] {
            let Some(fx) = fixture(COPY) else { return };
            for text in ["first", "second", "third"] {
                edit(&fx, text);
                assert_success(&build(&fx));
            }
            let mut killed = fx.jdix();
            killed.args(["store", "gc"]);
            killed.env("JDIX_TEST_SHARE_KILL", step);
            assert_eq!(killed.output().unwrap().status.code(), None, "{step}");
            assert!(left_over(&fx) > 0, "{step}");
            if collected {
                gc(&fx, &[]);
                assert_eq!((works(&fx).len(), records(&fx)), (1, 1), "{step}");
                assert_eq!(left_over(&fx), 0, "{step}");
            }
            for text in ["third", "first", "second"] {
                edit(&fx, text);
                assert_eq!(crate::sharing::text(&build(&fx)), format!("{text}\n"));
            }
            gc(&fx, &[]);
            assert_eq!((works(&fx).len(), records(&fx)), (1, 1), "{step}");
            assert_eq!(left_over(&fx), 0, "{step}");
        }
    }
}

#[test]
fn builds_and_collections_of_builds_do_not_disturb_each_other() {
    let Some(fx) = fixture(COPY) else { return };
    // The same project in two checkouts, so that two commands can run.
    let checkouts = ["one", "two"].map(|name| {
        let dir = fx.base.join(name);
        fs::create_dir(&dir).unwrap();
        for path in list(&fx.flake) {
            fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
        }
        dir
    });
    for round in 0..6 {
        std::thread::scope(|scope| {
            for (n, dir) in checkouts.iter().enumerate() {
                let fx = &fx;
                scope.spawn(move || {
                    let expected = format!("{}\n", (round + n) % 3);
                    fs::write(dir.join("secret"), &expected).unwrap();
                    let link = dir.with_extension("link");
                    let mut command = fx.shim();
                    command.current_dir(dir).args(["build", ".#local", "-o"]);
                    let out = command.arg(&link).output().unwrap();
                    assert_success(&out);
                    assert_eq!(fs::read_to_string(&link).unwrap(), expected);
                });
                scope.spawn(|| gc(fx, &[]));
            }
        });
    }
    gc(&fx, &[]);
    assert_eq!(left_over(&fx), 0);
    assert!(works(&fx).len() <= 2, "{:?}", works(&fx));
    for (n, dir) in checkouts.iter().enumerate() {
        let text = fs::read_to_string(dir.with_extension("link")).unwrap();
        assert_eq!(text, format!("{}\n", (5 + n) % 3));
    }
}

#[test]
fn old_builds_go_without_a_command_for_it() {
    let Some(fx) = fixture(COPY) else { return };
    let old = added(&fx, || assert_success(&build(&fx)));
    let unused = || {
        for path in [notes(&old).remove(0), old.join("receipt.json"), old.clone()] {
            let file = fs::File::open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }
        for prefix in fx.prefixes() {
            age(&prefix.join("marker.json"));
        }
    };
    let other = |auto: &str| {
        let mut command = command(&fx, "other");
        let out = collecting(&mut command).env("JDIX_AUTO_GC", auto).output();
        let out = out.unwrap();
        assert_success(&out);
        stderr(&out)
    };
    unused();
    // The first time, it only looks.
    fs::remove_file(fx.root.join("gc.builds")).unwrap();
    other("true");
    assert!(old.exists());
    unused();
    other("false");
    assert!(old.exists());
    let err = other("true");
    assert!(
        err.contains("auto-gc: deleted 1 old local build, "),
        "{err}"
    );
    assert!(!old.exists());
    assert_eq!((records(&fx), left_over(&fx)), (0, 0));
    assert_eq!(text(&build(&fx)), "first\n");
}

/// A project with a development shell that has an input that no cache has.
fn shell_fixture() -> Option<Fixture> {
    let fx = fixture(COPY)?;
    let flake = fx.flake.join("flake.nix");
    let dev = "      dev = mk \"dev-${hello.name}\" { inherit stdenv local; };\n      fail = mk";
    let nix = fs::read_to_string(&flake).unwrap();
    let nix = nix.replacen("      fail = mk", dev, 1).replacen(
        "other stdenv local;",
        "other stdenv local dev;",
        1,
    );
    fs::write(&flake, nix).unwrap();
    Some(fx)
}

/// Run `args` in the shell.
fn in_shell(fx: &Fixture, options: &[&str], args: &[&str]) -> std::process::Command {
    let mut command = fx.shim();
    command.args(options).args(["develop", ".#dev", "-c"]);
    command.args(args);
    command
}

/// Build the inputs of the shell. The fixture's shell is no Bash, so what comes after
/// them fails, and this does the rest. The directory in which they were built.
fn shell_inputs(fx: &Fixture) -> PathBuf {
    let work = added(fx, || {
        let out = in_shell(fx, &[], &["/usr/bin/env"]).output().unwrap();
        assert!(!out.status.success());
    });
    // As jdix does before it runs the setup.
    fs::write(work.join("finished"), "").unwrap();
    work
}

/// Keep the shell as if it had been set up.
fn set_up(fx: &Fixture) {
    let drv = fx.eval_raw(".#dev.drvPath");
    let path = serde_json::json!({ "PATH": { "type": "exported", "value": "/s/bin" } });
    crate::keep_capture(fx, &drv, path);
}

/// Whether its inputs are built or, as here the second time, only its
/// environment is opened again.
#[test]
fn a_development_shell_notes_each_use() {
    let Some(fx) = shell_fixture() else { return };
    let work = shell_inputs(&fx);
    let note = notes(&work).remove(0);
    age(&note);
    set_up(&fx);
    let shell = || in_shell(&fx, &[], &["/usr/bin/env"]).output().unwrap();
    assert_success(&shell());
    assert_eq!(works(&fx), [&*work]);
    assert_eq!(notes(&work), [&*note]);
    assert!(!is_old(&note));

    // Also while another command builds, which holds this.
    age(&note);
    fs::remove_file(work.join("opened")).unwrap();
    let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
    runtime.lock().unwrap();
    assert_success(&shell());
    assert_eq!(notes(&work), [&*note]);
    // That command can have made the directory anew, so nothing says that its shell opened.
    assert!(!is_old(&note) && !work.join("opened").exists());
    runtime.unlock().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_development_shell_writes_nothing_into_the_directory_of_another_program() {
    let Some(fx) = shell_fixture() else { return };
    let work = shell_inputs(&fx);
    set_up(&fx);
    fs::remove_dir_all(&work).unwrap();
    fs::create_dir_all(work.join("store")).unwrap();
    let before = state(&work);
    let out = in_shell(&fx, &[], &["/usr/bin/env"]).output().unwrap();
    assert_success(&out);
    assert_eq!(state(&work), before);
}

#[cfg(target_os = "linux")]
#[test]
fn a_development_shell_works_without_its_directory() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let Some(fx) = shell_fixture() else { return };
    let work = shell_inputs(&fx);
    set_up(&fx);
    let script = "echo open; read line; echo \"still $line\"";
    let mut open = in_shell(&fx, &[], &["/bin/sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(open.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "open");

    // A later one replaces it, but it is still in use.
    edit(&fx, "second");
    let second = shell_inputs(&fx);
    gc(&fx, &[]);
    assert!(work.exists() && second.exists());

    // Neither the open one nor a new one needs the directory.
    let gone = fx.base.join("gone");
    fs::rename(&work, &gone).unwrap();
    edit(&fx, "first");
    let env = ["/bin/sh", "-c", "echo again"];
    for options in [&[][..], &["--offline"]] {
        let out = in_shell(&fx, options, &env).output().unwrap();
        assert_success(&out);
        assert_eq!(stdout(&out), "again\n");
    }
    assert!(!work.exists());
    open.stdin.take().unwrap().write_all(b"open\n").unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "still open");
    assert!(open.wait().unwrap().success());

    // Once it is closed, only the last one stays.
    fs::rename(&gone, &work).unwrap();
    let last = [&work, &second].map(|work| notes(work).remove(0));
    age(&last[1]);
    assert!(!is_old(&last[0]));
    gc(&fx, &[]);
    assert!(work.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_shell_that_fails_does_not_replace_one_that_opened() {
    let Some(fx) = shell_fixture() else { return };
    let good = shell_inputs(&fx);
    set_up(&fx);
    let open = || {
        in_shell(&fx, &["--offline"], &["/usr/bin/env"])
            .output()
            .unwrap()
    };
    assert_success(&open());
    // Something can still hold what it uses for a moment after it was closed.
    for path in list(&fx.root) {
        if path.join("marker.json").exists() {
            fs::remove_dir_all(path).unwrap();
        }
    }
    let failed = ["second", "third"].map(|text| {
        edit(&fx, text);
        shell_inputs(&fx)
    });
    gc(&fx, &[]);
    // The last failed one can have downloads.
    assert!(good.exists() && !failed[0].exists() && failed[1].exists());
}

/// It opens as an earlier jdix made it, but its directory is new and has nothing that
/// was set up.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_that_cannot_be_captured_again_does_not_replace_one_that_opened() {
    use jdix_flake::realise::Runtime;
    let Some(fx) = shell_fixture() else { return };
    let open = || {
        let out = in_shell(&fx, &[], &["/usr/bin/env"]).output().unwrap();
        assert_success(&out);
        stderr(&out)
    };
    let good = shell_inputs(&fx);
    set_up(&fx);
    open();
    assert!(good.join("opened").exists());

    edit(&fx, "second");
    let second = shell_inputs(&fx);
    set_up(&fx);
    let drv = fx.eval_raw(".#dev.drvPath");
    let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
    let mut kept: serde_json::Value = runtime.read().unwrap().unwrap();
    kept.as_object_mut().unwrap().remove("transform_version");
    runtime.publish(&kept).unwrap();
    drop(runtime);
    let marker = fx
        .root
        .join(kept["prefix"].as_str().unwrap())
        .join("marker.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("transform_version");
    fs::write(&marker, json.to_string()).unwrap();
    let old = second.join("old");
    fs::write(&old, "").unwrap();
    for warning in ["could not relocate", "within the last hour"] {
        let err = open();
        assert!(err.contains(warning), "{err}");
        assert!(!old.exists() && !second.join("opened").exists());
    }
    for path in list(&fx.root) {
        if path.join("marker.json").exists() {
            fs::remove_dir_all(path).unwrap();
        }
    }
    gc(&fx, &[]);
    assert!(good.exists() && second.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn replaced_development_shells_go() {
    let Some(fx) = shell_fixture() else { return };
    let build = added(&fx, || assert_success(&build(&fx)));
    let shells = ["second", "third", "fourth"].map(|text| {
        edit(&fx, text);
        shell_inputs(&fx)
    });
    // A shell that is being set up holds this from the start to the end. The collection
    // leaves the shells alone once it has waited long enough, here not at all.
    #[cfg(debug_assertions)]
    {
        // Closing the file would not be enough: a command that another test is just
        // starting can still share it, and the next collection doesn't wait.
        let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
        let _held = jdix_core::FileLock::exclusive(runtime).unwrap();
        let mut command = fx.jdix();
        let command = command.args(["store", "gc"]);
        assert_success(&command.env("JDIX_TEST_GC_WAITS", "0").output().unwrap());
        assert!(shells.iter().all(|shell| shell.exists()));
    }

    let (_, dry) = gc(&fx, &["--dry-run", "-v"]);
    for (n, shell) in shells.iter().enumerate() {
        let line = format!("old local build: {}\n", shell.display());
        assert_eq!(dry.contains(&line), n < 2, "{dry}");
    }
    let (_, err) = gc(&fx, &[]);
    assert!(err.contains("2 old local builds deleted, "), "{err}");
    let mut kept = vec![build.clone(), shells[2].clone()];
    kept.sort();
    assert_eq!(works(&fx), kept);
    assert_eq!(left_over(&fx), 0);

    // The automatic collection takes the last one, too, if it may.
    let other = |auto: &str| {
        let last = &shells[2];
        for path in [notes(last).remove(0), last.join("finished"), last.clone()] {
            let file = fs::File::open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }
        let mut command = command(&fx, "other");
        let out = collecting(&mut command).env("JDIX_AUTO_GC", auto).output();
        assert_success(&out.unwrap());
        last.exists()
    };
    assert!(other("false"));
    assert!(!other("true"));
    assert!(build.exists());
}
