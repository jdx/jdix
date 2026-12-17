#![cfg(any(target_os = "linux", target_os = "macos"))]
use mise_pkg_nix_build::{FetchedSources, Installable, LocalFlake};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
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

#[test]
fn nested_flake_selects_its_lock_and_shares_the_source_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("sub")).unwrap();
    let lock = include_str!("fixtures/native/flake.lock");
    let flake = r#"{
      outputs = { self }: let package = derivation {
        name = import ../sibling.nix;
        system = "x86_64-linux";
        builder = "/ignore";
        archiveRoot = self.sourceInfo.outPath;
        selectedDir = self.outPath;
      }; in {
        packages.x86_64-linux.default = package;
        devShells.x86_64-linux.default = package;
        apps.x86_64-linux.default = { type = "app"; program = "${package}/bin/run"; };
      };
    }"#;
    for (name, contents) in [
        ("flake.nix", "throw \"wrong flake\""),
        ("flake.lock", "unused root lock"),
        ("sibling.nix", "\"from-sibling\""),
        ("sub/flake.nix", flake),
        ("sub/flake.lock", lock),
    ] {
        fs::write(root.join(name), contents).unwrap();
    }
    let snapshot = LocalFlake::snapshot_at(root, "sub", |_| true).unwrap();
    let verified = LargeSource::verify(snapshot.nar(), snapshot.nar_hash()).unwrap();
    let root_path = verified.source_path().unwrap();
    dir.close().unwrap();
    let inputs = snapshot.fetch(no_network).unwrap();
    assert_eq!(inputs.lock(), lock);
    let package = snapshot
        .closure(&inputs, "x86_64-linux", "default")
        .unwrap();
    assert_eq!(package.sources, [root_path.clone()].into());
    let env = &package.derivations[&package.drv_path].json["env"];
    assert_eq!(env["name"], "from-sibling");
    assert_eq!(env["archiveRoot"], root_path);
    assert_eq!(env["selectedDir"], format!("{root_path}/sub"));

    let shell = snapshot
        .installable_closure(&inputs, "x86_64-linux", Installable::DevShell(None))
        .unwrap();
    assert_eq!(shell.drv_path, package.drv_path);
    let app = snapshot
        .resolve_installable(&inputs, "x86_64-linux", Installable::App(None))
        .unwrap();
    assert_eq!(app.closure.drv_path, package.drv_path);
    assert_eq!(
        app.program,
        Some(format!("{}/bin/run", package.outputs()["out"]))
    );
}

#[test]
fn nested_flake_selection_cannot_escape_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("flake.nix"), b"{}").unwrap();
    fs::write(root.join("sub/flake.nix"), b"{}").unwrap();
    for path in ["../", "sub/..", "sub/", "/sub", "missing"] {
        assert!(
            LocalFlake::snapshot_at(root, path, |_| true).is_err(),
            "{path}"
        );
    }
    symlink("missing", root.join("sub/flake.lock")).unwrap();
    assert!(LocalFlake::snapshot_at(root, "sub", |_| true).is_err());
}

#[test]
fn nested_flake_selection_requires_the_named_directory() {
    use mise_pkg_nix_eval::{Error, verified::resolve_installable_at};
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("sub/nested")).unwrap();
    fs::write(
        root.join("sub/nested/flake.nix"),
        include_bytes!("fixtures/native/flake.nix"),
    )
    .unwrap();
    symlink("sub", root.join("alias")).unwrap();
    symlink("sub/nested", root.join("leaf")).unwrap();

    let snapshot = LocalFlake::snapshot_at(root, "sub/nested", |_| true).unwrap();
    let inputs = snapshot.fetch(no_network).unwrap();
    let verified = LargeSource::verify(snapshot.nar(), snapshot.nar_hash()).unwrap();
    for alias in ["alias/nested", "leaf"] {
        let local = LocalFlake::snapshot_at(root, alias, |_| true);
        let direct = resolve_installable_at(
            inputs.lock(),
            &verified,
            alias,
            &BTreeMap::new(),
            "x86_64-linux",
            Installable::Package("default"),
        );
        assert!(local.is_err(), "snapshot selected {alias}");
        assert_eq!(direct, Err(Error::InvalidSourcePath), "evaluated {alias}");
    }
}
