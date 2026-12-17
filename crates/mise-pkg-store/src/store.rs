use crate::metadata::PREFIX;
use crate::{Client, Compression, Error, Object};
use rustix::fs::{CWD, RenameFlags, fsync, renameat_with};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

mod nar;

const STAGE_PREFIX: &str = ".mise-pkg-stage-";

/// The authenticated upstream object and the path to its verified local tree.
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
    /// No relocation or execution takes place.
    ///
    /// Each object may contain up to 100,000 nodes, nested at most 64 levels.
    /// Relative links must stay inside their object. Absolute Nix links into
    /// verified direct dependencies are stored relatively. Targets can be real
    /// directories, regular files or a single alias to a regular sibling file.
    /// Root symlinks, links through symlinked dependency directories and
    /// targets containing `..` after a named component are unsupported.
    pub fn install<R: Read>(
        &self,
        root: &str,
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        self.install_with(root, store, fetch, false)
    }

    /// Like [Self::install], but keep every symlink target exactly as
    /// signed, absolute `/nix/store` targets and links between objects
    /// included. Links are neither checked nor followed, so the objects are
    /// only meaningful at their original store paths, such as build inputs
    /// mounted read-only at `/nix/store` in a sandbox. The store layouts
    /// differ, so never share a directory with [Self::install]. An object in
    /// the other layout fails verification.
    pub fn install_verbatim<R: Read>(
        &self,
        root: &str,
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        self.install_with(root, store, fetch, true)
    }

    fn install_with<R: Read>(
        &self,
        root: &str,
        store: &Path,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
        verbatim: bool,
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
        // Reverse breadth-first order can visit a shared dependency too late.
        // Walk references in postorder, skipping back edges. Absolute links
        // across a back edge fail closed even with a populated local cache.
        let by_path: HashMap<_, _> = objects.iter().map(|o| (o.store_path.as_str(), o)).collect();
        let mut seen = HashSet::new();
        let mut verified = HashSet::new();
        let mut pending = vec![(&objects[0], false)];
        while let Some((object, expanded)) = pending.pop() {
            if !expanded {
                if seen.insert(&object.store_path) {
                    pending.push((object, true));
                    for reference in &object.references {
                        pending.push((by_path[reference.as_str()], false));
                    }
                }
                continue;
            }
            let path = store.join(&object.store_path[PREFIX.len()..]);
            let links = nar::Links {
                store: &store,
                dependencies: object
                    .references
                    .iter()
                    .filter(|r| verified.contains(r.as_str()))
                    .map(|r| &r[PREFIX.len()..])
                    .collect(),
                verbatim,
            };
            install_one(object, &path, &links, &mut fetch).map_err(|source| Error::Store {
                path: object.store_path.clone(),
                source,
            })?;
            verified.insert(object.store_path.as_str());
        }
        let installed = objects
            .into_iter()
            .map(|object| Installed {
                path: store.join(&object.store_path[PREFIX.len()..]),
                object,
            })
            .collect();
        Ok(installed)
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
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
    if depth > crate::nar::MAX_DEPTH {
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
    use rustix::io::Errno;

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
}

fn install_one<R: Read>(
    object: &Object,
    path: &Path,
    links: &nar::Links,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
) -> io::Result<()> {
    let store = links.store;
    match path.symlink_metadata() {
        Ok(_) => return verify_existing(object, path, links),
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
    let store_dir = File::open(store)?;
    let basename = &object.store_path[PREFIX.len()..];
    let mut directories = Vec::new();
    let (stage, tree) = nar::extract(
        BufReader::new(archive),
        links,
        basename.len(),
        &mut directories,
    )?;
    let published = directories
        .iter()
        // Extraction records directories in postorder. Flush their entries
        // after the files and children, before publishing the root.
        .try_for_each(|dir| {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555))?;
            fsync(File::open(dir)?).map_err(io::Error::from)
        })
        // Check what the filesystem retained, including filename bytes on
        // filesystems that normalize Unicode, before exposing the final path.
        .and_then(|()| verify_existing(object, &tree, links))
        .and_then(|()| {
            renameat_with(CWD, &tree, CWD, path, RenameFlags::NOREPLACE).map_err(io::Error::from)
        });
    if let Err(error) = published {
        // Restore writable staging directories so TempDir can remove the tree.
        for dir in directories {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        if error.kind() == io::ErrorKind::AlreadyExists {
            // A concurrent installer won publication. Verify its tree too.
            return verify_existing(object, path, links);
        }
        return Err(error);
    }
    if tree == stage.dir.path() {
        let _ = stage.dir.keep();
    } else {
        // A regular-file root leaves the empty staging directory behind.
        drop(stage);
    }
    fsync(&store_dir)?;
    Ok(())
}

fn verify_existing(object: &Object, path: &Path, links: &nar::Links) -> io::Result<()> {
    let mut hash = CheckedWriter::new(io::sink(), object.nar_size);
    nar::encode(path, &mut hash, links)?;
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

fn nix_hash(bytes: &[u8; 32]) -> String {
    let mut result = String::from("sha256:");
    crate::identity::append_nix32(&mut result, bytes);
    result
}

#[cfg(test)]
mod tests;
