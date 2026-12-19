use super::*;
use std::collections::BTreeSet;

const OUT: &str = "cccccccccccccccccccccccccccccccc-out";

fn outputs() -> BTreeMap<String, String> {
    [("out".to_owned(), OUT.to_owned())].into()
}

/// A plan whose builder is the host's `/bin/sh` running `script`, with
/// `$out` in `store` instead of `/nix/store`, and nothing to mount.
fn plan(builds: &Path, store: &Path, script: &str) -> StorePlan {
    let env = [
        ("out".to_owned(), store.join(OUT).display().to_string()),
        ("NIX_BUILD_TOP".to_owned(), "/build".to_owned()),
        ("TMPDIR".to_owned(), "/build/tmp".to_owned()),
        ("HOME".to_owned(), "/homeless-shelter".to_owned()),
        ("NOT_A_PATH".to_owned(), "/build".to_owned()),
    ]
    .into();
    StorePlan {
        id: "fixture".into(),
        directory: builds.join("fixture"),
        outputs: outputs(),
        builder: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        env,
        build_files: vec![("attrs".into(), "text".into())],
        build_paths: BTreeSet::from(["NIX_BUILD_TOP".into(), "TMPDIR".into()]),
        checks: Default::default(),
        closure: Default::default(),
        sandbox_paths: Vec::new(),
        kept: Default::default(),
        kept_closure: Default::default(),
        configd: false,
    }
}

fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let builds = root.path().join("builds");
    let store = root.path().join("store");
    fs::create_dir(&builds).unwrap();
    fs::create_dir(&store).unwrap();
    (root, builds, store)
}

fn ok() -> io::Result<()> {
    Ok(())
}

#[test]
fn builds_on_the_host_and_holds_the_output_out_of_the_store() {
    let (_root, builds, store) = dirs();
    let script =
        r#"mkdir -p "$out" && env > "$out/env" && pwd > "$out/pwd" && cat attrs > "$out/attrs""#;
    let built = plan(&builds, &store, script)
        .execute_unsandboxed_in(&store, &ok)
        .unwrap();
    let output = &built.outputs["out"];
    let path = builds.join("fixture").join(OUT);
    assert_eq!(output.object.path, path);
    assert_eq!(built.nar_hashes["out"], output.object.nar_hash);
    // The store path stays absent until realization imports the output,
    // and no claim is left.
    assert!(store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fs::read_dir(builds.join(CLAIMS)).unwrap().count(), 0);
    // Only the derivation's environment, with /build replaced where the
    // derivation said so, and the build files in the build directory.
    let build = builds.join("fixture/build");
    let env = fs::read_to_string(path.join("env")).unwrap();
    for line in [
        format!("NIX_BUILD_TOP={}", build.display()),
        format!("TMPDIR={}/tmp", build.display()),
        "HOME=/homeless-shelter".into(),
        "NOT_A_PATH=/build".into(),
    ] {
        assert!(env.lines().any(|l| l == line), "{line} in {env}");
    }
    let inherited: Vec<&str> = env
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k))
        .filter(|k| {
            ![
                "out",
                "NIX_BUILD_TOP",
                "TMPDIR",
                "HOME",
                "NOT_A_PATH",
                "PWD",
                "SHLVL",
                "_",
            ]
            .contains(k)
        })
        .collect();
    assert!(inherited.is_empty(), "{inherited:?}");
    assert_eq!(
        fs::read_to_string(path.join("pwd")).unwrap().trim(),
        build.display().to_string()
    );
    assert_eq!(fs::read_to_string(path.join("attrs")).unwrap(), "text");
    // The private build directory itself is gone.
    assert!(!build.exists());
}

#[test]
fn a_failed_build_removes_what_it_wrote_to_the_store() {
    let (_root, builds, store) = dirs();
    let script = r#"mkdir -p "$out/partial" && exit 3"#;
    let error = plan(&builds, &store, script)
        .execute_unsandboxed_in(&store, &ok)
        .unwrap_err();
    assert!(matches!(error, BuildError::Failed(_)), "{error}");
    assert!(store.join(OUT).symlink_metadata().is_err());
    assert!(!builds.join("fixture").exists());
    assert_eq!(fs::read_dir(builds.join(CLAIMS)).unwrap().count(), 0);
    // A builder that exits without its output fails as well.
    let error = plan(&builds, &store, "true")
        .execute_unsandboxed_in(&store, &ok)
        .unwrap_err();
    assert!(matches!(error, BuildError::Output(_)), "{error}");
}

#[test]
fn a_store_that_changed_during_the_build_is_not_trusted() {
    let (_root, builds, store) = dirs();
    let checks = std::cell::Cell::new(0);
    let check = || {
        checks.set(checks.get() + 1);
        if checks.get() > 1 {
            Err(io::Error::other("no longer the system store"))
        } else {
            Ok(())
        }
    };
    let script = r#"mkdir -p "$out""#;
    assert!(
        plan(&builds, &store, script)
            .execute_unsandboxed_in(&store, &check)
            .is_err()
    );
    assert!(store.join(OUT).symlink_metadata().is_err());
}

#[test]
fn existing_store_paths_and_live_claims_are_left_alone() {
    let (_root, builds, store) = dirs();
    // An object that is already there is never replaced or removed.
    fs::create_dir(store.join(OUT)).unwrap();
    fs::write(store.join(OUT).join("kept"), "valid").unwrap();
    let error = Claims::take(&builds, &store, &outputs()).err().unwrap();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert!(store.join(OUT).join("kept").exists());
    assert_eq!(fs::read_dir(builds.join(CLAIMS)).unwrap().count(), 0);
    fs::remove_dir_all(store.join(OUT)).unwrap();
    // A second build of the same output waits for the first.
    let first = Claims::take(&builds, &store, &outputs()).unwrap();
    fs::create_dir(store.join(OUT)).unwrap();
    let error = Claims::take(&builds, &store, &outputs()).err().unwrap();
    assert!(
        error.to_string().contains("another unsandboxed build"),
        "{error}"
    );
    assert!(store.join(OUT).exists());
    // Releasing removes what the claim's build wrote, then the claim.
    first.release().unwrap();
    assert!(store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fs::read_dir(builds.join(CLAIMS)).unwrap().count(), 0);
}

#[test]
fn the_next_build_clears_what_a_killed_build_left() {
    let (_root, builds, store) = dirs();
    // A killed build leaves its marker unlocked and its partial output.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(builds.join(CLAIMS))
        .unwrap();
    let left = "dddddddddddddddddddddddddddddddd-left";
    fs::write(builds.join(CLAIMS).join(left), "").unwrap();
    fs::create_dir_all(store.join(left).join("bin")).unwrap();
    fs::set_permissions(store.join(left), fs::Permissions::from_mode(0o555)).unwrap();
    // Names that are not store names are never taken for markers.
    fs::write(builds.join(CLAIMS).join("not-a-store-name"), "").unwrap();
    let claims = Claims::take(&builds, &store, &outputs()).unwrap();
    assert!(store.join(left).symlink_metadata().is_err());
    assert!(!builds.join(CLAIMS).join(left).exists());
    assert!(builds.join(CLAIMS).join("not-a-store-name").exists());
    drop(claims);
    assert!(!builds.join(CLAIMS).join(OUT).exists());
}

#[test]
fn outputs_that_are_already_valid_are_refused() {
    let (_root, builds, store) = dirs();
    let mut plan = plan(&builds, &store, "true");
    plan.kept.insert("out".into());
    let error = plan.execute_unsandboxed_in(&store, &ok).unwrap_err();
    assert!(matches!(error, Unsupported(_)), "{error}");
    assert!(!builds.join("fixture").exists());
}

#[test]
fn outputs_move_across_file_systems_by_copy() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(source.join("bin")).unwrap();
    fs::write(source.join("bin/tool"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(source.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("/nix/store/x-dep/lib", source.join("lib")).unwrap();
    let target = root.path().join("target");
    copy_tree(&source, &target, 0).unwrap();
    assert_eq!(
        fs::read_link(target.join("lib")).unwrap(),
        Path::new("/nix/store/x-dep/lib")
    );
    let mode = fs::metadata(target.join("bin/tool"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
    assert_eq!(fs::read(target.join("bin/tool")).unwrap(), b"#!/bin/sh\n");
}
