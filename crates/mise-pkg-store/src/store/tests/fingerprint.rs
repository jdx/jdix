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
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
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
        self.store.join(manifests::DIRECTORY).join(NAME)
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
    let directory = fixture.manifest().parent().unwrap().metadata().unwrap();
    assert_eq!(directory.mode() & 0o777, 0o700);
    for _ in 0..3 {
        assert_eq!(fixture.reuse().unwrap(), 0);
    }
    // Forcing a full check removes every record. The next reuse records again.
    forget_verbatim_fingerprints(&fixture.store).unwrap();
    assert!(!fixture.store.join(manifests::DIRECTORY).exists());
    assert_eq!(fixture.reuse().unwrap(), 1);
    assert_eq!(fixture.reuse().unwrap(), 0);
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
    let cases: [(&str, &dyn Fn()); 6] = [
        ("group-writable manifest", &|| {
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0o620)).unwrap();
        }),
        ("readable directory", &|| {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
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
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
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
    assert!(!store.join(manifests::DIRECTORY).exists());
    make_writable(&store, 0).unwrap();
}
