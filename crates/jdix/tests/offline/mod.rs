//! `--offline` after an edit: the objects are in the shared store, and jdix
//! has kept their signed metadata.
use crate::sharing::{
    COPY, archives, build, collecting, command, damage, data, edit, fixture, name_of, names,
    remove, shared, text,
};
use crate::support::{Fixture, assert_success, stderr};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

/// A build of `attr` with `--offline` and only a cache on the network, which
/// then answers nothing. `keys` replaces the trusted ones.
pub(crate) fn offline_command(fx: &Fixture, attr: &str, keys: Option<&str>) -> Command {
    let mut command = command(fx, attr);
    let config = command
        .get_envs()
        .find(|(name, _)| *name == "NIX_CONFIG")
        .and_then(|(_, value)| value?.to_str())
        .unwrap()
        .replace("file://", "https://localhost:1");
    let config = match (keys, config.split_once("trusted-public-keys")) {
        (Some(keys), Some((rest, _))) => format!("{rest}trusted-public-keys = {keys}\n"),
        _ => config,
    };
    command.env("NIX_CONFIG", config).arg("--offline");
    command
}

fn offline(fx: &Fixture) -> Output {
    offline_command(fx, "local", None).output().unwrap()
}

fn kept(fx: &Fixture) -> PathBuf {
    fx.root.join("runtime/narinfos")
}

/// The file kept for `attr`.
fn file(fx: &Fixture, attr: &str) -> PathBuf {
    kept(fx).join(format!("{}.narinfo", &name_of(fx, attr)[..32]))
}

fn refused(out: &Output) -> String {
    let err = stderr(out);
    assert_ne!(out.status.code(), Some(0), "{err}");
    err
}

#[test]
fn an_edit_builds_offline() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    edit(&fx, "second");
    assert_eq!(text(&offline(&fx)), "second\n");
    // What isn't here can't be had.
    refused(&offline_command(&fx, "other", None).output().unwrap());
    // Without the files it is as in jdix 1.5.
    remove(&kept(&fx));
    edit(&fx, "third");
    refused(&offline(&fx));
    assert_eq!(text(&build(&fx)), "third\n");
    edit(&fx, "fourth");
    assert_eq!(text(&offline(&fx)), "fourth\n");
}

#[test]
fn only_known_fields_of_signed_objects_are_kept() {
    let Some(fx) = fixture(COPY) else { return };
    let sh = fx.cache.join(file(&fx, "sh").file_name().unwrap());
    let sent = fs::read_to_string(&sh).unwrap();
    fs::write(&sh, format!("{sent}X-Token: secret\n")).unwrap();
    assert_eq!(text(&build(&fx)), "first\n");
    assert_eq!(fs::read_to_string(file(&fx, "sh")).unwrap(), sent);
    let expected = ["sh", "stdenv"].map(|attr| file(&fx, attr));
    let expected = expected.map(|path| path.file_name().unwrap().to_str().unwrap().to_owned());
    assert_eq!(names(&kept(&fx)), expected.into());
    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(kept(&fx)), 0o700);
    assert_eq!(mode(file(&fx, "sh")), 0o600);
}

#[test]
fn a_damaged_file_is_refused_offline_and_replaced_online() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let path = file(&fx, "sh");
    let good = fs::read_to_string(&path).unwrap();
    let hash = good.split("NarHash: sha256:").nth(1).unwrap();
    let other = if hash.starts_with('0') { '1' } else { '0' };
    let changed = good.replace(&hash[..52], &format!("{other}{}", &hash[1..52]));
    assert_ne!(changed, good);
    let stdenv = fs::read_to_string(file(&fx, "stdenv")).unwrap();
    let long = "x".repeat(70_000);
    let bad = ["", &good[..good.len() / 2], &changed, &stdenv, &long];
    for (round, bad) in bad.into_iter().enumerate() {
        fs::write(&path, bad).unwrap();
        // A build that jdix has already asks for no metadata.
        edit(&fx, &format!("round {round}"));
        let err = refused(&offline(&fx));
        assert!(err.contains("is damaged"), "{err}");
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(err.contains("without --offline"), "{err}");
        // Online nothing reads it.
        assert_eq!(text(&build(&fx)), format!("round {round}\n"));
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
    }
    let elsewhere = fx.base.join("elsewhere");
    fs::write(&elsewhere, &good).unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&elsewhere, &path).unwrap();
    edit(&fx, "fourth");
    assert!(refused(&offline(&fx)).contains("is damaged"));
}

#[test]
fn the_keys_that_are_trusted_now_decide() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    edit(&fx, "second");
    let foreign = "other-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
    let out = offline_command(&fx, "local", Some(foreign)).output();
    let err = refused(&out.unwrap());
    // As if no cache had it. The file is good for whoever trusts its key.
    let missing = format!("{}/bin/sh is not in the binary cache", name_of(&fx, "sh"));
    assert!(err.contains(&missing), "{err}");
    assert!(!err.contains("is damaged"), "{err}");
    // The right name with another key is a wrong signature.
    let trusted = fs::read_to_string(file(&fx, "sh")).unwrap();
    let name = trusted.split("Sig: ").nth(1).unwrap();
    let name = name.split(':').next().unwrap();
    let wrong = foreign.replace("other-1", name);
    let out = offline_command(&fx, "local", Some(&wrong)).output();
    let err = refused(&out.unwrap());
    assert!(err.contains("is damaged"), "{err}");
    assert_eq!(text(&offline(&fx)), "second\n");
}

/// jdix 1.5 has only receipts for the packages that it got from a cache. Using
/// one again keeps its metadata, without asking a cache.
#[test]
fn a_replayed_receipt_keeps_its_metadata() {
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["sh", "stdenv"] {
        assert_success(&command(&fx, attr).output().unwrap());
    }
    remove(&kept(&fx));
    // Once from the finished prefixes, and once without them.
    for round in ["first", "second"] {
        for attr in ["sh", "stdenv"] {
            let out = offline_command(&fx, attr, None).output().unwrap();
            assert_success(&out);
            assert!(file(&fx, attr).exists(), "{round}");
        }
        edit(&fx, round);
        assert_eq!(text(&offline(&fx)), format!("{round}\n"));
        remove(&kept(&fx));
        for entry in fs::read_dir(&fx.root).unwrap() {
            let path = entry.unwrap().path();
            if path.join("marker.json").exists() {
                remove(&path);
            }
        }
    }
}

#[test]
fn a_damaged_object_is_not_used_offline() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    damage(&fx);
    edit(&fx, "second");
    let err = refused(&offline(&fx));
    assert!(err.contains(&name_of(&fx, "sh")), "{err}");
    assert!(err.contains("can't download it again offline"), "{err}");
    assert!(data(&fx).exists());
    assert_eq!(text(&build(&fx)), "second\n");
    edit(&fx, "third");
    assert_eq!(text(&offline(&fx)), "third\n");
}

/// A cache on this machine can send a damaged object, also if it lacks the
/// metadata. The object stays until its replacement is there.
#[test]
fn a_damaged_object_is_replaced_from_a_local_cache() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let good = fs::read(data(&fx)).unwrap();
    for attr in ["sh", "stdenv"] {
        fs::remove_file(fx.cache.join(file(&fx, attr).file_name().unwrap())).unwrap();
    }
    let offline = || command(&fx, "local").arg("--offline").output().unwrap();
    // For the finished build, which needs the object too, and for a new one.
    for round in ["first", "second"] {
        edit(&fx, round);
        damage(&fx);
        let bad = fs::read(data(&fx)).unwrap();
        archives(&fx, false);
        for _ in 0..2 {
            let err = refused(&offline());
            assert!(err.contains(&name_of(&fx, "sh")), "{err}");
            assert!(err.contains("without --offline repairs it"), "{err}");
            assert_eq!(fs::read(data(&fx)).unwrap(), bad);
        }
        archives(&fx, true);
        let out = offline();
        assert_eq!(text(&out), format!("{round}\n"));
        assert!(stderr(&out).contains("replaced it from a cache"));
        assert_eq!(fs::read(data(&fx)).unwrap(), good);
    }
}

#[test]
fn metadata_that_stays_after_a_collection_is_reported() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    remove(&kept(&fx));
    symlink(&fx.flake, kept(&fx)).unwrap();
    let out = collecting(&mut command(&fx, "stdenv")).output().unwrap();
    assert_success(&out);
    let err = stderr(&out);
    assert!(
        err.contains("could not remove the signed metadata"),
        "{err}"
    );
}

#[test]
fn collection_removes_what_no_object_needs() {
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["local", "other"] {
        assert_success(&command(&fx, attr).output().unwrap());
    }
    assert!(file(&fx, "other").exists());
    let left = kept(&fx).join(".narinfo-left");
    fs::write(&left, "").unwrap();
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    assert_success(&collecting(&mut command(&fx, "stdenv")).output().unwrap());
    assert!(!shared(&fx).join(name_of(&fx, "other")).exists());
    assert!(!file(&fx, "other").exists() && !left.exists());
    assert!(file(&fx, "sh").exists());
    archives(&fx, false);
    edit(&fx, "second");
    assert_eq!(text(&offline(&fx)), "second\n");
}
