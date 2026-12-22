//! Reuse by fingerprint: a sealed prefix nothing changed is reused from its
//! manifest without reading its bytes. Every change, and every manifest it
//! cannot trust, falls back to the full check, which alone fails a reuse.
use super::existing::supports_reuse;
use super::{Path, StoreObject, fs, input, private, symlink};
use crate::fingerprint::FULL_CHECKS;
use crate::{Check, Report, record_fingerprint, relocate_trees, verify_relocated_trees_with};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

struct Fixture {
    _source: super::Temp,
    prefix: super::Temp,
    _state: super::Temp,
    manifest: PathBuf,
    trees: Vec<(StoreObject, PathBuf)>,
    report: Report,
}

impl Fixture {
    /// A relocated prefix and the manifest its sealing recorded.
    fn new() -> Option<Self> {
        let source = private();
        let objects = ['3', '4'].map(|id| StoreObject {
            store_path: format!("/nix/store/{}-print", id.to_string().repeat(32)),
            nar_hash: format!("sha256:{}", "0".repeat(52)),
        });
        let root = input(source.path(), &objects[0]);
        fs::create_dir_all(root.join("share/doc")).unwrap();
        fs::write(root.join("share/doc/readme"), "plain text").unwrap();
        fs::write(
            root.join("share/script"),
            format!("#!{}/bin/sh\n", objects[1].store_path),
        )
        .unwrap();
        symlink("doc/readme", root.join("share/link")).unwrap();
        fs::write(input(source.path(), &objects[1]), b"inert").unwrap();
        let trees: Vec<_> = objects
            .iter()
            .map(|object| (object.clone(), input(source.path(), object)))
            .collect();
        let prefix = private();
        let state = private();
        let manifest = state.path().join("manifest");
        let report = relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
        // A host that labels prefixes refuses to record them.
        if !supports_reuse(prefix.path()) {
            return None;
        }
        record_fingerprint(prefix.path(), &report, &manifest).unwrap();
        // ctime has the resolution of the kernel's clock tick. Tests change
        // the prefix later than that.
        std::thread::sleep(std::time::Duration::from_millis(50));
        Some(Self {
            _source: source,
            prefix,
            _state: state,
            manifest,
            trees,
            report,
        })
    }

    fn file(&self, path: &str) -> PathBuf {
        self.report.objects[0].path.join(path)
    }

    /// Reuse by fingerprint, and whether the full check ran.
    fn reuse(&self) -> (std::io::Result<Report>, bool) {
        let before = FULL_CHECKS.get();
        let reused = verify_relocated_trees_with(
            &self.trees,
            self.prefix.path(),
            Check::Fingerprint(&self.manifest),
        );
        (reused, FULL_CHECKS.get() != before)
    }

    /// Reused from the manifest without the full check.
    fn fast(&self) {
        let (reused, full) = self.reuse();
        assert_eq!(reused.unwrap(), self.report);
        assert!(!full);
    }

    /// The full check ran and passed, and the next reuse is fast again.
    fn full_then_fast(&self) {
        let (reused, full) = self.reuse();
        assert_eq!(reused.unwrap(), self.report);
        assert!(full);
        self.fast();
    }

    /// The full check ran and failed.
    fn fails(&self) {
        let (reused, full) = self.reuse();
        assert!(reused.is_err());
        assert!(full);
    }

    /// Change a sealed directory's entries, then seal it again.
    fn in_directory(&self, dir: &str, change: impl FnOnce(&Path)) {
        let dir = self.file(dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        change(&dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
}

#[test]
fn reuses_a_sealed_prefix_without_reading_it() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.fast();
    fixture.fast();
    // Check::Full reads every byte whatever the manifest says.
    let before = FULL_CHECKS.get();
    let full = verify_relocated_trees_with(&fixture.trees, fixture.prefix.path(), Check::Full);
    assert_eq!(full.unwrap(), fixture.report);
    assert_eq!(FULL_CHECKS.get(), before + 1);
    // Without a manifest, the full check writes one.
    fs::remove_file(&fixture.manifest).unwrap();
    fixture.full_then_fast();
    let mode = fixture
        .manifest
        .symlink_metadata()
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn an_edit_that_keeps_size_and_mtime_still_fails() {
    use rustix::fs::{AtFlags, CWD, Timestamps, utimensat};
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let file = fixture.file("share/doc/readme");
    let meta = file.symlink_metadata().unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, "plain TEXT").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    let times = Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec() as _,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec() as _,
        },
    };
    utimensat(CWD, &file, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
    let after = file.symlink_metadata().unwrap();
    assert_eq!(
        (after.len(), after.mtime(), after.mtime_nsec()),
        (meta.len(), meta.mtime(), meta.mtime_nsec())
    );
    fixture.fails();
    // It keeps failing: a failed check records nothing.
    fixture.fails();
}

#[test]
fn a_replaced_or_rechmodded_file_is_checked_in_full() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    // The same bytes under a new inode pass the full check.
    fixture.in_directory("share", |dir| {
        fs::copy(dir.join("script"), dir.join("copy")).unwrap();
        fs::set_permissions(dir.join("copy"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::rename(dir.join("copy"), dir.join("script")).unwrap();
    });
    fixture.full_then_fast();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let file = fixture.file("share/doc/readme");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fixture.full_then_fast();
}

#[test]
fn added_and_removed_entries_fail() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.in_directory("share/doc", |dir| fs::write(dir.join("extra"), "").unwrap());
    fixture.fails();
    fixture.in_directory("share/doc", |dir| {
        fs::remove_file(dir.join("extra")).unwrap()
    });
    fixture.full_then_fast();
    std::thread::sleep(std::time::Duration::from_millis(50));
    fixture.in_directory("share", |dir| fs::remove_file(dir.join("link")).unwrap());
    fixture.fails();
}

#[test]
fn untrusted_manifests_are_ignored() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let original = fs::read(&fixture.manifest).unwrap();
    let rewrite = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = original.clone();
        change(&mut bytes);
        fs::write(&fixture.manifest, bytes).unwrap();
        fs::set_permissions(&fixture.manifest, fs::Permissions::from_mode(0o600)).unwrap();
    };
    // Another format version.
    let format = crate::fingerprint::MAGIC.len();
    rewrite(&|bytes| bytes[format] ^= 1);
    fixture.full_then_fast();
    // A build that counts other kinds of files, whose counts and dangling
    // paths this one would read as something else.
    let kind = original
        .windows(8)
        .position(|name| name == b"elf_file")
        .unwrap();
    rewrite(&|bytes| bytes[kind] ^= 1);
    fixture.full_then_fast();
    // Another device for the prefix itself, the first recorded entry,
    // as after a restore from backup or a copy to another volume.
    let len = original.len();
    let snapshot = fs::read(&fixture.manifest).unwrap();
    assert_eq!(snapshot, original);
    let dev = len
        - crate::fingerprint::snapshot(fixture.prefix.path())
            .unwrap()
            .len()
        + 8
        + 1;
    rewrite(&|bytes| bytes[dev] ^= 1);
    fixture.full_then_fast();
    // A truncated manifest.
    rewrite(&|bytes| bytes.truncate(bytes.len() - 1));
    fixture.full_then_fast();
    // A manifest others may write.
    fs::set_permissions(&fixture.manifest, fs::Permissions::from_mode(0o620)).unwrap();
    let (reused, full) = fixture.reuse();
    assert_eq!(reused.unwrap(), fixture.report);
    assert!(full);
    // The manifest of another closure is not this one's.
    let before = FULL_CHECKS.get();
    let other = verify_relocated_trees_with(
        &fixture.trees[..1],
        fixture.prefix.path(),
        Check::Fingerprint(&fixture.manifest),
    );
    assert!(other.is_err());
    assert_eq!(FULL_CHECKS.get(), before + 1);
}

#[test]
fn a_prefix_made_again_at_the_same_path_is_checked_in_full() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let old = fs::read(&fixture.manifest).unwrap();
    for entry in fs::read_dir(fixture.prefix.path()).unwrap() {
        crate::remove_tree(&entry.unwrap().path()).unwrap();
    }
    let report = relocate_trees(&fixture.trees, fixture.prefix.path(), fixture.prefix.path());
    assert_eq!(report.unwrap(), fixture.report);
    // The old manifest, bound to the same prefix and closure, is left in
    // place: the new trees' inodes and ctimes differ from those it records.
    fs::write(&fixture.manifest, &old).unwrap();
    fixture.full_then_fast();
    assert_ne!(fs::read(&fixture.manifest).unwrap(), old);
}

#[test]
fn a_failed_check_discards_the_manifest() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.in_directory("share/doc", |dir| fs::write(dir.join("extra"), "").unwrap());
    fixture.fails();
    assert!(!fixture.manifest.exists());
}

// Enough entries for the recorded paths to be checked on several threads.
#[test]
fn a_large_prefix_is_checked_on_several_threads() {
    let source = private();
    let object = StoreObject {
        store_path: format!("/nix/store/{}-many", "5".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    let root = input(source.path(), &object);
    fs::create_dir_all(&root).unwrap();
    for i in 0..5000 {
        fs::write(root.join(format!("f{i:05}")), b"").unwrap();
    }
    let trees = vec![(object, root)];
    let prefix = private();
    let state = private();
    let manifest = state.path().join("manifest");
    let report = relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
    if !supports_reuse(prefix.path()) {
        return;
    }
    record_fingerprint(prefix.path(), &report, &manifest).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let reuse = || {
        let before = FULL_CHECKS.get();
        let reused =
            verify_relocated_trees_with(&trees, prefix.path(), Check::Fingerprint(&manifest));
        (reused.map(|_| ()), FULL_CHECKS.get() != before)
    };
    assert!(matches!(reuse(), (Ok(()), false)));
    // A file in the last thread's share.
    let file = report.objects[0].path.join("f04999");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(reuse(), (Ok(()), true)));
    assert!(matches!(reuse(), (Ok(()), false)));
}

#[test]
fn recorded_paths_stay_inside_the_prefix() {
    let entry = |relative: &[u8]| {
        let mut bytes = (relative.len() as u64).to_le_bytes().to_vec();
        bytes.extend(relative);
        bytes.push(b'f');
        bytes.extend([0; 11 * 8]);
        bytes
    };
    let entries = |paths: &[&[u8]]| {
        paths
            .iter()
            .flat_map(|path| entry(path))
            .collect::<Vec<_>>()
    };
    let recorded = |paths: &[&[u8]]| crate::fingerprint::recorded(&entries(paths)).map(|r| r.len());
    assert_eq!(recorded(&[b"", b"/a", b"/a/b"]), Some(3));
    for paths in [
        &[][..],
        &[&b"/a"[..]],
        &[b"", b""],
        &[b"", b"a"],
        &[b"", b"/../a"],
        &[b"", b"/a/.."],
        &[b"", b"/./a"],
        &[b"", b"//a"],
        &[b"", b"/a/"],
    ] {
        assert_eq!(recorded(paths), None, "{paths:?}");
    }
    let whole = entries(&[b"", b"/a"]);
    for len in (1..whole.len()).filter(|&len| len != entry(b"").len()) {
        assert!(
            crate::fingerprint::recorded(&whole[..len]).is_none(),
            "{len}"
        );
    }
}

// A prefix that cannot even be walked goes to the full check, and when that
// fails too the manifest goes with it.
#[test]
fn an_unwalkable_prefix_that_fails_discards_the_manifest() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let doc = fixture.file("share/doc");
    fs::set_permissions(&doc, fs::Permissions::from_mode(0o000)).unwrap();
    let (reused, full) = fixture.reuse();
    fs::set_permissions(&doc, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(reused.is_err());
    assert!(full);
    assert!(!fixture.manifest.exists());
}

// A prefix that fails the checks made before anything else loses its
// manifest too.
#[test]
fn a_prefix_that_fails_its_precheck_discards_the_manifest() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let prefix = fixture.prefix.path();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o755)).unwrap();
    let (reused, _) = fixture.reuse();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(reused.is_err());
    assert!(!fixture.manifest.exists());
}

// A file at the manifest's name that is not a manifest is never replaced or
// removed: not by recording, a failed check, or forgetting.
#[test]
fn a_file_that_is_not_a_manifest_is_left_alone() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let other = fixture.manifest.with_file_name("other");
    fs::write(&other, b"not a fingerprint").unwrap();
    assert!(record_fingerprint(fixture.prefix.path(), &fixture.report, &other).is_err());
    crate::forget_fingerprint(&other);
    assert_eq!(fs::read(&other).unwrap(), b"not a fingerprint");
    // In the manifest's place, a failed check leaves it too.
    fs::rename(&other, &fixture.manifest).unwrap();
    fixture.in_directory("share/doc", |dir| fs::write(dir.join("extra"), "").unwrap());
    fixture.fails();
    assert_eq!(fs::read(&fixture.manifest).unwrap(), b"not a fingerprint");
    // A real manifest is forgotten.
    fs::remove_file(&fixture.manifest).unwrap();
    record_fingerprint(fixture.prefix.path(), &fixture.report, &other).unwrap();
    crate::forget_fingerprint(&other);
    assert!(!other.exists());
}

// Recording never removes a file at a temporary name it would use: it takes
// the next name instead.
#[test]
fn recording_leaves_files_at_its_temporary_names() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let other = fixture.manifest.with_file_name("other");
    let planted: Vec<_> = (0..64)
        .map(|n| {
            let name = format!(".other.{}.{n}.tmp", std::process::id());
            let path = other.with_file_name(name);
            fs::write(&path, b"not ours").unwrap();
            path
        })
        .collect();
    record_fingerprint(fixture.prefix.path(), &fixture.report, &other).unwrap();
    assert!(other.exists());
    for path in &planted {
        assert_eq!(fs::read(path).unwrap(), b"not ours");
    }
}

// A label the full check refuses as Unsupported is never recorded as
// reusable when a relocation is sealed.
#[test]
fn a_labeled_prefix_is_not_recorded_when_sealed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let other = fixture.manifest.with_file_name("other");
    crate::tree::LABELED.set(true);
    let recorded = record_fingerprint(fixture.prefix.path(), &fixture.report, &other);
    crate::tree::LABELED.set(false);
    assert_eq!(
        recorded.unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(!other.exists());
    // Without the label it records, and nothing is left beside it.
    record_fingerprint(fixture.prefix.path(), &fixture.report, &other).unwrap();
    let names: Vec<_> = fs::read_dir(other.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

// The full check wants the prefix at exactly 0700, so a sealed relocation
// into one with other mode bits is not recorded as reusable.
#[test]
fn a_prefix_with_extra_mode_bits_is_not_recorded_when_sealed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let other = fixture.manifest.with_file_name("other");
    let prefix = fixture.prefix.path();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o1700)).unwrap();
    let recorded = record_fingerprint(prefix, &fixture.report, &other);
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(recorded.is_err());
    assert!(!other.exists());
}

// On macOS an ACL entry, possibly inherited, can let another user write a
// manifest or its directory whatever the mode bits say.
#[cfg(target_os = "macos")]
#[test]
fn a_manifest_with_an_acl_is_not_trusted() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let entry = exacl::AclEntry::allow_user("nobody", exacl::Perm::WRITE, None);
    exacl::setfacl(&[&fixture.manifest], std::slice::from_ref(&entry), None).unwrap();
    // The full check runs and writes a manifest without the ACL.
    fixture.full_then_fast();
    // On the directory, nothing is trusted or written there.
    exacl::setfacl(&[fixture.manifest.parent().unwrap()], &[entry], None).unwrap();
    for _ in 0..2 {
        let (reused, full) = fixture.reuse();
        assert_eq!(reused.unwrap(), fixture.report);
        assert!(full);
    }
}
