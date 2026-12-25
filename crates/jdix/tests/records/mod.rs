//! Records that a full or failing disk, or another program, cut off. They are only ever
//! replaced as a whole, so no command leaves one like that.
use crate::sharing::{COPY, build, collecting, command, fixture, names, record, shared, text};
use crate::support::{Fixture, assert_success, stderr, stdout};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

fn path_of(fx: &Fixture, identity: &str) -> PathBuf {
    let name = format!("{}.json", hex::encode(Sha256::digest(identity)));
    fx.root.join("runtime").join(name)
}

fn damages(whole: &[u8]) -> [Vec<u8>; 4] {
    [
        Vec::new(),
        whole[..whole.len() / 2].to_vec(),
        vec![0; whole.len()],
        b"{}".to_vec(),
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

#[cfg(target_os = "linux")]
#[test]
fn the_receipt_of_a_development_shell_is_made_again() {
    let Some(fx) = fixture(COPY) else { return };
    let flake = fx.flake.join("flake.nix");
    let nix = fs::read_to_string(&flake).unwrap();
    let dev = r#"      dev = derivation {
        name = "dev-${hello.name}";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
      };
      fail = mk"#;
    let nix = nix.replacen("      fail = mk", dev, 1).replacen(
        "other stdenv local;",
        "other stdenv local dev;",
        1,
    );
    fs::write(&flake, nix).unwrap();
    let run = || {
        let mut command = fx.shim();
        command.args(["develop", ".#dev", "-c", "/usr/bin/env"]);
        command.output().unwrap()
    };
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
    for damaged in &damages(&whole)[..3] {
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
