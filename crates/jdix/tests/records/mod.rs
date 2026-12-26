//! Records that a full or failing disk, or another program, cut off. They are only ever
//! replaced as a whole, so no command leaves one like that. And records of a form that a
//! later version could write, which nothing may replace.
use crate::sharing::{COPY, build, collecting, command, fixture, names, record, shared, text};
use crate::support::{Fixture, assert_success, stderr, stdout};
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn path_of(fx: &Fixture, identity: &str) -> PathBuf {
    let name = format!("{}.json", hex::encode(Sha256::digest(identity)));
    fx.root.join("runtime").join(name)
}

fn damages(whole: &[u8]) -> [Vec<u8>; 3] {
    [
        Vec::new(),
        whole[..whole.len() / 2].to_vec(),
        vec![0; whole.len()],
    ]
}

/// Whether `out` tells about the damaged record at `path`.
fn tells(out: &Output, path: &Path) -> bool {
    let said = format!("ignoring the damaged record {}: ", path.display());
    stderr(out).contains(&said)
}

/// `run` has to work beside each damaged form of the record, and write it again.
fn repairs(record: &Path, run: impl Fn() -> Output) {
    let whole = fs::read(record).unwrap();
    serde_json::from_slice::<serde_json::Value>(&whole).unwrap();
    for damaged in damages(&whole) {
        fs::write(record, &damaged).unwrap();
        let out = run();
        assert_success(&out);
        assert!(tells(&out, record), "{}", stderr(&out));
        let now = fs::read(record).unwrap();
        assert_ne!(now, damaged);
        serde_json::from_slice::<serde_json::Value>(&now).unwrap();
        let out = run();
        assert_success(&out);
        assert!(!tells(&out, record), "{}", stderr(&out));
    }
}

#[test]
fn a_package_is_checked_again() {
    let Some(fx) = fixture(COPY) else { return };
    let run = || command(&fx, "other").output().unwrap();
    let first = run();
    assert_success(&first);
    let first = PathBuf::from(stdout(&first).trim());
    let record = path_of(&fx, &format!("output:{}", fx.out_path("other")));
    repairs(&record, || {
        let out = run();
        let path = PathBuf::from(stdout(&out).trim());
        assert_eq!(fs::read_to_string(path.join("file")).unwrap(), "other\n");
        out
    });
    // What an earlier command printed can still be in use.
    assert_eq!(fs::read_to_string(first.join("file")).unwrap(), "other\n");
}

#[test]
fn a_local_build_is_made_again() {
    let Some(fx) = fixture(COPY) else { return };
    let first = build(&fx);
    assert_eq!(text(&first), "first\n");
    repairs(&record(&fx), || {
        let out = build(&fx);
        assert_eq!(text(&out), "first\n");
        out
    });
    assert_eq!(text(&first), "first\n");
}

#[test]
fn a_question_about_a_package_does_not_fail() {
    let Some(fx) = fixture(COPY) else { return };
    assert_success(&command(&fx, "other").output().unwrap());
    let record = path_of(&fx, &format!("output:{}", fx.out_path("other")));
    fs::write(&record, "{").unwrap();
    let out = fx.shim().args(["path-info", ".#other"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out).trim(), fx.out_path("other"));
    assert!(tells(&out, &record), "{}", stderr(&out));
    // Only a command that makes the package again replaces the record.
    assert_eq!(fs::read_to_string(&record).unwrap(), "{");
}

/// A development shell `dev` whose inputs are all in the cache.
#[cfg(target_os = "linux")]
fn develop(fx: &Fixture) -> Command {
    develop_with(fx, "")
}

/// [develop], with more `inputs`.
#[cfg(target_os = "linux")]
fn develop_with(fx: &Fixture, inputs: &str) -> Command {
    let flake = fx.flake.join("flake.nix");
    let nix = fs::read_to_string(&flake).unwrap();
    if !nix.contains("local dev;") {
        let dev = r#"      dev = derivation {
        name = "dev-${hello.name}";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
      };
      fail = mk"#;
        let dev = dev.replace("system stdenv;", &format!("system stdenv {inputs};"));
        let nix = nix.replacen("      fail = mk", &dev, 1).replacen(
            "other stdenv local;",
            "other stdenv local dev;",
            1,
        );
        fs::write(&flake, nix).unwrap();
    }
    let mut command = fx.shim();
    command.args(["develop", ".#dev", "-c", "/usr/bin/env"]);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn the_receipt_of_a_development_shell_is_made_again() {
    let Some(fx) = fixture(COPY) else { return };
    let run = || develop(&fx).output().unwrap();
    // The fixture's shell is no Bash, so what comes after the inputs fails.
    let first = stderr(&run());
    let drv = fx.eval_raw(".#dev.drvPath");
    let record = path_of(&fx, &format!("devshell:{drv}"));
    let whole = fs::read(&record).unwrap_or_else(|err| panic!("{err}: {first}"));
    for damaged in damages(&whole) {
        fs::write(&record, damaged).unwrap();
        let out = run();
        assert!(tells(&out, &record), "{}", stderr(&out));
        assert_eq!(fs::read(&record).unwrap(), whole);
        assert!(!tells(&run(), &record));
    }
}

/// Nobody knows which objects a damaged record named, so all of them stay.
#[test]
fn a_collection_keeps_every_object() {
    let Some(fx) = fixture(COPY) else { return };
    assert_success(&command(&fx, "other").output().unwrap());
    let other = path_of(&fx, &format!("output:{}", fx.out_path("other")));
    let whole = fs::read(&other).unwrap();
    // `other` has no link. Without its prefix nothing uses its object any more.
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    let before = names(&shared(&fx));
    assert!(!before.is_empty());
    let said = "not deleting unused store objects";
    for damaged in &damages(&whole) {
        fs::write(&other, damaged).unwrap();
        let out = collecting(&mut command(&fx, "stdenv")).output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        assert!(err.contains(said), "{err}");
        assert!(err.contains(&*other.to_string_lossy()), "{err}");
        assert!(names(&shared(&fx)).is_superset(&before));
        assert_eq!(&fs::read(&other).unwrap(), damaged);
    }
    // As the message says.
    fs::remove_file(&other).unwrap();
    let out = collecting(&mut command(&fx, "stdenv")).output().unwrap();
    assert_success(&out);
    assert!(!stderr(&out).contains(said), "{}", stderr(&out));
    assert!(!names(&shared(&fx)).is_superset(&before));
}

/// `whole` as a later version could write it: with other forms of `fields`.
fn newer(whole: &[u8], fields: &[&str]) -> String {
    let mut record: serde_json::Value = serde_json::from_slice(whole).unwrap();
    for field in fields {
        let old = record.pointer_mut(field).unwrap();
        *old = serde_json::json!({ "is": old.take() });
    }
    record["version"] = 7.into();
    record.to_string()
}

/// No command may change `record` or anything it could need, once it has a form of a later
/// version. Each of `needing` has to fail, and to say what to do.
fn stays(fx: &Fixture, record: &Path, text: &str, needing: &mut [Command]) {
    fs::write(record, text).unwrap();
    let objects = names(&shared(fx));
    let unchanged = |what: &str| {
        assert_eq!(fs::read_to_string(record).unwrap(), text, "{what}");
        assert!(names(&shared(fx)).is_superset(&objects), "{what}");
    };
    let said = format!("cannot use {}: ", record.display());
    for command in &mut *needing {
        let out = collecting(command).output().unwrap();
        let err = stderr(&out);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains(&said), "{command:?}: {err}");
        assert!(err.contains("A newer jdix may have written it. It can be deleted"));
        unchanged(&format!("{command:?}"));
    }
    // Afterwards, no prefix uses the objects.
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    unchanged("store gc");
    let out = collecting(&mut command(fx, "stdenv")).output().unwrap();
    assert_success(&out);
    let err = stderr(&out);
    assert!(err.contains("not deleting unused store objects"), "{err}");
    assert!(err.contains(&*record.to_string_lossy()), "{err}");
    unchanged("automatic collection");
}

fn run(fx: &Fixture, attr: &str) -> Command {
    let mut command = fx.shim();
    command.args(["run", &format!(".#{attr}")]);
    command
}

#[test]
fn a_newer_record_of_a_package_stays() {
    let Some(fx) = fixture(COPY) else { return };
    for fields in [&["/root"][..], &["/prefix"], &["/narinfos"]] {
        assert_success(&command(&fx, "other").output().unwrap());
        let record = path_of(&fx, &format!("output:{}", fx.out_path("other")));
        let text = newer(&fs::read(&record).unwrap(), fields);
        let mut needing = [command(&fx, "other"), run(&fx, "other")];
        stays(&fx, &record, &text, &mut needing);
        // As the message says.
        fs::remove_file(&record).unwrap();
    }
}

#[test]
fn a_newer_record_of_a_local_build_stays() {
    let Some(fx) = fixture(COPY) else { return };
    for fields in [&["/pin"][..], &["/prefix"], &["/shared/objects"]] {
        assert_eq!(text(&build(&fx)), "first\n");
        let record = record(&fx);
        let newer = newer(&fs::read(&record).unwrap(), fields);
        let work = fs::read_dir(fx.root.join("local")).unwrap();
        let work = work.map(|entry| entry.unwrap().path()).next().unwrap();
        let receipt = fs::read(work.join("receipt.json")).unwrap();
        let mut needing = [command(&fx, "local"), run(&fx, "local")];
        stays(&fx, &record, &newer, &mut needing);
        assert_eq!(fs::read(work.join("receipt.json")).unwrap(), receipt);
        fs::remove_file(&record).unwrap();
    }
}

/// The record of what evaluation built and read.
fn import_record(fx: &Fixture) -> PathBuf {
    let [dir] = &crate::ifd::builds(fx)[..] else {
        panic!()
    };
    let key = dir.file_name().unwrap().to_str().unwrap();
    path_of(fx, &key.replacen("import-", "import:", 1))
}

fn evaluate(fx: &Fixture) -> Command {
    let mut command = fx.jdix();
    command.args(["eval", "--raw", ".#one.name"]);
    command
}

#[test]
fn what_evaluation_read_is_built_again() {
    let Some(fx) = crate::ifd::fixture() else {
        return;
    };
    assert_success(&evaluate(&fx).output().unwrap());
    repairs(&import_record(&fx), || evaluate(&fx).output().unwrap());
}

#[test]
fn a_newer_record_of_what_evaluation_read_stays() {
    let Some(fx) = crate::ifd::fixture() else {
        return;
    };
    // This also looks for old builds the first time.
    let collect = || {
        let out = collecting(&mut command(&fx, "stdenv")).output().unwrap();
        assert_success(&out);
        stderr(&out)
    };
    collect();
    for fields in [&["/pin"][..], &["/shared"], &["/shared/objects"]] {
        assert_success(&evaluate(&fx).output().unwrap());
        let record = import_record(&fx);
        let whole = fs::read(&record).unwrap();
        let [dir] = &crate::ifd::builds(&fx)[..] else {
            panic!()
        };
        let files = || {
            let entries = fs::read_dir(dir).unwrap();
            let mut paths: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
            paths.sort();
            paths
        };
        // Old enough to go.
        for path in files().into_iter().filter(|path| path.is_file()) {
            let file = fs::File::open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
        }
        let opened = fs::File::open(dir).unwrap();
        opened.set_modified(std::time::UNIX_EPOCH).unwrap();
        let before = files();
        let text = newer(&whole, fields);
        let mut needing = [evaluate(&fx), command(&fx, "one")];
        stays(&fx, &record, &text, &mut needing);
        assert_eq!(files(), before);
        // With a record that this version knows, it goes.
        fs::write(&record, &whole).unwrap();
        let err = collect();
        assert!(!dir.exists() && !record.exists(), "{err}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn newer_records_of_a_development_shell_stay() {
    let Some(fx) = fixture(COPY) else { return };
    develop(&fx).output().unwrap();
    let drv = fx.eval_raw(".#dev.drvPath");
    let receipt = path_of(&fx, &format!("devshell:{drv}"));
    let whole = fs::read(&receipt).unwrap();
    for field in ["/receipt", "/receipt/drv_path", "/receipt/narinfos"] {
        let text = newer(&whole, &[field]);
        stays(&fx, &receipt, &text, &mut [develop(&fx)]);
        fs::write(&receipt, &whole).unwrap();
    }

    let path = serde_json::json!({ "PATH": { "type": "exported", "value": "/s/bin" } });
    crate::keep_capture(&fx, &drv, path);
    assert_success(&develop(&fx).output().unwrap());
    let capture = path_of(&fx, &format!("devenv-v2:{drv}"));
    let whole = fs::read(&capture).unwrap();
    for field in ["/prefix", "/outputs", "/transform_version"] {
        let text = newer(&whole, &[field]);
        let mut dev = fx.jdix();
        dev.args(["dev", ".#dev", "--", "/usr/bin/env"]);
        stays(&fx, &capture, &text, &mut [develop(&fx), dev]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_newer_record_of_a_shells_own_builds_stays() {
    let Some(fx) = fixture(COPY) else { return };
    // The fixture's shell is no Bash, so what comes after the inputs fails, and the next
    // command makes them again.
    let run = || develop_with(&fx, "local").output().unwrap();
    let first = stderr(&run());
    let drv = fx.eval_raw(".#dev.drvPath");
    let record = path_of(&fx, &format!("shell-objects:{drv}"));
    let whole = fs::read(&record).unwrap_or_else(|err| panic!("{err}: {first}"));
    let builds = || {
        let mut found = Vec::new();
        let mut pending = vec![fx.root.join("local")];
        while let Some(path) = pending.pop() {
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            }
            found.push((path, meta.ino(), meta.modified().unwrap()));
        }
        found.sort();
        found
    };
    for field in ["/pin", "/shared", "/shared/objects"] {
        let before = builds();
        let text = newer(&whole, &[field]);
        fs::write(&record, &text).unwrap();
        let out = run();
        let said = format!("cannot use {}: ", record.display());
        assert!(stderr(&out).contains(&said), "{}", stderr(&out));
        assert_eq!(fs::read_to_string(&record).unwrap(), text);
        assert_eq!(builds(), before);
    }
    for damaged in damages(&whole) {
        fs::write(&record, damaged).unwrap();
        assert!(tells(&run(), &record));
        assert_eq!(fs::read(&record).unwrap(), whole);
    }
}

/// These can come right again without anybody losing the record.
#[test]
fn a_record_that_cannot_be_opened_stays() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["other", "local"] {
        assert_success(&command(&fx, attr).output().unwrap());
        let record = match attr {
            "local" => record(&fx),
            _ => path_of(&fx, &format!("output:{}", fx.out_path(attr))),
        };
        let whole = fs::read(&record).unwrap();
        let said = format!("cannot read {}: ", record.display());
        let refused = || {
            let out = command(&fx, attr).output().unwrap();
            assert!(!out.status.success());
            assert!(stderr(&out).contains(&said), "{}", stderr(&out));
        };
        fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read it anyway.
        if fs::read(&record).is_err() {
            refused();
        }
        fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&record).unwrap(), whole);

        let away = record.with_extension("away");
        fs::rename(&record, &away).unwrap();
        symlink(&away, &record).unwrap();
        refused();
        assert_eq!(fs::read_link(&record).unwrap(), away);
        assert_eq!(fs::read(&away).unwrap(), whole);
        fs::rename(&away, &record).unwrap();
        assert_success(&command(&fx, attr).output().unwrap());
    }
}
