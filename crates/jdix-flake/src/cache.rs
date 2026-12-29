//! Verified flake inputs, keyed by NAR hash, shared across commands.
//! mise-pkg authenticates every entry against the lock before use.
use jdix_core::FileLock;
use jdix_core::printable::printable_text;
use jdix_nix_build::{DamagedEntry, SourceCache};
use jdix_store::source::Spool;
use rustix::fs::CWD;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub(crate) const MAX_RECORD: u64 = 64 * 1024;
// The start of a temporary name in the cache.
const TEMPORARY: &str = ".new-";
// No release takes this long to write an entry.
const OLD: Duration = Duration::from_secs(24 * 60 * 60);

pub struct Cache {
    dir: PathBuf,
    damaged: Mutex<Damaged>,
}

/// What this process found out about damaged entries.
#[derive(Default)]
struct Damaged {
    /// What the user was not told yet.
    messages: Vec<String>,
    /// Entries to report as missing, so that they are substituted again, with
    /// the label of an input that has each.
    hidden: BTreeMap<String, String>,
}

impl Cache {
    pub fn open(cache_dir: &std::path::Path) -> crate::Result<Self> {
        let dir = cache_dir.join("inputs");
        crate::fs::private_dir(&dir)?;
        let cache = Self {
            dir,
            damaged: Mutex::default(),
        };
        cache.remove_leftovers();
        Ok(cache)
    }

    /// As [Self::spool] for the cache in `cache_dir`, without a cache: its directory is
    /// only made if a source needs it.
    pub fn spool_in(cache_dir: &Path) -> Spool {
        Spool::made_on_use(cache_dir.join("inputs"))
    }

    /// The private directory for the temporary files of large inputs.
    pub fn spool(&self) -> Spool {
        Spool::new(&self.dir)
    }

    fn damage(&self) -> MutexGuard<'_, Damaged> {
        self.damaged.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One line for each damaged entry since the last call.
    pub(crate) fn take_damaged(&self) -> Vec<String> {
        std::mem::take(&mut self.damage().messages)
    }

    /// Entries that are missing until they are substituted again: NAR hash and label.
    pub(crate) fn hidden_damaged(&self) -> BTreeMap<String, String> {
        self.damage().hidden.clone()
    }

    /// Show such entries again.
    pub(crate) fn show_damaged(&self) {
        self.damage().hidden.clear();
    }

    fn open_entry(&self, nar_hash: &str) -> io::Result<Option<File>> {
        if self.damage().hidden.contains_key(nar_hash) {
            return Ok(None);
        }
        self.open_path(self.path("", nar_hash))
    }

    // Entries get a temporary name first. A process that was killed leaves it.
    fn remove_leftovers(&self) {
        // Without the lock, a name can belong to a running process.
        let Some(_lock) = File::open(&self.dir)
            .ok()
            .and_then(|dir| FileLock::try_exclusive(dir).ok())
        else {
            return;
        };
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let old = || {
                let changed = entry.metadata().and_then(|meta| meta.modified());
                changed.is_ok_and(|time| time.elapsed().is_ok_and(|age| age > OLD))
            };
            let name = name.as_encoded_bytes();
            // Earlier releases use the second prefix and take no lock.
            if name.starts_with(TEMPORARY.as_bytes()) || name.starts_with(b".tmp") && old() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    // Give an entry a temporary name with `make`, then its own.
    fn publish<T>(
        &self,
        path: &Path,
        replace: bool,
        make: impl FnMut(&Path) -> io::Result<T>,
        fill: impl FnOnce(&mut T) -> io::Result<()>,
    ) -> io::Result<()> {
        // Keep [Self::remove_leftovers] of other processes away. A file system
        // without locks has no such cleanup either.
        let _lock = FileLock::shared(File::open(&self.dir)?).ok();
        let mut temp = tempfile::Builder::new()
            .prefix(TEMPORARY)
            .make_in(&self.dir, make)?;
        fill(temp.as_file_mut())?;
        let result = if replace {
            temp.persist(path).map(drop)
        } else {
            temp.persist_noclobber(path).map(drop)
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.error),
        }
    }

    fn path(&self, prefix: &str, key: &str) -> PathBuf {
        self.dir
            .join(format!("{prefix}{}", hex::encode(Sha256::digest(key))))
    }

    fn open_path(&self, path: PathBuf) -> io::Result<Option<File>> {
        let named = |kind, what: &str| {
            let path = printable_text(&path.display().to_string());
            io::Error::new(kind, format!("{path}: {what}"))
        };
        match File::options()
            .read(true)
            .custom_flags(open_flags())
            .open(&path)
        {
            Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
            Ok(_) => Err(named(io::ErrorKind::Other, "not a regular file")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            // jdix writes no links here, so this is not its entry.
            Err(err) if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => Err(
                io::Error::new(io::ErrorKind::InvalidData, "the entry is a symbolic link"),
            ),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                Err(named(err.kind(), &err.to_string()))
            }
            Err(err) => Err(err),
        }
    }

    fn write(&self, path: PathBuf, bytes: &[u8], replace: bool) -> io::Result<()> {
        self.publish(&path, replace, new_file, |file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .map_err(|err| self.explain(err))
    }

    fn share_with_remotes(&self, nar_hash: &str) {
        if let Some(cache_dir) = self.dir.parent() {
            crate::remotes::share_input(cache_dir, nar_hash, &self.path("", nar_hash));
        }
    }

    // Name the directory when the disk is full.
    fn explain(&self, err: io::Error) -> io::Error {
        match err.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => io::Error::new(
                err.kind(),
                format!(
                    "cannot store a flake input in {}: {err}",
                    self.dir.display()
                ),
            ),
            _ => err,
        }
    }
}

pub(crate) fn new_file(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

// Name the same file, which takes no more space.
#[cfg(target_os = "linux")]
pub(crate) fn share(file: &File, dir: impl AsFd, path: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, linkat};
    use std::os::fd::AsRawFd;
    let open = format!("/proc/self/fd/{}", file.as_raw_fd());
    linkat(CWD, open, dir, path, AtFlags::SYMLINK_FOLLOW)?;
    Ok(())
}

// APFS shares the blocks of the two files.
#[cfg(target_os = "macos")]
pub(crate) fn share(file: &File, dir: impl AsFd, path: &Path) -> io::Result<()> {
    use rustix::fs::{CloneFlags, fclonefileat};
    fclonefileat(file, dir, path, CloneFlags::empty())?;
    Ok(())
}

// Copy with positional reads: the input that uses the file shares its position.
fn copy(from: &File, to: &mut File) -> io::Result<()> {
    let mut buf = vec![0; 256 << 10];
    let mut offset = 0;
    loop {
        match from.read_at(&mut buf, offset) {
            Ok(0) => return to.sync_all(),
            Ok(read) => {
                to.write_all(&buf[..read])?;
                offset += read as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

// Opening a FIFO without the second flag waits for a writer.
pub(crate) fn open_flags() -> i32 {
    use rustix::fs::OFlags;
    (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32
}

impl SourceCache for Cache {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(self
            .open_entry(nar_hash)?
            .map(|f| Box::new(f) as Box<dyn Read>))
    }

    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()> {
        self.write(self.path("", nar_hash), nar, true)?;
        self.share_with_remotes(nar_hash);
        self.damage().hidden.remove(nar_hash);
        Ok(())
    }

    fn entry_path(&self, nar_hash: &str) -> Option<PathBuf> {
        Some(self.path("", nar_hash))
    }

    fn damaged(&self, entry: &DamagedEntry<'_>) {
        let mut damage = self.damage();
        damage.messages.push(entry.message.clone());
        if entry.substituted {
            let label = entry.label.to_owned();
            damage.hidden.insert(entry.nar_hash.to_owned(), label);
        }
    }

    fn spool(&self) -> Option<Spool> {
        Some(self.spool())
    }

    fn store_file(&self, nar_hash: &str, nar: &File) -> io::Result<()> {
        let path = self.path("", nar_hash);
        let shared = nar
            .sync_all()
            .and_then(|()| self.publish(&path, true, |path| share(nar, CWD, path), |()| Ok(())));
        if shared.is_err() {
            // Some file systems can do neither.
            self.publish(&path, true, new_file, |file| copy(nar, file))
                .map_err(|err| self.explain(err))?;
        }
        self.share_with_remotes(nar_hash);
        self.damage().hidden.remove(nar_hash);
        Ok(())
    }

    fn open_file(&self, nar_hash: &str) -> io::Result<Option<File>> {
        self.open_entry(nar_hash)
    }

    fn open_record(&self, key: &str) -> io::Result<Option<String>> {
        let Some(file) = self.open_path(self.path("r-", key))? else {
            return Ok(None);
        };
        let bytes = crate::transport::read_limited(file, MAX_RECORD)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| io::Error::other("invalid cache record"))
    }

    fn store_record(&self, key: &str, record: &str) -> io::Result<()> {
        if record.len() as u64 > MAX_RECORD {
            return Err(io::Error::other("cache record is too large"));
        }
        self.write(self.path("r-", key), record.as_bytes(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn names(cache: &Cache) -> Vec<String> {
        let entries = std::fs::read_dir(&cache.dir).unwrap();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn read(cache: &Cache, key: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut file = cache.open_file(key).unwrap().unwrap();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_temporary_file_becomes_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        cache.store("sha256-a", b"damaged").unwrap();
        let file = tempfile::tempfile_in(cache.spool().dir()).unwrap();
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        file.write_all_at(b"verified", 0).unwrap();
        cache.store_file("sha256-a", &file).unwrap();
        assert_eq!(read(&cache, "sha256-a"), b"verified");
        assert_eq!(names(&cache).len(), 1);
        let meta = cache
            .open_file("sha256-a")
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        #[cfg(target_os = "linux")]
        assert_eq!(meta.ino(), file.metadata().unwrap().ino());

        // Another file system can't share it, so it is copied.
        let mut other = new_file(&dir.path().join("copy")).unwrap();
        copy(&file, &mut other).unwrap();
        assert_eq!(std::fs::read(dir.path().join("copy")).unwrap(), b"verified");
    }

    #[test]
    fn what_a_killed_process_left_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        cache.store("sha256-a", b"entry").unwrap();
        cache.store_record("key", "{}").unwrap();
        let kept = names(&cache);
        let new = cache.dir.join(".new-abc");
        let earlier = |name: &str, age| {
            let path = cache.dir.join(name);
            let file = File::create(&path).unwrap();
            file.set_modified(std::time::SystemTime::now() - age)
                .unwrap();
        };
        std::fs::write(&new, b"part").unwrap();
        earlier(".tmpold", 2 * OLD);
        earlier(".tmpnew", OLD / 2);

        // Another process is writing an entry.
        let lock = FileLock::shared(File::open(&cache.dir).unwrap()).unwrap();
        Cache::open(dir.path()).unwrap();
        assert!(new.exists());
        drop(lock);

        Cache::open(dir.path()).unwrap();
        let mut left = names(&cache);
        left.retain(|name| name != ".tmpnew");
        assert_eq!(left, kept);
        assert!(cache.dir.join(".tmpnew").exists());
    }
}
