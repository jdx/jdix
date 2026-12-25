//! The directory of a local build says which output of which project used it
//! last, and when. Nothing depends on these notes, so without them, or if one
//! can't be written, everything works as before.
use crate::sharing::{COPY, build, command, edit, fixture, text};
use crate::support::{Fixture, assert_success, stderr, stdout};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    let freed = err.strip_prefix("1 old local build would be deleted too\n");
    assert!(freed.unwrap().ends_with("iB would be freed\n"), "{err}");

    fs::remove_file(&link).unwrap();
    let (out, err) = dry_run(&[]);
    assert!(out.ends_with("\n3 store paths would be deleted\n"), "{out}");
    let start = "2 old local builds would be deleted too\n";
    assert!(err.starts_with(start), "{err}");
    assert_eq!(dry_run(&["--quiet"]), (out.clone(), String::new()));

    // A build in another process holds this.
    let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
    runtime.lock().unwrap();
    let (busy, err) = dry_run(&[]);
    assert_eq!(busy, out);
    let start = "not looking for old local builds while another jdix uses them\n";
    assert!(err.starts_with(start), "{err}");
    drop(runtime);

    let records = list(&fx.root.join("runtime"));
    for record in records.iter().filter(|path| path.is_file()) {
        fs::write(record, "{").unwrap();
    }
    let (unread, err) = dry_run(&[]);
    assert_eq!(unread, out);
    let start = "warning: not looking for old local builds: cannot read the record of ";
    assert!(err.starts_with(start), "{err}");
}

/// Whether its inputs are built or, as here the second time, only its
/// environment is opened again.
#[cfg(target_os = "linux")]
#[test]
fn a_development_shell_notes_each_use() {
    let Some(fx) = fixture(COPY) else { return };
    // A shell with an input that no cache has.
    let flake = fx.flake.join("flake.nix");
    let dev = "      dev = mk \"dev-${hello.name}\" { inherit stdenv local; };\n      fail = mk";
    let nix = fs::read_to_string(&flake).unwrap();
    let nix = nix.replacen("      fail = mk", dev, 1).replacen(
        "other stdenv local;",
        "other stdenv local dev;",
        1,
    );
    fs::write(&flake, nix).unwrap();
    let shell = || {
        let mut command = fx.shim();
        command.args(["develop", ".#dev", "-c", "/usr/bin/env"]);
        command.output().unwrap()
    };
    // The fixture's shell is no Bash, so what comes after the inputs fails.
    assert!(!shell().status.success());
    let work = works(&fx).remove(0);
    let note = notes(&work).remove(0);
    age(&note);
    let drv = fx.eval_raw(".#dev.drvPath");
    let path = serde_json::json!({ "PATH": { "type": "exported", "value": "/s/bin" } });
    crate::keep_capture(&fx, &drv, path);
    assert_success(&shell());
    assert_eq!(works(&fx), [&*work]);
    assert_eq!(notes(&work), [&*note]);
    assert!(!is_old(&note));
}
