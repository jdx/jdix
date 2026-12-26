#![cfg(any(target_os = "linux", target_os = "macos"))]
use jdix_nix_build::{FetchedSources, Installable, LocalFlake};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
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
    assert_eq!(snapshot.try_nar().unwrap(), expected);
    assert_eq!(snapshot.nar_hash(), nar_hash(&expected));
    dir.close().unwrap();
    let fresh = LargeSource::verify(&expected, snapshot.nar_hash()).unwrap();
    let source = snapshot.source().unwrap();
    assert_eq!(source.nar_hash(), fresh.nar_hash());
    assert_eq!(source.source_path().unwrap(), fresh.source_path().unwrap());
    assert_eq!(source.file("flake.nix").unwrap(), flake);
    assert!(source.file(".env").is_err());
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
    assert!(
        snapshot
            .plan_evaluation(&wrong, "x86_64-linux", Installable::Package(""), &[], &[])
            .is_err()
    );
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
    let verified = LargeSource::verify(snapshot.try_nar().unwrap(), snapshot.nar_hash()).unwrap();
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
    use jdix_nix_eval::{Error, verified::resolve_installable_at};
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
    let verified = LargeSource::verify(snapshot.try_nar().unwrap(), snapshot.nar_hash()).unwrap();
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

#[test]
fn git_revision_and_store_paths_match_nix_2_36() {
    use serde_json::{Value, json};

    const REV: &str = "b37160411402e355f45975292665ac26258403dc";
    const SHORT: &str = "b371604";
    const MODIFIED: u64 = 1_781_518_272;
    const DATE: &str = "20260615101112";

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("sub")).unwrap();
    for path in ["flake.nix", "sub/flake.nix"] {
        fs::write(root.join(path), include_bytes!("fixtures/local-git.nix")).unwrap();
    }
    // The fixture files are those of the real Git checkout used for the
    // Nix 2.36 comparison, with "other" changed for the dirty cases.
    for (dirty, hash, root_path, targets) in [
        (
            false,
            "sha256-gLJ4vCCjkF4Vt6kqfgFSgtJuOb66l/tvHJP+1D82KM0=",
            "/nix/store/8aanp401jivvvyzgs9i7biw9ffrfx7g9-source",
            [
                (
                    "",
                    "4m9fsmxa8k1j22aaai7987nqz5nhgiqi",
                    "801xk26jdp1r1w0w8gasbbv37djqkkrl",
                ),
                (
                    "sub",
                    "azik89haxn5aby33jv0kagyi44zb5ndw",
                    "4ka3qvc83m7x9ma2i3wcyciiqjz2ga29",
                ),
            ],
        ),
        (
            true,
            "sha256-SVcSpr3H2jFVW3FKSRRiHdz1dWCZNU+7qCJisoTmjm4=",
            "/nix/store/b1yzij8vaadhpz2w1afy1crnj558pyyp-source",
            [
                (
                    "",
                    "s5gvvsxhssw0np9aq3ii5s04gzzlcj38",
                    "lrjsmqkj3gqqqf4vzjxb1xwpgbzfna9v",
                ),
                (
                    "sub",
                    "19sq4xpmbb0iin77i78f3pkv03wpilrx",
                    "b30zh7inxg3hp3f4p1rf411d0770w2k6",
                ),
            ],
        ),
    ] {
        fs::write(
            root.join("other"),
            if dirty { "dirty\n" } else { "clean\n" },
        )
        .unwrap();
        for (flake_dir, drv, out) in targets {
            let snapshot = LocalFlake::snapshot_at(root, flake_dir, |_| true).unwrap();
            let snapshot = if dirty {
                snapshot.with_dirty_git_revision(REV, MODIFIED)
            } else {
                snapshot.with_git_revision(REV, MODIFIED, Some(1))
            }
            .unwrap();
            let inputs = snapshot.fetch(no_network).unwrap();
            let result = snapshot
                .closure(&inputs, "x86_64-linux", "default")
                .unwrap();
            let drv_json = &result.derivations[&result.drv_path].json;
            let observed: Value =
                serde_json::from_str(drv_json["env"]["metadata"].as_str().unwrap()).unwrap();
            let rev = (!dirty).then_some(REV);
            let short = (!dirty).then_some(SHORT);
            let count = (!dirty).then_some(1);
            let dirty_rev = dirty.then(|| format!("{REV}-dirty"));
            let dirty_short = dirty.then(|| format!("{SHORT}-dirty"));
            let selected_path = if flake_dir.is_empty() {
                root_path.into()
            } else {
                format!("{root_path}/{flake_dir}")
            };
            assert_eq!(
                observed,
                json!({
                    "rev": rev, "shortRev": short, "revCount": count,
                    "lastModified": MODIFIED, "lastModifiedDate": DATE,
                    "dirtyRev": dirty_rev, "dirtyShortRev": dirty_short, "submodules": false,
                    "infoRev": rev, "infoShortRev": short, "infoCount": count,
                    "infoModified": MODIFIED, "infoModifiedDate": DATE,
                    "infoDirtyRev": dirty_rev, "infoDirtyShortRev": dirty_short,
                    "infoSubmodules": false,
                    "narHash": hash, "rootPath": root_path, "selectedPath": selected_path,
                })
            );
            assert_eq!(snapshot.nar_hash(), hash);
            assert_eq!(
                result.drv_path,
                format!("/nix/store/{drv}-revision-fixture.drv")
            );
            assert_eq!(
                result.outputs()["out"],
                format!("/nix/store/{out}-revision-fixture")
            );
            assert_eq!(result.sources, [root_path.to_owned()].into());
        }
    }
}

#[test]
fn local_git_metadata_requires_a_full_revision() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("flake.nix"), "{}").unwrap();
    for rev in ["0123456", "0".repeat(40).as_str(), "F".repeat(40).as_str()] {
        let snapshot = LocalFlake::snapshot(root, |_| true).unwrap();
        assert!(snapshot.with_git_revision(rev, 1, None).is_err());
        let snapshot = LocalFlake::snapshot(root, |_| true).unwrap();
        assert!(snapshot.with_dirty_git_revision(rev, 1).is_err());
    }
}

#[test]
fn gitlinks_obey_root_relative_selection_for_nested_flakes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("app")).unwrap();
    fs::write(
        root.join("app/flake.nix"),
        include_bytes!("fixtures/native/flake.nix"),
    )
    .unwrap();
    fs::write(root.join("app/module"), "ordinary file").unwrap();
    let gitlinks = ["module".into(), "missing/child".into()].into();
    let snapshot = |include_module| {
        LocalFlake::snapshot_at_with_gitlinks(
            root,
            "app",
            |path| include_module || path != Path::new("module"),
            &gitlinks,
        )
        .unwrap()
    };
    let missing = LocalFlake::snapshot_at(root, "app", |_| true).unwrap();
    assert_eq!(
        snapshot(true).try_nar().unwrap(),
        missing.try_nar().unwrap()
    );
    fs::create_dir(root.join("module")).unwrap();
    let expected = LocalFlake::snapshot_at(root, "app", |_| true).unwrap();
    fs::remove_dir(root.join("module")).unwrap();
    fs::write(root.join("module"), "replacement").unwrap();
    assert_ne!(
        LocalFlake::snapshot_at(root, "app", |_| true)
            .unwrap()
            .try_nar()
            .unwrap(),
        expected.try_nar().unwrap()
    );
    assert_eq!(
        snapshot(false).try_nar().unwrap(),
        missing.try_nar().unwrap()
    );
    assert_eq!(
        snapshot(true).try_nar().unwrap(),
        expected.try_nar().unwrap()
    );
    fs::remove_file(root.join("module")).unwrap();
    symlink("app", root.join("module")).unwrap();
    let selected = snapshot(true);
    assert_eq!(selected.try_nar().unwrap(), expected.try_nar().unwrap());
    assert!(LocalFlake::snapshot_at_with_gitlinks(root, "module", |_| true, &gitlinks).is_err());
    selected
        .closure(
            &selected.fetch(no_network).unwrap(),
            "x86_64-linux",
            "default",
        )
        .unwrap();
}

#[test]
fn generated_package_uses_only_the_explicit_directory_and_nested_snapshot() {
    use jdix_nix_build::{EvaluationStep, ImportedOutput};

    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("sub");
    fs::create_dir(&nested).unwrap();
    fs::write(dir.path().join("flake.nix"), "abort \"wrong root\"").unwrap();
    fs::write(nested.join("flake.nix"), r#"{
        outputs = {self}: let
            mk = name: derivation { inherit name; system = "x86_64-linux"; builder = "/never-run"; };
        in {
            packages.x86_64-linux.default = mk (import (mk "generator") + self.shortRev);
        };
    }"#).unwrap();
    let snapshot = LocalFlake::snapshot_at(dir.path(), "sub", |_| true)
        .unwrap()
        .with_git_revision("0123456789abcdef0123456789abcdef01234567", 1, None)
        .unwrap();
    dir.close().unwrap();
    let inputs = snapshot.fetch(no_network).unwrap();
    let request = Installable::Package("");
    let plan = |imports: &[ImportedOutput<'_>]| {
        snapshot
            .plan_evaluation(&inputs, "x86_64-linux", request, &[], imports)
            .unwrap()
    };
    let EvaluationStep::NeedsOutput { producer, .. } = plan(&[]) else {
        panic!()
    };
    assert!(producer.drv_path.ends_with("-generator.drv"));
    let nar = nar_from_files([("default.nix", b"\"answer-\"".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let output =
        ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &source)
            .unwrap();
    let EvaluationStep::Resolved(result) = plan(&[output]) else {
        panic!()
    };
    assert!(result.closure.drv_path.ends_with("-answer-0123456.drv"));
    assert!(
        snapshot
            .resolve_installable(&inputs, "x86_64-linux", request)
            .is_err()
    );
}

#[path = "local/imports.rs"]
mod imports;

#[path = "local/snapshots.rs"]
mod snapshots;
