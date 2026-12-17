#![cfg(any(target_os = "linux", target_os = "macos"))]

use mise_pkg_nix_build::{BuildError, BuildPlan, Input, LockedFlake, StagedBuilder, StagedInput};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

const SOURCE: &str = include_str!("fixtures/native/flake.nix");
const LOCK: &str = include_str!("fixtures/native/flake.lock");
const EXE: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/sh";
const OBJECT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";

/// Replace the fixtures' system with this host's.
fn host_system(source: &str) -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    source.replace("x86_64-linux", &format!("{}-{os}", std::env::consts::ARCH))
}

/// A builder that runs in the host sandbox. On macOS that is a copy of the
/// host's `dash`, which needs only libSystem. macOS kills a copied platform
/// binary at exec unless it is signed again, and an ad hoc signature is part
/// of the bytes. Linux needs a static shell, which the host rarely provides.
fn trusted_shell() -> Vec<u8> {
    if cfg!(target_os = "macos") {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sh");
        fs::copy("/bin/dash", &path).unwrap();
        let status = std::process::Command::new("/usr/bin/codesign")
            .env_clear()
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&path)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "codesign failed");
        fs::read(path).unwrap()
    } else {
        fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap()
    }
}

struct Fixture {
    store: tempfile::TempDir,
    source: String,
    input: StagedInput,
    digest: [u8; 32],
}

impl Fixture {
    fn new(bytes: &[u8]) -> Self {
        let store = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = store.path().canonicalize().unwrap().join("private-tool");
        fs::create_dir_all(path.join("bin")).unwrap();
        let exe = path.join("bin/sh");
        fs::write(&exe, bytes).unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            store,
            source: host_system(SOURCE),
            input: StagedInput {
                input: Input::Source(OBJECT.into()),
                store_name: OBJECT.into(),
                path,
                closure: Default::default(),
                receipt_sha256: Sha256::digest(bytes).into(),
            },
            digest: Sha256::digest(bytes).into(),
        }
    }

    fn flake(&self) -> LockedFlake<'_> {
        LockedFlake {
            source: &self.source,
            source_sha256: Sha256::digest(&self.source).into(),
            lock: LOCK,
            lock_sha256: Sha256::digest(LOCK).into(),
            package: "default",
        }
    }

    fn plan(&self, flake: &LockedFlake<'_>, executable: &str) -> Result<BuildPlan, BuildError> {
        let builder = StagedBuilder {
            executable,
            executable_sha256: self.digest,
            input: &self.input,
        };
        BuildPlan::from_locked_flake(flake, &self.store.path().canonicalize()?, &builder)
    }
}

#[test]
fn planning_is_inert_and_binds_the_pins_selection_and_receipt() {
    let mut f = Fixture::new(b"never executed");
    let plan = f.plan(&f.flake(), EXE).unwrap();
    assert!(!plan.output_path().parent().unwrap().exists());
    assert_eq!(
        f.plan(&f.flake(), EXE).unwrap().recipe_id(),
        plan.recipe_id()
    );
    let mut selection = f.flake();
    selection.package = "missing";
    assert!(matches!(
        f.plan(&selection, EXE),
        Err(BuildError::Invalid(_))
    ));
    let mut flake = f.flake();
    flake.source_sha256[0] ^= 1;
    assert!(f.plan(&flake, EXE).is_err());
    let mut flake = f.flake();
    flake.lock_sha256[0] ^= 1;
    assert!(f.plan(&flake, EXE).is_err());
    let lock = format!("{LOCK}\n");
    flake.lock = &lock;
    flake.lock_sha256 = Sha256::digest(&lock).into();
    assert_ne!(f.plan(&flake, EXE).unwrap().recipe_id(), plan.recipe_id());
    f.input.receipt_sha256[0] ^= 1;
    assert_ne!(
        f.plan(&f.flake(), EXE).unwrap().recipe_id(),
        plan.recipe_id()
    );
    f.source.push('\n');
    let new = f.plan(&f.flake(), EXE).unwrap();
    f.source.pop();
    assert_ne!(
        new.recipe_id(),
        f.plan(&f.flake(), EXE).unwrap().recipe_id()
    );
}

#[test]
fn rejects_unsupported_packages_and_unbound_paths() {
    let mut f = Fixture::new(b"never executed");
    let original = f.source.clone();
    for path in [
        "/bin/sh",
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool-extra/bin/sh",
        &EXE.replace("/bin/", "/bin/../bin/"),
        &EXE.replace("/bin/", "//bin/"),
    ] {
        f.source = original.replace(EXE, path);
        assert!(f.plan(&f.flake(), path).is_err(), "{path}");
    }
    f.source = original.replace("inherit system;", "inherit system; PATH = \"\";");
    assert!(matches!(
        f.plan(&f.flake(), EXE),
        Err(BuildError::Unsupported(_))
    ));
    f.source = original.replace("40 + 2", "/nix/store/unbound");
    assert!(f.plan(&f.flake(), EXE).is_err());
    f.source = original;
    assert!(f.plan(&f.flake(), "/bin/sh").is_err());
    let mut flake = f.flake();
    flake.lock = "{}";
    flake.lock_sha256 = Sha256::digest("{}").into();
    assert!(matches!(f.plan(&flake, EXE), Err(BuildError::Invalid(_))));
    let path = f.input.path.join("bin/sh");
    fs::remove_file(&path).unwrap();
    symlink("/bin/sh", path).unwrap();
    assert!(f.plan(&f.flake(), EXE).is_err());
}

#[test]
fn rejects_builder_changes_before_planning_and_execution() {
    let f = Fixture::new(b"never executed");
    let plan = f.plan(&f.flake(), EXE).unwrap();
    let out = plan.output_path();
    fs::write(f.input.path.join("bin/sh"), "replacement").unwrap();
    assert!(matches!(
        f.plan(&f.flake(), EXE),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        plan.execute_trusted(),
        Err(BuildError::Invalid(_))
    ));
    assert!(!out.parent().unwrap().exists());
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"
)]
fn locked_flake_builds_offline_without_nix() {
    let mut f = Fixture::new(&trusted_shell());
    f.source = f.source.replace(
        "test ! -e /bin/sh",
        "test ! -e /proc/self/fd/9; test ! -e /proc/self/fd/117; test ! -e /bin/sh",
    );
    let plan = f.plan(&f.flake(), EXE).unwrap();
    let out = plan.output_path();
    let built = plan.execute_trusted().unwrap();
    assert_eq!(built.path, out);
    assert_eq!(fs::read(out).unwrap(), b"42\n");
}

#[path = "native/bundle.rs"]
mod bundle;
