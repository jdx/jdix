use super::{EXE, Fixture, LOCK};
use mise_pkg_nix_build::{BuildError, BuildPlan, LockedFlakeBundle, StagedBuilder};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;

type Sources = BTreeMap<String, String>;

fn sources() -> Sources {
    BTreeMap::from([
        (
            "flake.nix".into(),
            include_str!("../fixtures/native-bundle/flake.nix")
                .replace("x86_64-linux", &format!("{}-linux", std::env::consts::ARCH)),
        ),
        (
            "package.nix".into(),
            include_str!("../fixtures/native-bundle/package.nix").into(),
        ),
    ])
}

fn pinned(files: &Sources) -> LockedFlakeBundle<'_> {
    LockedFlakeBundle {
        sources: files,
        sources_sha256: LockedFlakeBundle::digest(files).unwrap(),
        lock: LOCK,
        lock_sha256: Sha256::digest(LOCK).into(),
        package: "default",
    }
}

impl Fixture {
    fn bundle(&self, flake: &LockedFlakeBundle<'_>) -> Result<BuildPlan, BuildError> {
        let builder = StagedBuilder {
            executable: EXE,
            executable_sha256: self.digest,
            input: &self.input,
        };
        BuildPlan::from_locked_flake_bundle(flake, &self.store.path().canonicalize()?, &builder)
    }
}

#[test]
fn digest_frames_paths_and_contents_in_sorted_order() {
    let mut files = Sources::from([("flake.nix".into(), "abc".into()), ("a".into(), "é".into())]);
    assert_eq!(
        hex::encode(LockedFlakeBundle::digest(&files).unwrap()),
        "2f9569d0c8bbda3701bce403d22171f102745f89e2f68c3242208e26dffe219e"
    );
    files.insert("a".into(), "bc".into());
    let first = LockedFlakeBundle::digest(&files).unwrap();
    files.remove("a");
    files.insert("ab".into(), "c".into());
    assert_ne!(first, LockedFlakeBundle::digest(&files).unwrap());
}

#[test]
fn bounds_apply_to_the_whole_bundle_before_evaluation() {
    let mut files = Sources::new();
    assert!(LockedFlakeBundle::digest(&files).is_err());
    files.insert("flake.nix".into(), "x".into());
    files.insert("unused".into(), "x".repeat(1024 * 1024));
    assert!(LockedFlakeBundle::digest(&files).is_err());
    files.remove("unused");
    files.insert("a".repeat(513), String::new());
    assert!(LockedFlakeBundle::digest(&files).is_err());
    files.remove(&"a".repeat(513));
    files.extend((0..128).map(|i| (i.to_string(), String::new())));
    assert!(LockedFlakeBundle::digest(&files).is_err());
}

#[test]
fn pins_include_undemanded_sources_and_the_separate_lock() {
    let f = Fixture::new(b"never executed");
    let mut files = sources();
    files.insert("unused.nix".into(), "throw \"unused\"".into());
    let mut bundle = pinned(&files);
    let original = f.bundle(&bundle).unwrap();
    for path in files.keys() {
        let mut changed = files.clone();
        changed.get_mut(path).unwrap().push('\n');
        let stale = LockedFlakeBundle {
            sources: &changed,
            ..bundle
        };
        assert!(
            matches!(f.bundle(&stale), Err(BuildError::Invalid(msg)) if msg.contains("digest mismatch"))
        );
        let new = f.bundle(&pinned(&changed)).unwrap();
        assert_ne!(new.recipe_id(), original.recipe_id(), "{path}");
    }
    let lock = format!("{LOCK}\n");
    bundle.lock = &lock;
    assert!(f.bundle(&bundle).is_err());
    bundle.lock_sha256 = Sha256::digest(&lock).into();
    assert_ne!(f.bundle(&bundle).unwrap().recipe_id(), original.recipe_id());
    let oversized = format!("{LOCK}{}", " ".repeat(16 * 1024));
    bundle.lock = &oversized;
    bundle.lock_sha256 = Sha256::digest(&oversized).into();
    assert!(matches!(f.bundle(&bundle), Err(BuildError::Invalid(msg)) if msg.contains("16 KiB")));
    assert_eq!(f.store.path().read_dir().unwrap().count(), 1);
}

#[test]
fn authenticated_sources_cannot_grant_builder_or_import_access() {
    let f = Fixture::new(b"never executed");
    let mut files = sources();
    let package = files.remove("package.nix").unwrap();
    assert!(f.bundle(&pinned(&files)).is_err());
    files.insert("package.nix".into(), package.replace(EXE, "/bin/sh"));
    assert!(f.bundle(&pinned(&files)).is_err());
    files.insert(
        "package.nix".into(),
        package.replace("40 2", &format!(r#""{EXE}""#)),
    );
    assert!(matches!(
        f.bundle(&pinned(&files)),
        Err(BuildError::Unsupported(_))
    ));
    files.insert("package.nix".into(), package);
    let plan = f.bundle(&pinned(&files)).unwrap();
    fs::write(f.input.path.join("bin/sh"), b"replacement").unwrap();
    assert!(matches!(
        plan.execute_trusted(),
        Err(BuildError::Invalid(_))
    ));
    assert!(f.bundle(&pinned(&files)).is_err());
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn two_file_build_requires_the_original_import_pin() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let f = Fixture::new(&shell);
    let mut files = sources();
    let original = pinned(&files);
    let pin = original.sources_sha256;
    let result = f.bundle(&original).unwrap().execute_trusted().unwrap();
    assert_eq!(fs::read(result.path).unwrap(), b"42\n");

    let changed = files["package.nix"].replace("40 2", "41 2");
    files.insert("package.nix".into(), changed);
    let stale = LockedFlakeBundle {
        sources_sha256: pin,
        ..pinned(&files)
    };
    assert!(
        matches!(f.bundle(&stale), Err(BuildError::Invalid(msg)) if msg.contains("digest mismatch"))
    );
    let updated = f
        .bundle(&pinned(&files))
        .unwrap()
        .execute_trusted()
        .unwrap();
    assert_ne!(result.recipe_id, updated.recipe_id);
    assert_eq!(fs::read(updated.path).unwrap(), b"43\n");
}
