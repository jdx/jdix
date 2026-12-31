use super::*;
use crate::store::fingerprint as manifests;
use std::time::Duration;

struct Fixture {
    _temp: crate::temp::TempDir,
    store: PathBuf,
    cache: Cache,
}

impl Fixture {
    fn new() -> Self {
        Self::at(|temp| temp.join("store"))
    }

    /// A store at the path `store` gives for a fresh temporary directory.
    fn at(store: impl FnOnce(&Path) -> PathBuf) -> Self {
        Self::holding(&tree("bin", "bin"), store)
    }

    /// As [Self::at], with the object `bytes`, a NAR.
    fn holding(bytes: &[u8], store: impl FnOnce(&Path) -> PathBuf) -> Self {
        let temp = crate::temp::tempdir().unwrap();
        let store = store(temp.path());
        let cache = Cache::new(bytes, bytes);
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

/// Make every directory in the tree writable, for edits and for cleaning up.
fn make_writable(path: &Path, depth: usize) -> io::Result<()> {
    assert!(depth <= 4 * crate::nar::MAX_DEPTH);
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_writable(&entry.path(), depth + 1)?;
        }
    }
    Ok(())
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = make_writable(&self.store, 0);
    }
}

#[test]
fn an_unchanged_object_is_hashed_once() {
    let fixture = Fixture::new();
    // A fresh publication is hashed before its rename, which records it.
    assert!(fixture.manifest().exists());
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    let fixture = Fixture::at(|temp| {
        let elsewhere = temp.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, temp.join(".mise-pkg-state-store")).unwrap();
        temp.join("store")
    });
    let elsewhere = fixture.store.with_file_name("elsewhere");
    for _ in 0..2 {
        assert_eq!(fixture.reuse().unwrap(), 1);
    }
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// Resetting a path that is a FIFO fails at once, instead of waiting for a
// writer to open it.
#[test]
fn forgetting_a_fifo_fails() {
    let temp = crate::temp::tempdir().unwrap();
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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

// What lets a plan skip checking an object it verified is a manifest that
// a check would trust, bound to the signed NAR, not whatever sits at its
// name.
#[test]
fn only_a_trusted_bound_manifest_is_evidence() {
    let fixture = Fixture::new();
    let object = fixture.install().unwrap().remove(0).object;
    let signed = (object.nar_size, object.nar_hash.as_str());
    let name = OsStr::new(NAME);
    let manifest = fixture.manifest();
    let recorded = fs::read(&manifest).unwrap();
    let directory = manifest.parent().unwrap().to_owned();
    let state = directory.parent().unwrap().to_owned();
    let evidence = |signed| manifests::evidence(&fixture.store, name, signed);
    let restore = || {
        for path in [&state, &directory] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        match manifest.symlink_metadata() {
            Ok(meta) if meta.is_dir() => fs::remove_dir(&manifest).unwrap(),
            Ok(_) => fs::remove_file(&manifest).unwrap(),
            Err(_) => {}
        }
        fs::write(&manifest, &recorded).unwrap();
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    };
    assert!(evidence(signed).is_some());
    let other = nix_hash(&[0; 32]);
    assert!(evidence((signed.0, &other)).is_none());
    assert!(evidence((signed.0 + 1, signed.1)).is_none());
    let elsewhere = fixture.store.parent().unwrap().join("elsewhere");
    let cases: [(&str, &dyn Fn()); 8] = [
        ("absent", &|| fs::remove_file(&manifest).unwrap()),
        ("a directory", &|| {
            fs::remove_file(&manifest).unwrap();
            fs::create_dir(&manifest).unwrap();
        }),
        ("not a manifest", &|| fs::write(&manifest, b"data").unwrap()),
        ("group-writable", &|| {
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0o620)).unwrap();
        }),
        ("hard-linked", &|| {
            let _ = fs::remove_file(&elsewhere);
            fs::hard_link(&manifest, &elsewhere).unwrap();
        }),
        ("symlinked", &|| {
            let _ = fs::remove_file(&elsewhere);
            fs::rename(&manifest, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &manifest).unwrap();
        }),
        ("readable directory", &|| {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
        }),
        ("readable state directory", &|| {
            fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
        }),
    ];
    for (case, break_it) in cases {
        restore();
        assert!(evidence(signed).is_some(), "{case}");
        break_it();
        assert!(evidence(signed).is_none(), "{case}");
    }
    restore();
    manifests::forget_all(&fixture.store).unwrap();
    assert!(evidence(signed).is_none());
}

// Nor through a symlinked state directory.
#[test]
fn a_symlinked_state_directory_is_no_evidence() {
    let fixture = Fixture::at(|temp| temp.join("store"));
    let object = fixture.install().unwrap().remove(0).object;
    let signed = (object.nar_size, object.nar_hash.as_str());
    let state = manifests::directory(&fixture.store)
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let elsewhere = fixture.store.with_file_name("elsewhere");
    fs::rename(&state, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &state).unwrap();
    assert!(manifests::evidence(&fixture.store, OsStr::new(NAME), signed).is_none());
}

// A stale manifest must never vouch for a new object at the same path.
#[test]
fn an_object_made_again_at_the_same_path_is_hashed_again() {
    let fixture = Fixture::new();
    assert_eq!(fixture.reuse().unwrap(), 0);
    let recorded = fs::read(fixture.manifest()).unwrap();
    make_writable(&fixture.object(), 0).unwrap();
    fs::remove_dir_all(fixture.object()).unwrap();
    Fixture::settle();
    // The new publication records its own tree.
    fixture.install().unwrap();
    let renewed = fs::read(fixture.manifest()).unwrap();
    assert_ne!(renewed, recorded);
    assert_eq!(fixture.reuse().unwrap(), 0);
    // The old manifest does not match the new tree.
    fs::write(fixture.manifest(), &recorded).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fs::read(fixture.manifest()).unwrap(), renewed);
    assert_eq!(fixture.reuse().unwrap(), 0);
}

#[test]
fn only_verbatim_stores_record_fingerprints() {
    let temp = crate::temp::tempdir().unwrap();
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
    let temp = crate::temp::tempdir().unwrap();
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    let fixture = Fixture::at(|temp| {
        fs::write(temp.join(".mise-pkg-state-store"), b"not a directory").unwrap();
        temp.join("store")
    });
    let directory = manifests::directory(&fixture.store).unwrap();
    let state = directory.parent().unwrap();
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    let temp = crate::temp::tempdir().unwrap();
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
    let temp = crate::temp::tempdir().unwrap();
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
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    assert_eq!(fixture.reuse().unwrap(), 0);
    let batches = || manifests::MATCHED.get();
    let before = batches();
    assert_eq!(fixture.reuse().unwrap(), 0);
    assert_eq!(batches(), before + 1);
    make_writable(&fixture.store, 0).unwrap();
    fs::remove_dir_all(fixture.object()).unwrap();
    fixture.install().unwrap();
    assert_eq!(batches(), before + 1);
}

const DEP: &str = "/nix/store/11111111111111111111111111111111-library";

/// A root that links into a dependency, and the fetch of both.
fn closure() -> (Cache, Cache) {
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let root_bytes = tree("bin", &format!("{DEP}/file"));
    let root = Cache::signed(ROOT, DEP, &root_bytes, &root_bytes);
    (dep, root)
}

fn fetch_closure<'a>(dep: &'a Cache, root: &'a Cache) -> impl Fn(&str) -> io::Result<&'a [u8]> {
    move |key| {
        if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
            Ok(dep.fetch(key))
        } else {
            Ok(root.fetch(key))
        }
    }
}

// As a plan installs root by root: the closure published by the first
// install is reused by later ones without a full hash, and so is a root
// published on its own.
#[test]
fn a_fresh_closure_is_reused_without_a_full_hash() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let (dep, root) = closure();
    let fetch = fetch_closure(&dep, &root);
    let install = |path: &str| {
        let before = manifests::FULL.get();
        let client = if path == DEP {
            &dep.client
        } else {
            &root.client
        };
        client.install_verbatim(path, &store, &fetch).unwrap();
        manifests::FULL.get() - before
    };
    assert_eq!(install(DEP), 0);
    let manifest = manifests::directory(&store)
        .unwrap()
        .join(&DEP[PREFIX.len()..]);
    assert!(manifest.exists());
    // The dependency is reused, the root published.
    assert_eq!(install(ROOT), 0);
    for _ in 0..2 {
        assert_eq!(install(ROOT), 0);
        assert_eq!(install(DEP), 0);
    }
    make_writable(&store, 0).unwrap();
}

// One plan's installs pass what earlier ones returned, which is reused
// without a check while it was verified against the same signed NAR and its
// root and manifest are unchanged. A reset or a republished object is
// checked again, and a missing one installed.
#[test]
fn objects_the_caller_verified_are_not_checked_again() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let (dep, root) = closure();
    let fetch = fetch_closure(&dep, &root);
    let object = store.join(&DEP[PREFIX.len()..]);
    let file = object.join("file");
    // An edit its fingerprint would show.
    let edit = || {
        Fixture::settle();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&file, b"DATA").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
        nar::normalize_mtime(&file).unwrap();
    };
    let remove = || {
        make_writable(&object, 0).unwrap();
        fs::remove_dir_all(&object).unwrap();
    };
    // The install records what it verifies, while it holds the store.
    let verify = || {
        let mut verified = VerifiedObjects::default();
        let installed = dep
            .client
            .install_verbatim_many_checked_after(&[DEP], &store, &mut verified, &fetch, |_| {
                Ok::<_, Error>(())
            })
            .unwrap();
        (installed, verified)
    };
    // Each attempt starts from the same record.
    let install = |verified: &VerifiedObjects| {
        root.client.install_verbatim_many_checked_after(
            &[ROOT],
            &store,
            &mut verified.clone(),
            &fetch,
            |_| Ok::<_, Error>(()),
        )
    };
    let refused = |verified: &VerifiedObjects| {
        let error = install(verified).unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
    };
    let (installed, verified) = verify();
    // The same path verified against another signed NAR vouches for nothing.
    let mut other = installed[0].object.clone();
    other.nar_hash = nix_hash(&[0; 32]);
    let mut elsewhere = VerifiedObjects::default();
    elsewhere.record(&other, &store);
    edit();
    install(&verified).unwrap();
    refused(&VerifiedObjects::default());
    refused(&elsewhere);
    // A reset voids what was verified before it.
    forget_verbatim_fingerprints(&store).unwrap();
    refused(&verified);
    // So does publishing the object again.
    remove();
    let (_, verified) = verify();
    remove();
    dep.client.install_verbatim(DEP, &store, &fetch).unwrap();
    edit();
    refused(&verified);
    // A missing object is installed again.
    remove();
    install(&verified).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"data");
    make_writable(&store, 0).unwrap();
}

// Removing an object, as collection does, needs the store to itself, so a
// removal started while an install verifies and records the object waits
// until that install returns. Published again afterwards under another
// signed NAR, the object is checked, not taken on the earlier record.
#[test]
fn an_object_replaced_while_it_is_recorded_is_checked() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let (dep, root) = closure();
    let fetch = fetch_closure(&dep, &root);
    let other_bytes = tree("file", "..");
    let other = Cache::signed(DEP, "", &other_bytes, &other_bytes);
    let object = store.join(&DEP[PREFIX.len()..]);
    let mut removal = None;
    let mut verified = VerifiedObjects::default();
    dep.client
        .install_verbatim_many_checked_after(
            &[DEP],
            &store,
            &mut verified,
            |key| {
                // Before the object is verified, with the store held.
                if !key.starts_with("nar/") {
                    return fetch(key);
                }
                let removing = removal.get_or_insert_with(|| {
                    let (store, object) = (store.clone(), object.clone());
                    std::thread::spawn(move || {
                        let store = File::open(&store).unwrap();
                        let _alone = StoreLock::exclusive(store).unwrap();
                        make_writable(&object, 0).unwrap();
                        fs::remove_dir_all(&object).unwrap();
                    })
                });
                std::thread::sleep(Duration::from_millis(100));
                assert!(!removing.is_finished());
                fetch(key)
            },
            |_| Ok::<_, Error>(()),
        )
        .unwrap();
    removal.unwrap().join().unwrap();
    assert!(!object.exists());
    other
        .client
        .install_verbatim(DEP, &store, |key| Ok(other.fetch(key)))
        .unwrap();
    let error = root
        .client
        .install_verbatim_many_checked_after(&[ROOT], &store, &mut verified, &fetch, |_| {
            Ok::<_, Error>(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
    make_writable(&store, 0).unwrap();
}

// A file root's change time also covers its bytes, and the rename sets it,
// so a published file is recorded by its first reuse instead.
#[test]
fn a_file_root_is_recorded_on_its_first_reuse() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let cache = Cache::new(&bytes, &bytes);
    let reuse = || {
        let before = manifests::FULL.get();
        cache
            .client
            .install_verbatim(ROOT, &store, |key| Ok(cache.fetch(key)))
            .unwrap();
        manifests::FULL.get() - before
    };
    assert_eq!(reuse(), 0);
    let manifest = manifests::directory(&store).unwrap().join(NAME);
    assert!(!manifest.exists());
    assert_eq!(reuse(), 1);
    assert!(manifest.exists());
    assert_eq!(reuse(), 0);
    make_writable(&store, 0).unwrap();
}

// Only the root's change time may differ after the rename. A change to
// anything else since the snapshot before the hash records nothing.
#[test]
fn a_tree_changed_before_its_publication_is_not_recorded() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let key = (1, "sha256:0");
    let publish = |name: &str, change: &dyn Fn(&Path)| {
        let tree = store.join(format!(".stage-{name}"));
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("file"), b"data").unwrap();
        let staged = manifests::stage(&store, &tree, OsStr::new(name), key).unwrap();
        let path = store.join(name);
        fs::rename(&tree, &path).unwrap();
        change(&path);
        manifests::record_published(staged, &path);
        manifests::directory(&store).unwrap().join(name).exists()
    };
    let names: Vec<String> = (0..4).map(|i| format!("{i:032}-object")).collect();
    assert!(publish(&names[0], &|_| {}));
    assert!(manifests::matched(&store, &[(OsStr::new(&names[0]), 1, "sha256:0")])[0]);
    // A same-length edit with its modification time put back.
    assert!(!publish(&names[1], &|path| {
        let file = path.join("file");
        let mtime = file.metadata().unwrap().modified().unwrap();
        fs::write(&file, b"DATA").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }));
    assert!(!publish(&names[2], &|path| {
        fs::write(path.join("extra"), b"").unwrap();
    }));
    // The root's mode, whatever the umask made it.
    assert!(!publish(&names[3], &|path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o711)).unwrap();
    }));
}

#[test]
fn only_a_directory_root_may_change_its_change_time() {
    let temp = crate::temp::tempdir().unwrap();
    let root = temp.path().join("object");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"").unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"").unwrap();
    for path in [&root, &file] {
        let mut before = Vec::new();
        manifests::snapshot(path, &mut before).unwrap();
        Fixture::settle();
        // A change of mode back to the same mode sets only the change time.
        let mode = path.metadata().unwrap().mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        let mut after = Vec::new();
        manifests::snapshot(path, &mut after).unwrap();
        assert_ne!(before, after);
        assert_eq!(manifests::renamed_only(&before, &after), path == &root);
    }
    let mut before = Vec::new();
    manifests::snapshot(&root, &mut before).unwrap();
    Fixture::settle();
    fs::set_permissions(root.join("file"), fs::Permissions::from_mode(0o600)).unwrap();
    let mut after = Vec::new();
    manifests::snapshot(&root, &mut after).unwrap();
    assert!(!manifests::renamed_only(&before, &after));

    // A symlink root records its target in the snapshot, so a rename that
    // changes only its ctime is recorded on publish, while a changed target
    // is refused.
    let link = temp.path().join("link");
    symlink(DEP, &link).unwrap();
    let mut link_before = Vec::new();
    manifests::snapshot(&link, &mut link_before).unwrap();
    assert!(manifests::renamed_only(&link_before, &link_before));
    let other_link = temp.path().join("other-link");
    symlink(format!("{DEP}/file"), &other_link).unwrap();
    let mut link_other = Vec::new();
    manifests::snapshot(&other_link, &mut link_other).unwrap();
    assert!(!manifests::renamed_only(&link_before, &link_other));
}

#[test]
fn a_symlink_root_is_recorded_on_publish_and_reused_without_hashing() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let root_bytes = nar(&[
        "(",
        "type",
        "symlink",
        "target",
        &format!("{DEP}/file"),
        ")",
    ]);
    let root = Cache::signed(ROOT, DEP, &root_bytes, &root_bytes);
    let fetch = fetch_closure(&dep, &root);
    let reuse = || {
        let before = manifests::FULL.get();
        root.client.install_verbatim(ROOT, &store, &fetch).unwrap();
        manifests::FULL.get() - before
    };
    assert_eq!(reuse(), 0);
    assert!(manifests::directory(&store).unwrap().join(NAME).exists());
    assert_eq!(reuse(), 0);
    make_writable(&store.join(&DEP[PREFIX.len()..]), 0).unwrap();
}

/// An object that no longer has its signed contents fails every install, until
/// it is removed. The next install downloads it.
#[test]
fn a_damaged_object_is_removed_with_its_fingerprint() {
    let fixture = Fixture::new();
    Fixture::settle();
    fixture.edit(b"DATA");
    assert!(fixture.install().is_err());
    let root = format!("{PREFIX}{NAME}");
    assert!(remove_damaged(&fixture.store, &root).unwrap());
    assert!(!fixture.object().exists());
    assert!(!fixture.manifest().exists());
    assert!(!remove_damaged(&fixture.store, &root).unwrap());
    assert_eq!(fixture.reuse().unwrap(), 0);
    assert_eq!(fs::read(fixture.object().join("bin")).unwrap(), b"data");
    // A directory without permissions hides nothing.
    fs::set_permissions(fixture.object(), fs::Permissions::from_mode(0o000)).unwrap();
    assert!(fixture.install().is_err());
    assert!(remove_damaged(&fixture.store, &root).unwrap());
    assert_eq!(fixture.reuse().unwrap(), 0);

    for bad in ["/nix/store/../store", NAME, "/nix/store/x"] {
        assert!(remove_damaged(&fixture.store, bad).is_err(), "{bad}");
    }
    fs::create_dir(fixture.store.join(".mise-pkg-roots-v1")).unwrap();
    assert!(remove_damaged(&fixture.store, &root).is_err());
    assert!(fixture.object().exists());
}

/// It is somewhere else then, whole, and the store has nothing of it.
#[test]
fn an_object_can_be_detached_from_its_store() {
    let fixture = Fixture::new();
    let root = format!("{PREFIX}{NAME}");
    let to = fixture.store.parent().unwrap().join("detached");
    assert!(detach_object(&fixture.store, "/nix/store/x", &to).is_err());
    fs::create_dir(&to).unwrap();
    // Nothing is overwritten.
    assert!(detach_object(&fixture.store, &root, &to).is_err());
    assert!(fixture.object().exists());
    fs::remove_dir(&to).unwrap();
    assert!(detach_object(&fixture.store, &root, &to).unwrap());
    assert!(!fixture.object().exists() && !fixture.manifest().exists());
    assert_eq!(fs::read(to.join("bin")).unwrap(), b"data");
    make_writable(&to, 0).unwrap();
    fs::remove_dir_all(&to).unwrap();
    assert!(!detach_object(&fixture.store, &root, &to).unwrap());
    assert_eq!(fixture.reuse().unwrap(), 0);
}

type Fetch<'a> = &'a dyn Fn(&str) -> io::Result<io::Cursor<Vec<u8>>>;

/// Whatever goes wrong, the damaged object stays until its replacement is
/// verified and in its place.
#[test]
fn a_damaged_object_is_replaced_only_by_a_verified_one() {
    let fixture = Fixture::new();
    let root = format!("{PREFIX}{NAME}");
    let client = &fixture.cache.client;
    let one = |key: &str| Ok(io::Cursor::new(fixture.cache.fetch(key).to_vec()));
    let bin = fixture.object().join("bin");
    Fixture::settle();
    fixture.edit(b"DATA");
    assert!(fixture.install().is_err());
    let replace = |fetch: Fetch| client.replace_damaged(&fixture.store, &root, fetch);
    let narinfo = |key: &str| key.ends_with(".narinfo");
    let no_narinfo = |key: &str| match narinfo(key) {
        true => Err(io::ErrorKind::NotFound.into()),
        false => one(key),
    };
    let no_archive = |key: &str| match narinfo(key) {
        true => one(key),
        false => Err(io::ErrorKind::NotFound.into()),
    };
    let cut = |key: &str| {
        let mut bytes = one(key)?.into_inner();
        if !narinfo(key) {
            bytes.pop();
        }
        Ok(io::Cursor::new(bytes))
    };
    let unsigned = |key: &str| {
        let mut bytes = one(key)?.into_inner();
        if narinfo(key) {
            let text = String::from_utf8(bytes).unwrap();
            bytes = text.replace("Sig: ", "X-Sig: ").into_bytes();
        }
        Ok(io::Cursor::new(bytes))
    };
    let stays = || {
        assert_eq!(fs::read(&bin).unwrap(), b"DATA");
        assert_eq!(fs::read_dir(&fixture.store).unwrap().count(), 1);
        let mode = fixture.object().metadata().unwrap().mode();
        assert_eq!(mode & 0o777, 0o555);
        assert!(fixture.install().is_err());
    };
    let bad: [Fetch; 4] = [&no_narinfo, &no_archive, &cut, &unsigned];
    for fetch in bad {
        assert!(replace(fetch).is_err());
        stays();
    }
    REPLACING.set(Replacing::FailMove);
    let err = replace(&one).unwrap_err().to_string();
    assert!(err.contains("stopped while replacing"), "{err}");
    stays();
    for how in [Replacing::Normal, Replacing::NoSwap, Replacing::FailSync] {
        Fixture::settle();
        fixture.edit(b"DATA");
        assert!(fixture.install().is_err());
        REPLACING.set(how);
        // An error after the swap says so, as the new object is in place.
        let replaced = replace(&one).unwrap();
        assert_eq!(replaced.unsynced.is_some(), how == Replacing::FailSync);
        assert_eq!(fs::read(&bin).unwrap(), b"data");
        assert_eq!(fs::read_dir(&fixture.store).unwrap().count(), 1);
        assert_eq!(fixture.reuse().unwrap(), 0);
    }
    REPLACING.set(Replacing::Normal);
    // A file in place of the directory, too.
    fs::set_permissions(fixture.object(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(fixture.object()).unwrap();
    fs::write(fixture.object(), "file").unwrap();
    replace(&one).unwrap();
    assert_eq!(fixture.reuse().unwrap(), 0);
    // It replaces only what is there.
    assert!(remove_damaged(&fixture.store, &root).unwrap());
    assert!(replace(&one).is_err());
    assert!(!fixture.object().exists());
}

/// The swap can succeed and sealing the new object again fail. It is sealed
/// then, or the replacement fails. What was there goes in any case, and what its
/// links lead to stays as it is.
#[test]
fn a_new_object_is_sealed_after_an_error_that_followed_the_swap() {
    #[rustfmt::skip]
    let bytes = nar(&[
        "(", "type", "directory",
        "entry", "(", "name", "bin", "node",
        "(", "type", "regular", "executable", "", "contents", "data", ")", ")",
        "entry", "(", "name", "share", "node", "(", "type", "directory", ")", ")",
        ")",
    ]);
    let fixture = Fixture::holding(&bytes, |temp| temp.join("store"));
    let root = format!("{PREFIX}{NAME}");
    let one = |key: &str| Ok(fixture.cache.fetch(key));
    let client = &fixture.cache.client;
    let outside = crate::temp::tempdir().unwrap();
    fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o750)).unwrap();
    let mode = |path: &Path| path.metadata().unwrap().mode() & 0o777;
    let object = fixture.object();
    for old in ["sealed", "link inside", "file"] {
        for how in [Replacing::Normal, Replacing::NoSwap, Replacing::FailSeal] {
            Fixture::settle();
            if old == "sealed" {
                fixture.edit(b"DATA");
            } else {
                make_writable(&object, 0).unwrap();
                fs::remove_dir_all(&object).unwrap();
            }
            match old {
                "sealed" => {}
                "file" => fs::write(&object, "file").unwrap(),
                _ => {
                    // Where the new object has a directory.
                    fs::create_dir(&object).unwrap();
                    symlink(outside.path(), object.join("share")).unwrap();
                    fs::set_permissions(&object, fs::Permissions::from_mode(0o555)).unwrap();
                }
            }
            assert!(fixture.install().is_err());
            super::FAIL_RESEAL.set(true);
            REPLACING.set(how);
            let replaced = client.replace_damaged(&fixture.store, &root, one);
            super::FAIL_RESEAL.set(false);
            REPLACING.set(Replacing::Normal);
            assert_eq!(fs::read_dir(&fixture.store).unwrap().count(), 1, "{old}");
            assert_eq!(mode(outside.path()), 0o750);
            assert_eq!(fs::read(object.join("bin")).unwrap(), b"data");
            if how == Replacing::FailSeal {
                let err = replaced.unwrap_err().to_string();
                assert!(err.contains("could not seal it at all"), "{err}");
                assert_eq!(mode(&object), 0o755);
                // No one takes it for the object, and a repair can go on.
                assert!(fixture.install().is_err());
                client.replace_damaged(&fixture.store, &root, one).unwrap();
            } else {
                assert!(replaced.unwrap().unsynced.is_none());
            }
            assert_eq!(mode(&object), 0o555);
            fixture.reuse().unwrap();
        }
    }
}

/// If the process dies after the swap, the old one has a stage's name. A repair
/// and a collection remove it, whatever it is, and nothing that it links to.
#[test]
fn what_a_swap_took_out_is_removed_later() {
    let fixture = Fixture::new();
    let root = format!("{PREFIX}{NAME}");
    let one = |key: &str| Ok(fixture.cache.fetch(key));
    let replace = || {
        let client = &fixture.cache.client;
        client.replace_damaged(&fixture.store, &root, one)
    };
    let outside = crate::temp::tempdir().unwrap();
    let mine = outside.path().join("mine");
    fs::write(&mine, "mine").unwrap();
    let entries = || fs::read_dir(&fixture.store).unwrap().count();
    let collect = || {
        let policy = crate::gc::AutoGcPolicy {
            interval_secs: 0,
            ..Default::default()
        };
        let live = || Ok(BTreeSet::from([root.clone()]));
        crate::gc::auto_collect_garbage(&fixture.store, &policy, live).unwrap();
    };
    for collected in [false, true] {
        for old in ["file", "link", "link to a directory"] {
            make_writable(&fixture.object(), 0).unwrap();
            fs::remove_dir_all(fixture.object()).unwrap();
            match old {
                "file" => fs::write(fixture.object(), "file").unwrap(),
                "link" => symlink(&mine, fixture.object()).unwrap(),
                _ => symlink(outside.path(), fixture.object()).unwrap(),
            }
            REPLACING.set(Replacing::DieAfterSwap);
            assert!(replace().unwrap().unsynced.is_some());
            REPLACING.set(Replacing::Normal);
            assert_eq!(entries(), 2, "{old}");
            assert_eq!(fixture.reuse().unwrap(), 0);
            // Another name is not ours.
            let other = fixture.store.join(".mise-pkg-stage-notes.txt");
            fs::write(&other, "").unwrap();
            if collected {
                collect();
            } else {
                replace().unwrap();
            }
            assert!(other.exists());
            fs::remove_file(other).unwrap();
            assert_eq!(entries(), 1, "{old}");
            assert_eq!(fs::read(&mine).unwrap(), b"mine");
        }
    }
}

/// Whoever looks finds an object at the path all the time.
#[test]
fn a_replacement_leaves_no_gap() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let fixture = Fixture::new();
    let root = format!("{PREFIX}{NAME}");
    let one = |key: &str| Ok(fixture.cache.fetch(key));
    let (path, done) = (fixture.object(), AtomicBool::new(false));
    let gaps = std::thread::scope(|scope| {
        let watch = scope.spawn(|| {
            let mut gaps = 0;
            while !done.load(Relaxed) {
                gaps += usize::from(path.symlink_metadata().is_err());
            }
            gaps
        });
        for _ in 0..100 {
            let client = &fixture.cache.client;
            client.replace_damaged(&fixture.store, &root, one).unwrap();
        }
        done.store(true, Relaxed);
        watch.join().unwrap()
    });
    assert_eq!(gaps, 0);
}

/// If the process dies while it removes an object, the object is already gone
/// from its path, and the next install clears the rest.
#[test]
fn an_interrupted_removal_leaves_no_object() {
    let fixture = Fixture::new();
    CRASH_REMOVING.set(true);
    assert!(remove_damaged(&fixture.store, &format!("{PREFIX}{NAME}")).is_err());
    assert!(!fixture.object().exists());
    assert!(!fixture.manifest().exists());
    assert_eq!(fs::read_dir(&fixture.store).unwrap().count(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
    let names: Vec<_> = fs::read_dir(&fixture.store)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [NAME]);
}

/// An edit can make an object deeper than any that an install accepts. It goes
/// all the same, at once or after an interruption, and nothing that a link in
/// it points to does.
#[test]
fn a_damaged_object_of_any_depth_is_removed() {
    let fixture = Fixture::new();
    let root = format!("{PREFIX}{NAME}");
    let outside = crate::temp::tempdir().unwrap();
    fs::write(outside.path().join("file"), "mine").unwrap();
    for interrupted in [false, true] {
        fs::set_permissions(fixture.object(), fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = fixture.object();
        for _ in 0..3 * crate::nar::MAX_DEPTH {
            path.push("d");
            fs::create_dir(&path).unwrap();
        }
        std::os::unix::fs::symlink(outside.path(), path.join("link")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
        // Still too deep for anything that reads it as an object.
        assert!(fixture.install().is_err());
        CRASH_REMOVING.set(interrupted);
        let removed = remove_damaged(&fixture.store, &root);
        assert_eq!(removed.is_err(), interrupted, "{removed:?}");
        assert_eq!(fixture.reuse().unwrap(), 0);
        assert_eq!(fs::read_dir(&fixture.store).unwrap().count(), 1);
    }
    assert!(outside.path().join("file").exists());
}

/// Removal waits for an install that holds the store, as in another process.
#[test]
fn removal_waits_for_running_installs() {
    let fixture = Fixture::new();
    let install = private_dir(&fixture.store).unwrap();
    let (store, root) = (fixture.store.clone(), format!("{PREFIX}{NAME}"));
    let removal = std::thread::spawn(move || remove_damaged(&store, &root));
    std::thread::sleep(Duration::from_millis(200));
    assert!(fixture.object().exists());
    drop(install);
    assert!(removal.join().unwrap().unwrap());
    assert!(!fixture.object().exists());
}

/// As for signed objects: an input that a caller checked moments ago is taken as it is,
/// unless its root or its fingerprint is another one.
#[test]
fn a_source_checked_before_is_not_checked_again() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let bytes = tree("file", "..");
    let path = crate::identity::nar("source", Sha256::digest(&bytes).into(), &[]).unwrap();
    let hash = crate::source::nar_hash(&bytes);
    let limits = crate::source::TarballLimits::default();
    let archive = limits.verify_nar(bytes, &hash).unwrap();
    let install = |verified: &mut VerifiedObjects| {
        install_pinned_source_verbatim_after(&store, &path, &archive, verified)
    };
    let object = store.join(&path[PREFIX.len()..]);
    let file = object.join("file");
    let edit = || {
        Fixture::settle();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&file, b"DATA").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
        nar::normalize_mtime(&file).unwrap();
    };
    let remove = || {
        make_writable(&object, 0).unwrap();
        fs::remove_dir_all(&object).unwrap();
    };

    let mut verified = VerifiedObjects::default();
    let first = install(&mut verified).unwrap();
    edit();
    assert_eq!(install(&mut verified).unwrap(), first);
    // Without it, the edit shows.
    let mut fresh = VerifiedObjects::default();
    assert!(install(&mut fresh).is_err());
    // That is not remembered as good.
    assert!(fresh.0.is_empty());
    assert!(install(&mut fresh).is_err());
    assert!(install_pinned_source_verbatim(&store, &path, &archive).is_err());
    // The failed check removed the fingerprint, which voids the earlier one, too.
    assert!(install(&mut verified).is_err());

    // So does another object in its place.
    remove();
    let mut verified = VerifiedObjects::default();
    install(&mut verified).unwrap();
    remove();
    install_pinned_source_verbatim(&store, &path, &archive).unwrap();
    edit();
    assert!(install(&mut verified).is_err());
    // A missing one is unpacked.
    remove();
    install(&mut verified).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"data");
}
