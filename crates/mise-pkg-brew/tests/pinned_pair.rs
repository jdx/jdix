#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Offline smoke test for a real, pinned Homebrew bottle dependency pair.
//! Supply formula.json and the raw OCI indexes and archives under BREW_FIXTURES.
//! The fixtures stay local; this test does not execute package code.

use mise_pkg_brew::{BottleInput, Index, Target, install_pair};
use mise_pkg_core::{Availability, PackageRequest};
use std::{fs, path::PathBuf};

const NETCODE_INDEX_SHA256: &str =
    "45f8cdd0e082cf8e6935f3d0ba3f20270a4b4304a609529da7add0faccd26d2c";
const LIBSODIUM_INDEX_SHA256: &str =
    "33d17c1ec48963e4a2262d736a11dc04649564fee72d040bcbab087650a2c1fd";
const NETCODE_ARCHIVE_SHA256: &str =
    "52e5525e73bc330c34c755492331dd8031642475bbde56ca8d8183a73a385287";
const LIBSODIUM_ARCHIVE_SHA256: &str =
    "985f3f49a2187467eec50c288bb7d71ecd056cdec615441c1a12d8fa77db678a";

#[test]
#[ignore = "requires local pinned Homebrew formula, OCI index, and bottle fixtures"]
fn installs_pinned_netcode_and_libsodium_pair_offline() {
    let fixtures = PathBuf::from(std::env::var_os("BREW_FIXTURES").unwrap());
    let index = Index::from_reader(fs::File::open(fixtures.join("formula.json")).unwrap()).unwrap();
    let request = PackageRequest {
        name: "netcode".into(),
        version: "1.5.0".into(),
        outputs: vec![],
    };
    let Availability::Available(plan) = index.plan("x86_64_linux", &[request]).unwrap() else {
        panic!("missing netcode 1.5.0 bottle plan")
    };
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].name, "libsodium");
    assert_eq!(plan[0].version, "1.0.22");
    assert_eq!(plan[1].name, "netcode");
    assert_eq!(plan[1].version, "1.5.0");
    assert_eq!(plan[0].sha256, LIBSODIUM_ARCHIVE_SHA256);
    assert_eq!(plan[1].sha256, NETCODE_ARCHIVE_SHA256);

    let dependency_manifest = fs::read(fixtures.join("libsodium.json")).unwrap();
    let root_manifest = fs::read(fixtures.join("netcode.json")).unwrap();
    let dependency_archive = fs::read(fixtures.join("libsodium.tar.gz")).unwrap();
    let root_archive = fs::read(fixtures.join("netcode.tar.gz")).unwrap();
    assert_eq!(sha256(&dependency_manifest), LIBSODIUM_INDEX_SHA256);
    assert_eq!(sha256(&root_manifest), NETCODE_INDEX_SHA256);
    assert_eq!(sha256(&dependency_archive), LIBSODIUM_ARCHIVE_SHA256);
    assert_eq!(sha256(&root_archive), NETCODE_ARCHIVE_SHA256);

    let dependency_input = BottleInput {
        bottle: &plan[0],
        manifest_sha256: LIBSODIUM_INDEX_SHA256,
        manifest: &dependency_manifest,
        archive: &dependency_archive,
    };
    let root_input = BottleInput {
        bottle: &plan[1],
        manifest_sha256: NETCODE_INDEX_SHA256,
        manifest: &root_manifest,
        archive: &root_archive,
    };
    let parent = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()
        .unwrap();
    let prefix = parent.path().join("private");
    let installed = install_pair(
        dependency_input,
        root_input,
        Target::LinuxX86_64 { glibc: (2, 39) },
        &prefix,
    )
    .unwrap();

    assert_eq!(installed.prefix, prefix);
    assert!(installed.cc_args.iter().any(|arg| !arg.is_empty()));
    for path in [
        "opt/netcode/include/netcode.h",
        "opt/netcode/lib/libnetcode.so",
        "opt/libsodium/include/sodium.h",
        "opt/libsodium/lib/libsodium.so",
    ] {
        assert!(installed.prefix.join(path).is_file(), "missing {path}");
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
