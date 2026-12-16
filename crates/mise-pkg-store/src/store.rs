use crate::metadata::{ALPHABET, PREFIX};
use crate::{Client, Compression, Error, Object};
use rustix::fs::{CWD, RenameFlags, fsync, renameat_with};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

mod nar;

const STAGE_PREFIX: &str = ".mise-pkg-stage-";

/// The authenticated upstream object and the path to its unmodified local tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub object: Object,
    pub path: PathBuf,
}

impl Client {
    /// Resolve the complete closure, then verify and publish immutable objects
    /// one by one. Returns the root first. An error may leave complete verified
    /// objects for reuse, never a partially extracted object at its final path.
    ///
    /// Supply a dedicated, user-owned directory under a trusted parent. It will be
    /// created with mode 0700 if absent. Existing objects are rehashed without
    /// downloading their archives. The store reserves the `.mise-pkg-stage-`
    /// prefix. Cleanup reclaims interrupted stages and skips locked ones.
    /// On macOS, if the filesystem denies renaming a read-only directory,
    /// publication requires atomic directory cloning on that filesystem.
    /// No relocation or execution takes place.
    ///
    /// Each object may contain up to 100,000 nodes, nested at most 64 levels.
    /// Symlinks must be relative and stay inside the object. Root symlinks and
    /// targets containing `..` after a named component are unsupported.
    pub fn install<R: Read>(
        &self,
        root: &str,
        store: &Path,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        // Anchor before any callback can change the working directory. Trim
        // trailing slashes and /. without resolving the final symlink.
        let store =
            std::path::absolute(store.components().as_path()).map_err(|source| Error::Store {
                path: store.display().to_string(),
                source,
            })?;
        let objects = self.resolve(root, &mut fetch)?;
        private_dir(&store).map_err(|source| Error::Store {
            path: store.display().to_string(),
            source,
        })?;
        let mut installed = Vec::with_capacity(objects.len());
        for object in objects.into_iter().rev() {
            let path = store.join(&object.store_path[PREFIX.len()..]);
            install_one(&object, &path, &store, &mut fetch).map_err(|source| Error::Store {
                path: object.store_path.clone(),
                source,
            })?;
            installed.push(Installed { object, path });
        }
        installed.reverse();
        Ok(installed)
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn context(operation: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("{operation}: {error}"))
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let meta = path.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid("expected a private, user-owned directory"));
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(random) = name
            .as_encoded_bytes()
            .strip_prefix(STAGE_PREFIX.as_bytes())
        else {
            continue;
        };
        if (34 - nar::FILE_SUFFIX_LEN..=244).contains(&name.len())
            && random.iter().all(u8::is_ascii_alphanumeric)
            && let Some(_lock) = try_lock_stage(&entry.path())?
        {
            let stage = entry.path();
            make_writable(&stage, 0)?;
            fs::remove_dir_all(stage)?;
        }
    }
    Ok(())
}

fn make_writable(path: &Path, depth: usize) -> io::Result<()> {
    if depth > nar::MAX_DEPTH {
        return Err(invalid("abandoned stage exceeds depth limit"));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_writable(&entry.path(), depth + 1)?;
        }
    }
    Ok(())
}

// A publisher and a cleaner contend only for the same stage. The lock
// follows its inode through rename and is released on process exit.
fn try_lock_stage(path: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags, open};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = match open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match directory.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    // The stage may have been published or removed between open and lock.
    let current = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let locked = directory.metadata()?;
    Ok((current.dev() == locked.dev() && current.ino() == locked.ino()).then_some(directory))
}

enum Publication {
    Renamed,
    // Another installer won the race or macOS created a separate clone.
    // In both cases the original stage still needs cleanup.
    VerifyDestination,
}

struct Stage {
    // Drop the temporary tree before releasing the lock, including on errors.
    dir: tempfile::TempDir,
    _lock: File,
}

impl Stage {
    fn new(store: &Path, len: usize) -> io::Result<Self> {
        for _ in 0..8 {
            let dir = tempfile::Builder::new()
                .prefix(STAGE_PREFIX)
                .rand_bytes(len - STAGE_PREFIX.len())
                .tempdir_in(store)?;
            if let Some(lock) = try_lock_stage(dir.path())? {
                return Ok(Self { dir, _lock: lock });
            }
            // A sweep claimed the still-empty directory between mkdir and
            // lock. Leave removal to that sweep and choose another name.
            let _ = dir.keep();
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "could not reserve a staging directory",
        ))
    }

    fn publish(&self, tree: &Path, path: &Path) -> io::Result<Publication> {
        match renameat_with(CWD, tree, CWD, path, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(Publication::Renamed),
            Err(Errno::EXIST) => Ok(Publication::VerifyDestination),
            #[cfg(target_os = "macos")]
            Err(Errno::ACCESS) if tree == self.dir.path() => self.clone_directory(path),
            Err(e) => Err(context("rename verified object without replacement")(
                e.into(),
            )),
        }
    }

    // macOS 14 can require write permission on a directory even for a
    // same-parent rename. Never expose a writable root. Clone the sealed
    // tree from its locked descriptor in one exclusive filesystem operation.
    #[cfg(target_os = "macos")]
    fn clone_directory(&self, path: &Path) -> io::Result<Publication> {
        use rustix::fs::{CloneFlags, fclonefileat};
        // Without NOFOLLOW a racing dangling symlink can redirect the clone
        // to a missing target outside the store, despite the exclusive create.
        match fclonefileat(&self._lock, CWD, path, CloneFlags::NOFOLLOW) {
            Ok(()) | Err(Errno::EXIST) => Ok(Publication::VerifyDestination),
            Err(e) => Err(context(
                "clone verified directory after rename permission denied",
            )(e.into())),
        }
    }
}

fn install_one<R: Read>(
    object: &Object,
    path: &Path,
    store: &Path,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(_) => return verify_existing(object, path).map_err(context("verify cached object")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let transfer = verified_file(
        store,
        fetch(&object.url)?,
        object.file_size,
        &object.file_hash,
    )?;
    let archive = match object.compression {
        Compression::Zstd => {
            let mut decoder = zstd::Decoder::new(transfer)?;
            decoder.window_log_max(26)?; // 64 MiB maximum decoder window.
            verified_file(store, decoder, object.nar_size, &object.nar_hash)?
        }
        Compression::None => {
            if object.file_hash != object.nar_hash || object.file_size != object.nar_size {
                return Err(invalid("uncompressed NAR mismatch"));
            }
            transfer
        }
    };
    let store_dir = File::open(store).map_err(context("open store directory"))?;
    let basename = &object.store_path[PREFIX.len()..];
    let mut directories = Vec::new();
    let (stage, tree) = nar::extract(
        BufReader::new(archive),
        store,
        basename.len(),
        &mut directories,
    )
    .map_err(context("extract NAR"))?;
    let published = directories
        .iter()
        // Extraction records directories in postorder. Flush their entries
        // after the files and children, before publishing the root.
        .try_for_each(|dir| {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555))
                .map_err(context("seal staged directory"))?;
            let fd = File::open(dir).map_err(context("open sealed directory"))?;
            fsync(fd)
                .map_err(io::Error::from)
                .map_err(context("sync staged directory"))
        })
        // Check what the filesystem retained, including filename bytes on
        // filesystems that normalize Unicode, before exposing the final path.
        .and_then(|()| verify_existing(object, &tree).map_err(context("verify staged object")))
        .and_then(|()| stage.publish(&tree, path));
    match published {
        Ok(Publication::Renamed) => {
            if tree == stage.dir.path() {
                let _ = stage.dir.keep();
            } else {
                // A regular-file root leaves the empty staging directory behind.
                stage.dir.close().map_err(context("remove empty stage"))?;
            }
        }
        result => {
            // Only the unpublished stage is made writable, still under lock.
            for dir in directories {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    .map_err(context("restore staged directory for cleanup"))?;
            }
            result?;
            stage
                .dir
                .close()
                .map_err(context("remove unpublished stage"))?;
            verify_existing(object, path).map_err(context("verify published object"))?;
        }
    }
    fsync(&store_dir)
        .map_err(io::Error::from)
        .map_err(context("sync store directory"))
}

fn verify_existing(object: &Object, path: &Path) -> io::Result<()> {
    let mut hash = CheckedWriter::new(io::sink(), object.nar_size);
    nar::encode(path, &mut hash)?;
    hash.finish(&object.nar_hash)
}

// Spool bounded inputs to anonymous files so neither compressed bytes nor a
// partially authenticated NAR are interpreted as filesystem operations.
fn verified_file(store: &Path, reader: impl Read, size: u64, expected: &str) -> io::Result<File> {
    let mut file = tempfile::tempfile_in(store)?;
    let mut writer = CheckedWriter::new(&mut file, size);
    io::copy(&mut reader.take(size + 1), &mut writer)?;
    writer.finish(expected)?;
    file.rewind()?;
    Ok(file)
}

struct CheckedWriter<W> {
    inner: W,
    remaining: u64,
    hash: Sha256,
}

impl<W> CheckedWriter<W> {
    fn new(inner: W, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
            hash: Sha256::new(),
        }
    }

    fn finish(self, expected: &str) -> io::Result<()> {
        if self.remaining != 0 {
            return Err(invalid("size mismatch"));
        }
        if nix_hash(&self.hash.finalize().into()) != expected {
            return Err(invalid("SHA-256 mismatch"));
        }
        Ok(())
    }
}

impl<W: Write> Write for CheckedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(invalid("size exceeded"));
        }
        let count = self.inner.write(bytes)?;
        self.remaining -= count as u64;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// Nix treats the digest as a little-endian integer, most significant digit first.
fn nix_hash(bytes: &[u8; 32]) -> String {
    let mut result = String::from("sha256:");
    for bit in (0..256).step_by(5).rev() {
        let byte = bit / 8;
        let pair = u16::from_le_bytes([bytes[byte], bytes.get(byte + 1).copied().unwrap_or(0)]);
        result.push(ALPHABET[((pair >> (bit % 8)) & 31) as usize] as char);
    }
    result
}

#[cfg(test)]
mod tests;
