//! The last source of each remote flake reference, such as `github:owner/repo`. It is
//! used offline, and online while the reference still has the same commit. This
//! directory has a size limit, so it is separate from the locked inputs. A source that
//! both have takes the space of one where the file system can share it.
use crate::cache::{Cache, MAX_RECORD, new_file, open_flags, share};
use jdix_core::FileLock;
use jdix_nix_build::{ReferenceCache, SourceCache};
use jdix_store::source::PinnedArchive;
use rustix::fs::{AtFlags, CWD, FileType};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const RECORD: &str = "r-";
const SOURCE: &str = "s-";
const TEMPORARY: &str = ".new-";

#[derive(Clone, Copy)]
struct Limits {
    references: usize,
    bytes: u64,
    source: u64,
    // The free space that has to be left on the disk.
    free: u64,
}

const LIMITS: Limits = Limits {
    references: 16,
    bytes: 2 << 30,
    source: 1 << 30,
    free: 1 << 30,
};

pub(crate) struct Remotes<'a> {
    dir: PathBuf,
    inputs: &'a Cache,
    limits: Limits,
}

impl<'a> Remotes<'a> {
    pub(crate) fn new(cache_dir: &Path, inputs: &'a Cache) -> Self {
        Self {
            dir: cache_dir.join("remotes"),
            inputs,
            limits: LIMITS,
        }
    }

    fn record_path(&self, key: &str) -> PathBuf {
        self.dir
            .join(format!("{RECORD}{}", hex::encode(Sha256::digest(key))))
    }

    fn source_path(&self, nar_hash: &str) -> PathBuf {
        source_path(&self.dir, nar_hash)
    }

    // Entries are only read if this user alone can have written them.
    fn open(&self, path: &Path) -> Option<File> {
        if !self.dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        crate::fs::private_dir(&self.dir).ok()?;
        open(path)
    }

    fn write(
        &self,
        path: &Path,
        make: impl FnMut(&Path) -> io::Result<File>,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        publish(&self.dir, path, make, fill)
    }

    // Another process that is storing something keeps this for the whole time, so don't wait.
    fn lock(&self) -> io::Result<FileLock> {
        crate::fs::private_dir(&self.dir).map_err(io::Error::other)?;
        FileLock::try_exclusive(File::open(&self.dir)?)
    }

    fn write_record(&self, path: &Path, record: &str) -> io::Result<()> {
        self.write(path, new_file, |file| file.write_all(record.as_bytes()))
    }

    fn write_source(&self, nar_hash: &str, source: &PinnedArchive) -> io::Result<()> {
        let path = self.source_path(nar_hash);
        // A locked input can have the same contents. Its file is not checked yet.
        if let Ok(Some(input)) = self.inputs.open_file(nar_hash)
            && has_hash(&input, source)
            && self
                .write(&path, |path| shared(&input, path), |_| Ok(()))
                .is_ok()
        {
            return Ok(());
        }
        // The command that runs now needs space too.
        let needed = self.limits.free.saturating_add(source.nar_size() as u64);
        if crate::store::available_bytes(&self.dir).is_some_and(|free| free < needed) {
            return Err(io::Error::other("too little free disk space to keep it"));
        }
        // Reading checks the hash, so a file that a crash cut short does no harm, and
        // nothing has to wait for the disk.
        self.write(&path, new_file, |file| {
            io::copy(&mut source.reader(), file).map(drop)
        })
    }

    // Remove what is over the limits, least recently used first, and what no record
    // needs. The caller holds the lock.
    fn clean(&self) -> io::Result<()> {
        let mut records = Vec::new();
        let mut others = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            if !name.as_encoded_bytes().starts_with(RECORD.as_bytes()) {
                others.push(path);
                continue;
            }
            let used = entry.metadata().and_then(|meta| meta.modified());
            let source = read(&path).and_then(|text| source_of(&text));
            records.push((used.unwrap_or(SystemTime::UNIX_EPOCH), path, source));
        }
        records.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut kept = BTreeSet::new();
        let mut references = 0;
        let mut bytes = 0;
        for (_, path, source) in records {
            let source = source.map(|hash| self.source_path(&hash));
            let size = source
                .as_ref()
                .and_then(|source| source.symlink_metadata().ok())
                .map(|meta| meta.len());
            let more = match (&source, size) {
                (Some(source), Some(_)) if kept.contains(source) => 0,
                (Some(_), Some(size)) => size,
                _ => u64::MAX,
            };
            if references < self.limits.references
                && more <= self.limits.bytes.saturating_sub(bytes)
                && let Some(source) = source
            {
                references += 1;
                bytes += more;
                kept.insert(source);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
        for path in others {
            // Also what a killed process left. Something else is not ours.
            let name = path.file_name().unwrap_or_default().as_encoded_bytes();
            let ours = [SOURCE, TEMPORARY]
                .iter()
                .any(|start| name.starts_with(start.as_bytes()));
            if ours && !kept.contains(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }
}

impl ReferenceCache for Remotes<'_> {
    fn record(&self, key: &str) -> Option<String> {
        let path = self.record_path(key);
        let mut file = self.open(&path)?;
        let mut text = String::new();
        (&mut file)
            .take(MAX_RECORD)
            .read_to_string(&mut text)
            .ok()?;
        // The order of removal goes by this time.
        let _ = file.set_modified(SystemTime::now());
        Some(text)
    }

    fn source(&self, nar_hash: &str) -> Option<File> {
        self.open(&self.source_path(nar_hash))
    }

    fn store(
        &self,
        key: &str,
        record: &str,
        nar_hash: &str,
        source: &PinnedArchive,
    ) -> io::Result<()> {
        let _lock = self.lock()?;
        let path = self.record_path(key);
        let write_record = || self.write_record(&path, record);
        // Such as an archive that is downloaded each time. This needs no space for the
        // source.
        if open(&self.source_path(nar_hash)).is_some_and(|kept| has_hash(&kept, source)) {
            let stored = write_record();
            if stored.is_err() {
                // It can name an older source.
                let _ = std::fs::remove_file(&path);
            }
            return stored.and(self.clean());
        }
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        // The old source can make room for the new one.
        self.clean()?;
        let stored = if source.nar_size() as u64 > self.limits.source {
            Err(io::Error::other("the source is too large to keep"))
        } else {
            self.write_source(nar_hash, source)
                .and_then(|()| write_record())
        };
        stored.and(self.clean())
    }

    fn renew(&self, key: &str, old: &str, new: &str, nar_hash: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        let path = self.record_path(key);
        // The source was checked before the lock, and its file can have lost its name since.
        let there = open(&self.source_path(nar_hash)).is_some();
        match read(&path) {
            Some(record) if record != old => return Ok(()),
            Some(_) if there => {}
            _ => {
                self.clean()?;
                return Err(io::Error::other("another process removed it"));
            }
        }
        self.write_record(&path, new).and(self.clean())
    }

    fn dir(&self) -> Option<&Path> {
        Some(&self.dir)
    }
}

/// After a locked input was stored in `inputs`, let the same source in this cache use
/// that file.
pub(crate) fn share_input(cache_dir: &Path, nar_hash: &str, input: &Path) {
    // Everything goes through this one, so nothing else can take its place.
    let Some(dir) = open_dir(&cache_dir.join("remotes")) else {
        return;
    };
    let name = source_name(nar_hash);
    let _ = (|| -> io::Result<()> {
        // Most inputs are not there.
        rustix::fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        let _lock = FileLock::try_exclusive(dir.try_clone()?)?;
        // It can have been removed before the lock.
        let kept = rustix::fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(kept.st_mode) != FileType::RegularFile {
            return Ok(());
        }
        let input = open(input).ok_or(io::ErrorKind::NotFound)?;
        // Only one process at a time has the lock, so one name is enough.
        let temporary = format!("{TEMPORARY}input");
        let _ = rustix::fs::unlinkat(&dir, &temporary, AtFlags::empty());
        share(&input, &dir, Path::new(&temporary))?;
        let renamed = rustix::fs::renameat(&dir, &temporary, &dir, &name);
        // Renaming does nothing if both are the same file.
        let _ = rustix::fs::unlinkat(&dir, &temporary, AtFlags::empty());
        Ok(renamed?)
    })();
}

// Open the directory if this user alone can have written to it.
fn open_dir(path: &Path) -> Option<File> {
    let dir = File::options()
        .read(true)
        .custom_flags(open_flags())
        .open(path)
        .ok()?;
    crate::fs::is_private(&dir.metadata().ok()?).then_some(dir)
}

fn source_name(nar_hash: &str) -> String {
    format!("{SOURCE}{}", hex::encode(Sha256::digest(nar_hash)))
}

fn source_path(dir: &Path, nar_hash: &str) -> PathBuf {
    dir.join(source_name(nar_hash))
}

fn publish(
    dir: &Path,
    path: &Path,
    make: impl FnMut(&Path) -> io::Result<File>,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(TEMPORARY)
        .make_in(dir, make)?;
    fill(temp.as_file_mut())?;
    temp.persist(path).map(drop).map_err(|err| err.error)
}

fn shared(input: &File, path: &Path) -> io::Result<File> {
    share(input, CWD, path)?;
    File::open(path)
}

fn open(path: &Path) -> Option<File> {
    let file = File::options()
        .read(true)
        .custom_flags(open_flags())
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn read(path: &Path) -> Option<String> {
    let mut text = String::new();
    open(path)?
        .take(MAX_RECORD)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

// The NAR hash in a record.
fn source_of(record: &str) -> Option<String> {
    let (_, body) = record.split_once('\n')?;
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(body["locked"]["narHash"].as_str()?.to_owned())
}

fn has_hash(input: &File, source: &PinnedArchive) -> bool {
    if input.metadata().map_or(0, |meta| meta.len()) != source.nar_size() as u64 {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut input = input;
    let mut buf = vec![0; 256 << 10];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buf[..read]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    use base64::Engine;
    let hash = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
    source.nar_hash() == format!("sha256-{hash}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_store::source::{TarballLimits, nar_from_files, nar_hash};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::time::Duration;

    const ANY_DISK: Limits = Limits { free: 0, ..LIMITS };

    struct Fixture {
        dir: tempfile::TempDir,
        inputs: Cache,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let inputs = Cache::open(dir.path()).unwrap();
            Self { dir, inputs }
        }

        fn remotes(&self) -> Remotes<'_> {
            let mut remotes = Remotes::new(self.dir.path(), &self.inputs);
            // Whatever disk the tests run on.
            remotes.limits = ANY_DISK;
            remotes
        }

        fn names(&self) -> usize {
            let dir = std::fs::read_dir(self.dir.path().join("remotes")).unwrap();
            dir.count()
        }
    }

    fn source(text: &str) -> (PinnedArchive, String) {
        let nar = nar_from_files([("flake.nix", text.as_bytes(), false)]).unwrap();
        let hash = nar_hash(&nar);
        let archive = TarballLimits::default().verify_nar(nar, &hash).unwrap();
        (archive, hash)
    }

    fn record(hash: &str) -> String {
        format!("digest\n{{\"locked\":{{\"narHash\":\"{hash}\"}}}}")
    }

    fn store(remotes: &Remotes<'_>, key: &str, text: &str) -> io::Result<String> {
        let (archive, hash) = source(text);
        remotes.store(key, &record(&hash), &hash, &archive)?;
        Ok(hash)
    }

    // Make the record of `key` older than all that are used now.
    fn unused(remotes: &Remotes<'_>, key: &str, hours: u64) {
        let file = File::open(remotes.record_path(key)).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    #[test]
    fn only_the_user_can_read_what_is_kept() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let hash = store(&remotes, "a", "a").unwrap();
        assert_eq!(remotes.record("a").unwrap(), record(&hash));
        assert!(remotes.source(&hash).is_some());
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&remotes.dir), 0o700);
        assert_eq!(mode(&remotes.record_path("a")), 0o600);
        assert_eq!(mode(&remotes.source_path(&hash)), 0o600);
        // Others could have written it.
        std::fs::set_permissions(&remotes.dir, PermissionsExt::from_mode(0o770)).unwrap();
        assert_eq!(remotes.record("a"), None);
        assert!(remotes.source(&hash).is_none());
        assert!(store(&remotes, "a", "a").is_err());
    }

    #[test]
    fn a_new_source_replaces_the_old_one() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let old = store(&remotes, "a", "old").unwrap();
        let new = store(&remotes, "a", "new").unwrap();
        assert!(remotes.source(&old).is_none());
        assert_eq!(remotes.record("a").unwrap(), record(&new));
        assert_eq!(fx.names(), 2);
        // Another reference with the same source needs only its record.
        store(&remotes, "b", "new").unwrap();
        assert_eq!(fx.names(), 3);
        store(&remotes, "a", "newer").unwrap();
        assert!(remotes.source(&new).is_some());
    }

    #[test]
    fn the_least_recently_used_goes_first() {
        let fx = Fixture::new();
        let size = source("0").0.nar_size() as u64;
        for limits in [
            Limits {
                references: 3,
                ..ANY_DISK
            },
            Limits {
                bytes: 3 * size,
                ..ANY_DISK
            },
        ] {
            let mut remotes = fx.remotes();
            remotes.limits = limits;
            for (key, hours) in [("0", 3), ("1", 2), ("2", 1)] {
                store(&remotes, key, key).unwrap();
                unused(&remotes, key, hours);
            }
            // Reading it is a use.
            assert!(remotes.record("0").is_some());
            store(&remotes, "3", "3").unwrap();
            let left = ["0", "1", "2", "3"].map(|key| remotes.record(key).is_some());
            assert_eq!(left, [true, false, true, true]);
            assert_eq!(fx.names(), 6);
            std::fs::remove_dir_all(&remotes.dir).unwrap();
        }
    }

    #[test]
    fn a_large_source_is_not_kept() {
        let fx = Fixture::new();
        let mut remotes = fx.remotes();
        store(&remotes, "a", "old").unwrap();
        remotes.limits.source = 1;
        assert!(store(&remotes, "a", "new").is_err());
        // Offline, the old one would be a surprise.
        assert_eq!(remotes.record("a"), None);
        assert_eq!(fx.names(), 0);
    }

    #[test]
    fn a_nearly_full_disk_keeps_nothing_new() {
        let fx = Fixture::new();
        let mut remotes = fx.remotes();
        store(&remotes, "a", "old").unwrap();
        remotes.limits.free = u64::MAX;
        let err = store(&remotes, "a", "new").unwrap_err();
        assert!(err.to_string().contains("free disk space"), "{err}");
        assert_eq!(remotes.record("a"), None);
        assert_eq!(fx.names(), 0);
        // A locked input is there already, so sharing it needs no space.
        let (archive, hash) = source("new");
        fx.inputs.store(&hash, &archive.nar().unwrap()).unwrap();
        store(&remotes, "a", "new").unwrap();
    }

    #[test]
    fn a_nearly_full_disk_leaves_an_unchanged_source() {
        let fx = Fixture::new();
        let mut remotes = fx.remotes();
        let hash = store(&remotes, "a", "a").unwrap();
        let before = remotes.source(&hash).unwrap().metadata().unwrap().ino();
        remotes.limits.free = u64::MAX;
        for key in ["a", "b"] {
            store(&remotes, key, "a").unwrap();
            assert_eq!(remotes.record(key).unwrap(), record(&hash));
        }
        let kept = remotes.source(&hash).unwrap();
        assert_eq!(kept.metadata().unwrap().ino(), before);
        // A damaged one is no reason to keep it.
        std::fs::write(remotes.source_path(&hash), "damaged").unwrap();
        assert!(store(&remotes, "a", "a").is_err());
        assert_eq!(remotes.record("a"), None);
    }

    #[test]
    fn a_used_source_does_not_undo_what_another_process_did() {
        let fx = Fixture::new();
        let (first, mut second) = (fx.remotes(), fx.remotes());
        let old = store(&first, "a", "old").unwrap();
        let read = first.record("a").unwrap();
        let renewed = |hash: &str| record(hash).replace("digest", "later");
        first.renew("a", &read, &renewed(&old), &old).unwrap();
        assert_eq!(first.record("a").unwrap(), renewed(&old));

        // The other one finds a new commit in the meantime. The old source can still be
        // there for another reference.
        store(&first, "b", "old").unwrap();
        let read = first.record("a").unwrap();
        let new = store(&second, "a", "new").unwrap();
        first.renew("a", &read, &record(&old), &old).unwrap();
        assert_eq!(first.record("a").unwrap(), record(&new));

        // The other one needs the space.
        let read = first.record("a").unwrap();
        let mut opened = first.source(&new).unwrap();
        unused(&first, "a", 1);
        unused(&first, "b", 1);
        second.limits.references = 1;
        store(&second, "c", "c").unwrap();
        assert!(first.renew("a", &read, &renewed(&new), &new).is_err());
        assert_eq!(first.record("a"), None);
        assert_eq!(fx.names(), 2);
        let mut nar = Vec::new();
        opened.read_to_end(&mut nar).unwrap();
        assert_eq!(nar, *source("new").0.nar().unwrap());

        // Only the source is gone.
        let hash = store(&first, "d", "d").unwrap();
        std::fs::remove_file(first.source_path(&hash)).unwrap();
        assert!(
            first
                .renew("d", &record(&hash), &renewed(&hash), &hash)
                .is_err()
        );
        assert_eq!(first.record("d"), None);

        // The limits hold here too.
        let hash = store(&first, "e", "e").unwrap();
        assert_eq!(fx.names(), 4);
        second
            .renew("e", &record(&hash), &renewed(&hash), &hash)
            .unwrap();
        assert_eq!(fx.names(), 2);
        assert!(second.record("e").is_some());
    }

    #[test]
    fn foreign_entries_are_not_followed() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let hash = store(&remotes, "a", "a").unwrap();
        let (path, record) = (remotes.source_path(&hash), remotes.record_path("a"));
        let elsewhere = fx.dir.path().join("elsewhere");
        for path in [&path, &record] {
            std::fs::rename(path, &elsewhere).unwrap();
            symlink(&elsewhere, path).unwrap();
        }
        assert_eq!(remotes.record("a"), None);
        assert!(remotes.source(&hash).is_none());
        store(&remotes, "a", "a").unwrap();
        assert!(remotes.source(&hash).is_some());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(remotes.source(&hash).is_none());
        // Something that is not from jdix stays.
        std::fs::write(remotes.dir.join("notes"), "").unwrap();
        store(&remotes, "b", "b").unwrap();
        assert!(remotes.dir.join("notes").exists());
        // The whole directory can be a link too.
        let moved = fx.dir.path().join("moved");
        std::fs::rename(&remotes.dir, &moved).unwrap();
        symlink(&moved, &remotes.dir).unwrap();
        assert_eq!(remotes.record("b"), None);
    }

    #[test]
    fn a_locked_input_with_the_same_contents_shares_the_file() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let (archive, hash) = source("a");
        let nar = archive.nar().unwrap();
        let inode = |file: File| file.metadata().unwrap().ino();
        let shared = || {
            let input = inode(fx.inputs.open_file(&hash).unwrap().unwrap());
            let kept = inode(remotes.source(&hash).unwrap());
            // APFS shares the blocks of two files instead.
            cfg!(target_os = "macos") || input == kept
        };
        fx.inputs.store(&hash, &nar).unwrap();
        store(&remotes, "a", "a").unwrap();
        assert!(shared());
        // A repaired input is a new file.
        fx.inputs.store(&hash, &nar).unwrap();
        assert!(shared());
        std::fs::remove_dir_all(&remotes.dir).unwrap();
        // A damaged input is not taken over.
        fx.inputs.store(&hash, b"damaged").unwrap();
        store(&remotes, "a", "a").unwrap();
        let mut text = Vec::new();
        let mut kept = remotes.source(&hash).unwrap();
        kept.read_to_end(&mut text).unwrap();
        assert_eq!(text, *nar);
        // Removing the kept source leaves the input.
        fx.inputs.store(&hash, &nar).unwrap();
        store(&remotes, "a", "b").unwrap();
        assert!(remotes.source(&hash).is_none());
        assert!(fx.inputs.open_file(&hash).unwrap().is_some());
    }

    #[test]
    fn a_locked_input_is_not_shared_with_a_foreign_directory() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let (archive, hash) = source("a");
        let nar = archive.nar().unwrap();
        let path = remotes.source_path(&hash);
        // Whether an input that is stored now replaces what is there.
        let replaces = || {
            std::fs::write(&path, "other").unwrap();
            fx.inputs.store(&hash, &nar).unwrap();
            std::fs::read(&path).unwrap() == *nar
        };
        store(&remotes, "a", "a").unwrap();
        assert!(replaces());
        assert_eq!(fx.names(), 2);
        std::fs::remove_file(&path).unwrap();
        for mode in [0o770, 0o707] {
            std::fs::set_permissions(&remotes.dir, PermissionsExt::from_mode(mode)).unwrap();
            assert!(!replaces());
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::set_permissions(&remotes.dir, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(replaces());
        std::fs::remove_file(&path).unwrap();
        // Its target is private, but it is not ours.
        let moved = fx.dir.path().join("moved");
        std::fs::rename(&remotes.dir, &moved).unwrap();
        symlink(&moved, &remotes.dir).unwrap();
        assert!(!replaces());
        assert_eq!(fx.names(), 2);
        // Neither is another kind of entry replaced.
        std::fs::remove_file(&remotes.dir).unwrap();
        std::fs::rename(&moved, &remotes.dir).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink("elsewhere", &path).unwrap();
        fx.inputs.store(&hash, &nar).unwrap();
        assert!(path.is_symlink());
    }

    #[test]
    fn a_busy_cache_keeps_nothing() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        store(&remotes, "a", "a").unwrap();
        let _lock = FileLock::exclusive(File::open(&remotes.dir).unwrap()).unwrap();
        assert!(store(&remotes, "b", "b").is_err());
        assert!(remotes.record("a").is_some());
        assert_eq!(remotes.record("b"), None);
    }
}
