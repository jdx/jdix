use super::*;
use crate::store::fingerprint as manifests;
use std::time::Duration;

struct Fixture {
    _temp: tempfile::TempDir,
    store: PathBuf,
    cache: Cache,
}

impl Fixture {
    fn new() -> Self {
        Self::at(|temp| temp.join("store"))
    }

    /// A store at the path `store` gives for a fresh temporary directory.
    fn at(store: impl FnOnce(&Path) -> PathBuf) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let bytes = tree("bin", "bin");
        let cache = Cache::new(&bytes, &bytes);
        let fixture = Self {
            _temp: temp,
            store,
            cache,
        };
        fixture.install().unwrap();
        fixture
    }

    fn install(&self) -> Result<Vec<Installed>, Error> {
        self.cache
            .client
            .install_verbatim(ROOT, &self.store, |key| Ok(self.cache.fetch(key)))
    }

    /// Install again, returning how many existing objects were hashed in full.
    fn reuse(&self) -> Result<usize, Error> {
        let before = manifests::FULL.get();
        self.install()?;
        Ok(manifests::FULL.get() - before)
    }

    fn object(&self) -> PathBuf {
        self.store.join(NAME)
    }

    fn manifest(&self) -> PathBuf {
        manifests::directory(&self.store).unwrap().join(NAME)
    }

    // Change times are coarse on some filesystems. Let a later change land
    // on a later tick than the recording.
    fn settle() {
        std::thread::sleep(Duration::from_millis(50));
    }

    // Set a file's bytes, keeping its size, mode and canonical mtime.
    fn edit(&self, bytes: &[u8]) {
        let file = self.object().join("bin");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
        nar::normalize_mtime(&file).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = make_writable(&self.store, 0);
    }
}

#[test]
fn an_unchanged_object_is_hashed_once() {
    let fixture = Fixture::new();
    // A fresh publication is verified before its rename and records nothing.
    assert!(!fixture.manifest().exists());
    assert_eq!(fixture.reuse().unwrap(), 1);
    let meta = fixture.manifest().symlink_metadata().unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.mode() & 0o777, 0o600);
    // In private state beside the store. The store holds only its object.
    let directory = fixture.manifest().parent().unwrap().to_owned();
    let state = directory.parent().unwrap();
    assert_eq!(directory.file_name().unwrap(), "fingerprints-v1");
    assert_eq!(
        state,
        fixture
            .store
            .parent()
            .unwrap()
            .join(".mise-pkg-state-store")
    );
    for path in [&directory, state] {
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
    }
    let names: Vec<_> = fs::read_dir(&fixture.store)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [NAME]);
    for _ in 0..3 {
        assert_eq!(fixture.reuse().unwrap(), 0);
    }
    // Forcing a full check removes every record. The next reuse records again.
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert!(!manifests::directory(&fixture.store).unwrap().exists());
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

// A failed full hash while the fingerprint directory is unusable still
// removes the record, so that restoring the directory can't revive it.
#[test]
fn a_failed_hash_discards_the_record_while_state_is_unusable() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let directory = manifests::directory(&fixture.store).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
    Fixture::settle();
    fixture.edit(b"DATA");
    assert!(fixture.install().is_err());
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!fixture.manifest().exists());
}

// A symlink at the state directory is never followed to create anything.
#[test]
fn a_symlinked_state_directory_is_not_followed() {
    let fixture = Fixture::new();
    let directory = manifests::directory(&fixture.store).unwrap();
    let state = directory.parent().unwrap();
    assert!(!state.exists());
    let elsewhere = fixture.store.with_file_name("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, state).unwrap();
    for _ in 0..2 {
        assert_eq!(fixture.reuse().unwrap(), 1);
    }
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// Resetting a path that is a FIFO fails at once, instead of waiting for a
// writer to open it.
#[test]
fn forgetting_a_fifo_fails() {
    let temp = tempfile::tempdir().unwrap();
    let fifo = temp.path().join("store");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    assert!(forget_verbatim_fingerprints(&fifo).is_err());
}

#[test]
fn an_edit_that_keeps_size_and_mtime_still_fails() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    Fixture::settle();
    fixture.edit(b"DATA");
    for _ in 0..2 {
        let before = manifests::FULL.get();
        let error = fixture.install().unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        assert_eq!(manifests::FULL.get() - before, 1);
        assert!(!fixture.manifest().exists());
    }
    // Restored bytes pass the full check, which records them again.
    fixture.edit(b"data");
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

#[test]
fn a_replaced_or_rechmodded_file_is_hashed_again() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let file = fixture.object().join("bin");
    Fixture::settle();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);

    // The same bytes in a new inode.
    Fixture::settle();
    let root = fixture.object();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::copy(&file, root.join("copy")).unwrap();
    fs::rename(root.join("copy"), &file).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&file).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&root).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

#[test]
fn an_added_entry_fails() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let root = fixture.object();
    Fixture::settle();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("extra"), b"").unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&root).unwrap();
    assert!(fixture.install().is_err());
    assert!(!fixture.manifest().exists());
}

#[test]
fn untrusted_manifests_are_ignored() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let manifest = fixture.manifest();
    let recorded = fs::read(&manifest).unwrap();
    let directory = manifest.parent().unwrap().to_owned();

    // Each of these must lead to a full hash, which then records the
    // manifest again.
    let state = directory.parent().unwrap().to_owned();
    let cases: [(&str, &dyn Fn()); 7] = [
        ("group-writable manifest", &|| {
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0o620)).unwrap();
        }),
        ("readable directory", &|| {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
        }),
        ("readable state directory", &|| {
            fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
        }),
        ("symlinked manifest", &|| {
            let elsewhere = fixture.store.parent().unwrap().join("elsewhere");
            fs::rename(&manifest, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &manifest).unwrap();
        }),
        ("truncated manifest", &|| {
            fs::write(&manifest, &recorded[..recorded.len() - 1]).unwrap();
        }),
        ("another format", &|| {
            let mut bytes = recorded.clone();
            let at = b"mise-pkg store fingerprint\0".len();
            bytes[at] ^= 1;
            fs::write(&manifest, bytes).unwrap();
        }),
        ("another NAR hash", &|| {
            let mut bytes = recorded.clone();
            // The binding ends with the hash, before the root entry.
            let at = bytes
                .windows(7)
                .position(|window| window == b"sha256:")
                .unwrap();
            bytes[at + 7] = if bytes[at + 7] == b'0' { b'1' } else { b'0' };
            fs::write(&manifest, bytes).unwrap();
        }),
    ];
    for (case, break_it) in cases {
        break_it();
        let before = manifests::FULL.get();
        fixture.install().unwrap();
        assert_eq!(manifests::FULL.get() - before, 1, "{case}");
        // The full check records the same manifest again, except in a
        // directory it cannot trust, which it leaves alone.
        for path in [&directory, &state] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let meta = manifest.symlink_metadata().unwrap();
        assert!(meta.is_file() && meta.mode() & 0o777 == 0o600, "{case}");
        assert_eq!(fs::read(&manifest).unwrap(), recorded, "{case}");
        assert_eq!(fixture.reuse().unwrap(), 0, "{case}");
    }
}

// A stale manifest must never vouch for a new object at the same path.
#[test]
fn an_object_made_again_at_the_same_path_is_hashed_again() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let recorded = fs::read(fixture.manifest()).unwrap();
    make_writable(&fixture.object(), 0).unwrap();
    fs::remove_dir_all(fixture.object()).unwrap();
    Fixture::settle();
    fixture.install().unwrap();
    assert_eq!(fs::read(fixture.manifest()).unwrap(), recorded);
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_ne!(fs::read(fixture.manifest()).unwrap(), recorded);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

#[test]
fn only_verbatim_stores_record_fingerprints() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes);
    for _ in 0..3 {
        cache.install(&store).unwrap();
    }
    assert!(!manifests::directory(&store).unwrap().exists());
    make_writable(&store, 0).unwrap();
}

// Enough entries for the checks to run on several threads.
#[test]
fn a_large_object_is_checked_on_several_threads() {
    let names: Vec<_> = (0..5000).map(|i| format!("f{i:05}")).collect();
    let mut tokens = vec!["(", "type", "directory"];
    for name in &names {
        tokens.extend([
            "entry", "(", "name", name, "node", "(", "type", "regular", "contents", "", ")", ")",
        ]);
    }
    tokens.push(")");
    let bytes = nar(&tokens);
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    let cache = Cache::new(&bytes, &bytes);
    let install = || {
        let before = manifests::FULL.get();
        let installed = cache
            .client
            .install_verbatim(ROOT, &store, |key| Ok(cache.fetch(key)));
        installed.map(|_| manifests::FULL.get() - before)
    };
    install().unwrap();
    assert_eq!(install().unwrap(), 1);
    assert_eq!(install().unwrap(), 0);
    // A file in the last thread's share.
    let file = store.join(NAME).join("f04999");
    Fixture::settle();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    nar::normalize_mtime(&file).unwrap();
    assert_eq!(install().unwrap(), 1);
    assert_eq!(install().unwrap(), 0);
    make_writable(&store, 0).unwrap();
}

// The check reads no directory. A removed entry still changes its
// directory's change time.
#[test]
fn a_removed_entry_fails() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let root = fixture.object();
    Fixture::settle();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(root.join("link")).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&root).unwrap();
    assert!(fixture.install().is_err());
    assert!(!fixture.manifest().exists());
}

#[test]
fn recorded_paths_stay_inside_the_object() {
    let entry = |relative: &[u8]| {
        let mut bytes = (relative.len() as u64).to_le_bytes().to_vec();
        bytes.extend(relative);
        bytes.push(b'f');
        bytes.extend([0; 11 * 8]);
        bytes
    };
    let manifest = |paths: &[&[u8]]| {
        let mut bytes = (paths.len() as u64).to_le_bytes().to_vec();
        bytes.extend(paths.iter().flat_map(|path| entry(path)));
        bytes
    };
    assert_eq!(
        manifests::recorded(&manifest(&[b"", b"a/b"]))
            .unwrap()
            .len(),
        2
    );
    for paths in [
        &[][..],
        &[&b"a"[..]],
        &[b"", b""],
        &[b"", b"../a"],
        &[b"", b"a/.."],
        &[b"", b"./a"],
        &[b"", b"/a"],
        &[b"", b"a//b"],
    ] {
        assert!(manifests::recorded(&manifest(paths)).is_none(), "{paths:?}");
    }
    // Cut short anywhere, between entries too, or with more than it says.
    let whole = manifest(&[b"", b"a"]);
    for len in 0..whole.len() {
        assert!(manifests::recorded(&whole[..len]).is_none(), "{len}");
    }
    let mut longer = whole.clone();
    longer.extend(entry(b"b"));
    assert!(manifests::recorded(&longer).is_none());
}

// A manifest lost in part in a crash, cut between two entries, does not
// vouch for the entries it lost.
#[test]
fn a_manifest_cut_between_entries_is_hashed_in_full() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let whole = fs::read(fixture.manifest()).unwrap();
    // The binding, the count, then the root entry: a directory has no link
    // target.
    let header = whole.len() - {
        let mut entries = Vec::new();
        manifests::snapshot(&fixture.object(), &mut entries).unwrap();
        entries.len()
    };
    let name_len = u64::from_le_bytes(whole[header..header + 8].try_into().unwrap());
    assert_eq!(name_len, 0);
    let root = header + 8 + 1 + 11 * 8;
    fs::write(fixture.manifest(), &whole[..root]).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

// Resetting a store that has recorded nothing, or twice, succeeds.
// Forgetting removes the manifests and what an interrupted install leaves,
// and nothing else in the fingerprint directory.
#[test]
fn forgetting_leaves_what_is_not_a_fingerprint() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let directory = manifests::directory(&fixture.store).unwrap();
    fs::write(directory.join(".tmp-1-0"), b"partial").unwrap();
    fs::create_dir(directory.join(".settle-1-0")).unwrap();
    fs::write(directory.join(".settle-1-1"), b"").unwrap();
    fs::write(directory.join("notes"), b"not a fingerprint").unwrap();
    fs::create_dir(directory.join("kept")).unwrap();
    // Names that only start like an install's leftovers.
    for name in [".tmp-notes", ".settle-notes", ".tmp-1-0-x", ".tmp-1"] {
        fs::write(directory.join(name), b"not a fingerprint").unwrap();
    }
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert!(!fixture.manifest().exists());
    let mut names: Vec<_> = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            ".settle-notes",
            ".tmp-1",
            ".tmp-1-0-x",
            ".tmp-notes",
            "kept",
            "notes"
        ]
    );
    assert_eq!(
        fs::read(directory.join("notes")).unwrap(),
        b"not a fingerprint"
    );
    // The next reuse hashes in full again.
    assert_eq!(fixture.reuse().unwrap(), 1);
}

// A manifest that can't be read, as at mode 000, fails the reset instead
// of surviving it: a later change of mode would make it usable again.
#[test]
fn forgetting_an_unreadable_manifest_fails() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let manifest = fixture.manifest();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(forget_verbatim_fingerprints(&fixture.store).is_err());
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert!(!manifest.exists());
}

// A file at an object's name that is not a manifest is never replaced or
// removed. Every reuse hashes in full instead.
#[test]
fn a_file_at_a_manifest_name_is_left_alone() {
    let fixture = Fixture::new();
    let manifest = fixture.manifest();
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::set_permissions(
        manifest.parent().unwrap().parent().unwrap(),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(
        manifest.parent().unwrap(),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(&manifest, b"not a fingerprint").unwrap();
    for _ in 0..2 {
        assert_eq!(fixture.reuse().unwrap(), 1);
    }
    Fixture::settle();
    fixture.edit(b"DATA");
    assert!(fixture.install().is_err());
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert_eq!(fs::read(&manifest).unwrap(), b"not a fingerprint");
}

#[test]
fn forgetting_without_fingerprints_succeeds() {
    let fixture = Fixture::new();
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 1);
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    forget_verbatim_fingerprints(&fixture.store).unwrap();
}

// The system store's state directory is the one fingerprints use.
#[test]
fn the_system_store_state_is_where_fingerprints_go() {
    let directory = manifests::directory(Path::new(crate::system::STORE)).unwrap();
    assert_eq!(directory.parent().unwrap(), Path::new(crate::system::STATE));
}

// Like /nix/store under a /nix that only root can change: nothing can be
// recorded, so every reuse hashes in full, and nothing fails. A file where
// the state directory belongs stops root as well.
#[test]
fn a_store_without_usable_state_is_hashed_every_time() {
    let fixture = Fixture::new();
    let directory = manifests::directory(&fixture.store).unwrap();
    let state = directory.parent().unwrap();
    fs::write(state, b"not a directory").unwrap();
    for _ in 0..2 {
        assert_eq!(fixture.reuse().unwrap(), 1);
    }
    assert!(state.is_file());
}

// A store spelled with a final `..` has no name to derive its state
// directory from. Its objects are hashed in full, and still reused.
#[test]
fn a_store_ending_in_dot_dot_is_hashed_every_time() {
    let fixture = Fixture::at(|temp| {
        // The store is `temp` itself, which must be private.
        fs::set_permissions(temp, fs::Permissions::from_mode(0o700)).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(temp.join("inner"))
            .unwrap();
        temp.join("inner/..")
    });
    assert!(manifests::directory(&fixture.store).is_err());
    for _ in 0..2 {
        assert_eq!(fixture.reuse().unwrap(), 1);
    }
    forget_verbatim_fingerprints(&fixture.store).unwrap();
}

// Forgetting takes the store's path as the installs do.
#[test]
fn forgetting_normalizes_the_store_path() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert!(fixture.manifest().exists());
    forget_verbatim_fingerprints(&fixture.store.join(".")).unwrap();
    assert!(!fixture.manifest().exists());
    assert_eq!(fixture.reuse().unwrap(), 1);
    // A spelling that ends in `..` names the same store.
    assert!(fixture.manifest().exists());
    forget_verbatim_fingerprints(&fixture.object().join("..")).unwrap();
    assert!(!fixture.manifest().exists());
    assert_eq!(fixture.reuse().unwrap(), 1);
}

// Forgetting waits for the installs that hold the store, so that none
// records after it returns.
#[test]
fn forgetting_waits_for_running_installs() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let install = StoreLock::shared(File::open(&fixture.store).unwrap()).unwrap();
    let store = fixture.store.clone();
    let forget = std::thread::spawn(move || forget_verbatim_fingerprints(&store));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!forget.is_finished());
    assert!(fixture.manifest().exists());
    drop(install);
    forget.join().unwrap().unwrap();
    assert!(!fixture.manifest().exists());
}

// On macOS an ACL entry, possibly inherited, can let another user write a
// manifest or its directories whatever the mode bits say.
#[cfg(target_os = "macos")]
#[test]
fn a_manifest_with_an_acl_is_not_trusted() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let entry = exacl::AclEntry::allow_user("nobody", exacl::Perm::WRITE, None);
    exacl::setfacl(&[fixture.manifest()], std::slice::from_ref(&entry), None).unwrap();
    // Hashed in full, and a manifest without the ACL replaces it.
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
    for directory in [
        fixture.manifest().parent().unwrap().to_owned(),
        fixture
            .manifest()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned(),
    ] {
        exacl::setfacl(&[&directory], std::slice::from_ref(&entry), None).unwrap();
        for _ in 0..2 {
            assert_eq!(fixture.reuse().unwrap(), 1);
        }
        // Without it, the manifest written before is trusted again. No
        // other user could have replaced it: a file they create is theirs.
        exacl::setfacl(&[&directory], &[], None).unwrap();
        assert_eq!(fixture.reuse().unwrap(), 0);
    }
}

#[test]
fn settling_waits_for_the_clock_and_refuses_what_it_cannot_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("object");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"").unwrap();
    let newest = [&root, &root.join("file")]
        .map(|path| {
            let meta = path.symlink_metadata().unwrap();
            (meta.ctime(), meta.ctime_nsec())
        })
        .into_iter()
        .max()
        .unwrap();
    let mut entries = Vec::new();
    manifests::snapshot(&root, &mut entries).unwrap();
    manifests::settle(temp.path(), &entries).unwrap();
    // A change after settling has a newer change time than any recorded.
    fs::write(root.join("file"), b"x").unwrap();
    let meta = root.join("file").metadata().unwrap();
    assert!((meta.ctime(), meta.ctime_nsec()) > newest);
    // Nothing is left behind.
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    // An object that is a file settles with a file.
    let file = temp.path().join("file");
    fs::write(&file, b"").unwrap();
    let mut single = Vec::new();
    manifests::snapshot(&file, &mut single).unwrap();
    manifests::settle(temp.path(), &single).unwrap();
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    fs::remove_file(&file).unwrap();
    // A change time the clock never passes, and another filesystem.
    for (index, value) in [(9, i64::MAX), (0, 1)] {
        let mut changed = entries.clone();
        let at = 8 + 1 + index * 8;
        let field = &mut changed[at..at + 8];
        let old = i64::from_le_bytes((&*field).try_into().unwrap());
        field.copy_from_slice(&old.wrapping_add(value).max(value).to_le_bytes());
        assert!(manifests::settle(temp.path(), &changed).is_err(), "{index}");
    }
}

// All objects are checked at once. Each answer is its own: a change in a
// late chunk of a large object fails that object alone.
#[test]
fn objects_are_matched_together_and_each_on_its_own() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let names: Vec<String> = (0..20).map(|i| format!("{:032}-object{i}", i)).collect();
    for (i, name) in names.iter().enumerate() {
        let root = store.join(name);
        fs::create_dir(&root).unwrap();
        // The first object has many entries, so many jobs.
        for file in 0..if i == 0 { 3000 } else { 3 } {
            fs::write(root.join(format!("f{file:05}")), b"").unwrap();
        }
        let key = (1, "sha256:0");
        manifests::verify(&store, &root, key, || Ok(())).unwrap();
    }
    Fixture::settle();
    let keys = |hash: &'static str| -> Vec<(&OsStr, u64, &str)> {
        names
            .iter()
            .map(|name| (OsStr::new(name), 1, hash))
            .collect()
    };
    assert!(
        manifests::matched(&store, &keys("sha256:0"))
            .iter()
            .all(|m| *m)
    );
    // Another signed hash matches nothing.
    assert!(
        !manifests::matched(&store, &keys("sha256:1"))
            .iter()
            .any(|m| *m)
    );
    // A change to the last file of the large object, and to a small one.
    for (object, file) in [(0, "f02999"), (7, "f00002")] {
        let path = store.join(&names[object]).join(file);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let matched = manifests::matched(&store, &keys("sha256:0"));
    for (index, matched) in matched.into_iter().enumerate() {
        assert_eq!(matched, index != 0 && index != 7, "{index}");
    }
    // An object without a manifest.
    let mut missing = keys("sha256:0");
    missing.push((
        OsStr::new("00000000000000000000000000000099-none"),
        1,
        "sha256:0",
    ));
    assert!(!manifests::matched(&store, &missing)[20]);
}

// Objects are matched at once only when every one is present. An install
// that fetches checks each existing object in turn, after the fetches
// before it.
#[test]
fn manifests_over_the_budget_are_matched_one_at_a_time() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let before = manifests::MATCHED.get();
    manifests::BUDGET.set(1);
    let reused = fixture.reuse();
    manifests::BUDGET.set(64 << 20);
    // Not at once, but each object still matches its own fingerprint.
    assert_eq!(reused.unwrap(), 0);
    assert_eq!(manifests::MATCHED.get(), before);
    assert_eq!(fixture.reuse().unwrap(), 0);
    assert_eq!(manifests::MATCHED.get(), before + 1);
}

#[test]
fn objects_are_matched_at_once_only_when_none_is_missing() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 1);
    let batches = || manifests::MATCHED.get();
    let before = batches();
    assert_eq!(fixture.reuse().unwrap(), 0);
    assert_eq!(batches(), before + 1);
    make_writable(&fixture.store, 0).unwrap();
    fs::remove_dir_all(fixture.object()).unwrap();
    fixture.install().unwrap();
    assert_eq!(batches(), before + 1);
}
