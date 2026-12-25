//! The last source of each remote flake reference, such as `github:owner/repo`. It is
//! used offline, and online while the reference still has the same commit. This
//! directory has a size limit, so it is separate from the locked inputs. A source that
//! both have takes the space of one where the file system can share it.
use crate::cache::{Cache, MAX_RECORD, open_flags, share};
use jdix_core::FileLock;
use jdix_nix_build::{ReferenceCache, SourceCache};
use jdix_store::source::PinnedArchive;
use rustix::fs::{self, AtFlags, Dir, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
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

    fn open(&self) -> Option<Folder> {
        Folder::open(&self.dir).ok()
    }

    // For writing. Another process that is storing something keeps the lock for the whole
    // time, so don't wait.
    fn lock(&self) -> io::Result<(Folder, FileLock)> {
        crate::fs::private_dir(&self.dir).map_err(io::Error::other)?;
        let folder = Folder::open(&self.dir)?;
        let lock = folder.lock()?;
        Ok((folder, lock))
    }

    fn write_source(
        &self,
        folder: &Folder,
        nar_hash: &str,
        source: &PinnedArchive,
    ) -> io::Result<()> {
        let name = source_name(nar_hash);
        // A locked input can have the same contents. Its file is not checked yet.
        if let Ok(Some(input)) = self.inputs.open_file(nar_hash)
            && has_hash(&input, source)
            && folder.share(&name, &input).is_ok()
        {
            return Ok(());
        }
        // The command that runs now needs space too.
        let needed = self.limits.free.saturating_add(source.nar_size() as u64);
        if folder.available_bytes().is_some_and(|free| free < needed) {
            return Err(io::Error::other("too little free disk space to keep it"));
        }
        // Reading checks the hash, so a file that a crash cut short does no harm, and
        // nothing has to wait for the disk.
        folder.write(&name, &mut source.reader())
    }

    // Remove what is over the limits, least recently used first, and what no record
    // needs. The caller holds the lock.
    fn clean(&self, folder: &Folder) -> io::Result<()> {
        let mut records = Vec::new();
        let mut others = Vec::new();
        for name in folder.names()? {
            if !name.as_encoded_bytes().starts_with(RECORD.as_bytes()) {
                others.push(name);
                continue;
            }
            let file = folder.file(&name);
            let used = file
                .as_ref()
                .and_then(|file| file.metadata().ok()?.modified().ok());
            let source = file.and_then(read).and_then(|text| source_of(&text));
            records.push((used.unwrap_or(SystemTime::UNIX_EPOCH), name, source));
        }
        records.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut kept = BTreeSet::new();
        let mut references = 0;
        let mut bytes = 0;
        for (_, name, source) in records {
            let source = source.map(|hash| OsString::from(source_name(&hash)));
            let size = source
                .as_ref()
                .and_then(|source| folder.file(source)?.metadata().ok())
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
                let _ = folder.remove(&name);
            }
        }
        for name in others {
            // Also what a killed process left. Something else is not ours.
            let ours = [SOURCE, TEMPORARY]
                .iter()
                .any(|start| name.as_encoded_bytes().starts_with(start.as_bytes()));
            if ours && !kept.contains(&name) {
                let _ = folder.remove(&name);
            }
        }
        Ok(())
    }
}

impl ReferenceCache for Remotes<'_> {
    fn record(&self, key: &str) -> Option<String> {
        let file = self.open()?.file(record_name(key))?;
        let text = read(&file)?;
        // The order of removal goes by this time.
        let _ = file.set_modified(SystemTime::now());
        Some(text)
    }

    fn source(&self, nar_hash: &str) -> Option<File> {
        self.open()?.file(source_name(nar_hash))
    }

    fn store(
        &self,
        key: &str,
        record: &str,
        nar_hash: &str,
        source: &PinnedArchive,
    ) -> io::Result<()> {
        let (folder, _lock) = self.lock()?;
        let name = record_name(key);
        let write_record = || folder.write(&name, &mut record.as_bytes());
        // Such as an archive that is downloaded each time. This needs no space for the
        // source.
        let there = folder.file(source_name(nar_hash));
        if there.is_some_and(|kept| has_hash(&kept, source)) {
            let stored = write_record();
            if stored.is_err() {
                // It can name an older source.
                let _ = folder.remove(&name);
            }
            return stored.and(self.clean(&folder));
        }
        match folder.remove(&name) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        // The old source can make room for the new one.
        self.clean(&folder)?;
        let stored = if source.nar_size() as u64 > self.limits.source {
            Err(io::Error::other("the source is too large to keep"))
        } else {
            self.write_source(&folder, nar_hash, source)
                .and_then(|()| write_record())
        };
        stored.and(self.clean(&folder))
    }

    fn renew(&self, key: &str, old: &str, new: &str, nar_hash: &str) -> io::Result<()> {
        let (folder, _lock) = self.lock()?;
        let name = record_name(key);
        // The source was checked before the lock, and its file can have lost its name since.
        let there = folder.file(source_name(nar_hash)).is_some();
        match folder.file(&name).and_then(read) {
            Some(record) if record != old => return Ok(()),
            Some(_) if there => {}
            _ => {
                self.clean(&folder)?;
                return Err(io::Error::other("another process removed it"));
            }
        }
        folder
            .write(&name, &mut new.as_bytes())
            .and(self.clean(&folder))
    }

    fn dir(&self) -> Option<&Path> {
        Some(&self.dir)
    }
}

/// After a locked input was stored in `inputs`, let the same source in this cache use
/// that file.
pub(crate) fn share_input(cache_dir: &Path, nar_hash: &str, input: &Path) {
    let Ok(folder) = Folder::open(&cache_dir.join("remotes")) else {
        return;
    };
    let name = source_name(nar_hash);
    // Most inputs are not there.
    if folder.file(&name).is_none() {
        return;
    }
    let _ = folder.lock().and_then(|_lock| {
        // It can have been removed before the lock.
        folder.file(&name).ok_or(io::ErrorKind::NotFound)?;
        let input = File::options()
            .read(true)
            .custom_flags(open_flags())
            .open(input)?;
        if !input.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        folder.share(&name, &input)
    });
}

/// The opened directory of this cache. It was checked after it was opened, and everything
/// in it is used through it, so this keeps working in the directory that was checked.
struct Folder(File);

impl Folder {
    // Fails unless this user alone can have written to it.
    fn open(path: &Path) -> io::Result<Self> {
        let dir = File::options()
            .read(true)
            .custom_flags(open_flags())
            .open(path)?;
        if !crate::fs::is_private(&dir.metadata()?) {
            return Err(io::Error::other("not a private directory"));
        }
        Ok(Self(dir))
    }

    fn lock(&self) -> io::Result<FileLock> {
        FileLock::try_exclusive(self.0.try_clone()?)
    }

    // An ordinary file, for reading.
    fn file(&self, name: impl AsRef<OsStr>) -> Option<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = fs::openat(&self.0, name.as_ref(), flags, Mode::empty()).ok()?;
        let file = File::from(file);
        file.metadata().ok()?.is_file().then_some(file)
    }

    fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        Ok(names)
    }

    fn remove(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        Ok(fs::unlinkat(&self.0, name.as_ref(), AtFlags::empty())?)
    }

    fn write(&self, name: &str, contents: &mut dyn Read) -> io::Result<()> {
        self.publish(name, |temporary| {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            let file = fs::openat(&self.0, temporary, flags, Mode::RUSR | Mode::WUSR)?;
            io::copy(contents, &mut File::from(file)).map(drop)
        })
    }

    fn share(&self, name: &str, input: &File) -> io::Result<()> {
        self.publish(name, |temporary| share(input, &self.0, temporary.as_ref()))
    }

    // Make a file with a temporary name, then replace the one with this name. The caller
    // holds the lock, so one temporary name is enough.
    fn publish(&self, name: &str, make: impl FnOnce(&str) -> io::Result<()>) -> io::Result<()> {
        let temporary = format!("{TEMPORARY}file");
        let _ = self.remove(&temporary);
        let made =
            make(&temporary).and_then(|()| Ok(fs::renameat(&self.0, &temporary, &self.0, name)?));
        // Renaming does nothing if both are the same file.
        let _ = self.remove(&temporary);
        made
    }

    fn available_bytes(&self) -> Option<u64> {
        Some(crate::store::available(&fs::fstatvfs(&self.0).ok()?))
    }
}

fn record_name(key: &str) -> String {
    format!("{RECORD}{}", hex::encode(Sha256::digest(key)))
}

fn source_name(nar_hash: &str) -> String {
    format!("{SOURCE}{}", hex::encode(Sha256::digest(nar_hash)))
}

fn read(file: impl Read) -> Option<String> {
    let mut text = String::new();
    file.take(MAX_RECORD).read_to_string(&mut text).ok()?;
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

    impl Remotes<'_> {
        fn record_path(&self, key: &str) -> PathBuf {
            self.dir.join(record_name(key))
        }

        fn source_path(&self, nar_hash: &str) -> PathBuf {
            self.dir.join(source_name(nar_hash))
        }
    }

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
    fn it_keeps_working_in_the_folder_that_was_checked() {
        let fx = Fixture::new();
        let remotes = fx.remotes();
        let hash = store(&remotes, "a", "a").unwrap();
        let (folder, _lock) = remotes.lock().unwrap();
        // Another folder has the name now.
        let checked = fx.dir.path().join("checked");
        std::fs::rename(&remotes.dir, &checked).unwrap();
        std::fs::create_dir(&remotes.dir).unwrap();
        for name in [record_name("a"), source_name(&hash)] {
            std::fs::write(remotes.dir.join(name), "foreign").unwrap();
        }
        let text = |name: String| folder.file(name).and_then(read).unwrap();
        assert_eq!(text(record_name("a")), record(&hash));
        assert_ne!(text(source_name(&hash)), "foreign");
        let (archive, other) = source("b");
        remotes.write_source(&folder, &other, &archive).unwrap();
        folder
            .write(&record_name("b"), &mut record(&other).as_bytes())
            .unwrap();
        remotes.clean(&folder).unwrap();
        assert_eq!(folder.names().unwrap().len(), 4);
        assert_eq!(std::fs::read_dir(&checked).unwrap().count(), 4);
        folder.remove(record_name("b")).unwrap();
        remotes.clean(&folder).unwrap();
        assert_eq!(std::fs::read_dir(&checked).unwrap().count(), 2);
        // Nothing was changed there.
        assert_eq!(fx.names(), 2);
        for name in [record_name("a"), source_name(&hash)] {
            assert_eq!(std::fs::read(remotes.dir.join(name)).unwrap(), b"foreign");
        }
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
