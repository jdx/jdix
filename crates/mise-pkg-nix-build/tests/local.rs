#![cfg(any(target_os = "linux", target_os = "macos"))]
use mise_pkg_nix_build::{FetchedSources, LocalFlake};
use mise_pkg_store::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

fn no_network(_: &str) -> std::io::Result<std::io::Empty> {
    panic!("input-free flake attempted a download")
}

#[test]
fn local_package_uses_only_the_selected_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let flake = include_bytes!("fixtures/native/flake.nix");
    fs::write(root.join("flake.nix"), flake).unwrap();
    fs::write(root.join(".env"), b"excluded").unwrap();
    let snapshot = LocalFlake::snapshot(root, |path| path != Path::new(".env")).unwrap();
    let expected = nar_from_files([("flake.nix", flake.as_slice(), false)]).unwrap();
    assert_eq!(snapshot.nar(), expected);
    assert_eq!(snapshot.nar_hash(), nar_hash(&expected));
    dir.close().unwrap();
    let inputs = snapshot.fetch(no_network).unwrap();
    let closure = snapshot
        .closure(&inputs, "x86_64-linux", "default")
        .unwrap();
    assert!(closure.drv_path.ends_with("-answer.drv"));
    assert_eq!(closure.derivations.len(), 1);
}

#[test]
fn local_lock_binds_the_fetched_graph_even_after_edits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let lock = include_str!("fixtures/native/flake.lock");
    fs::write(
        root.join("flake.nix"),
        include_bytes!("fixtures/native/flake.nix"),
    )
    .unwrap();
    fs::write(root.join("flake.lock"), lock).unwrap();
    let snapshot = LocalFlake::snapshot(root, |_| true).unwrap();
    fs::write(root.join("flake.lock"), "corrupt").unwrap();
    let inputs = snapshot.fetch(no_network).unwrap();
    assert_eq!(inputs.lock(), lock);
    snapshot
        .closure(&inputs, "x86_64-linux", "default")
        .unwrap();
    let other = format!("{lock} ");
    let wrong = FetchedSources::fetch(&other, Sha256::digest(&other).into(), no_network).unwrap();
    assert!(snapshot.closure(&wrong, "x86_64-linux", "default").is_err());
}

#[test]
fn a_broken_lock_link_is_not_an_absent_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("flake.nix"), b"{}").unwrap();
    symlink("missing", root.join("flake.lock")).unwrap();
    assert!(LocalFlake::snapshot(root, |_| true).is_err());
}
