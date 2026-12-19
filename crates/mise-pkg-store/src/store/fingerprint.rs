//! Reuse of an unchanged verbatim object without hashing its contents again.
//!
//! After an existing object's full NAR hash matches, its metadata is
//! recorded in a manifest in the store's private state. The next reuse walks
//! the object with lstat alone. If every entry still has the same path,
//! type, device, inode, size, mode, owner, group, link count, modification
//! and change times (nanoseconds), and symlink target, the object is reused
//! without reading its files. Anything else, including a missing or
//! unreadable manifest, falls back to the full hash, so the fingerprint can
//! only skip work, never fail an object.
//!
//! The change time is what makes this sound. No call available to a user
//! sets it: writing, truncating, chmod, chown, renaming, replacing, linking,
//! and setting an extended attribute, ACL or file flag all update it, and so
//! does restoring the modification time. A copy, a restore from backup or a
//! move to another volume changes the device or inode. What it cannot see is
//! bit rot on the device, and a change by root or by raw writes to the disk
//! that keeps or resets the change time.
//!
//! Manifests live in [DIRECTORY], one per object under its store name.
//! Anything that removes an object should remove its manifest too, though a
//! manifest left behind can never vouch for a later object at the same name:
//! it binds the signed NAR hash and size, and a new tree has new inodes and
//! change times.
use super::invalid;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

/// The store's private directory of object fingerprints. Never an object
/// name, which starts with a 32-character hash.
pub(crate) const DIRECTORY: &str = ".mise-pkg-fingerprints-v1";
const MAGIC: &[u8] = b"mise-pkg store fingerprint\0";
const FORMAT: u8 = 1;
// 100,000 nodes with long names stay well below this.
const LIMIT: u64 = 64 << 20;

#[cfg(test)]
thread_local! {
    /// Full hashes of existing objects on this thread.
    pub(crate) static FULL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Verify the existing object at `path` in `store`, which `full` hashes in
/// full. Skip `full` if the object is unchanged since a full hash recorded
/// its fingerprint. Record one after `full` succeeds, if the object did not
/// change while it ran. Discard it when `full` fails.
pub(super) fn verify(
    store: &Path,
    path: &Path,
    (nar_size, nar_hash): (u64, &str),
    full: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("invalid store name"))?;
    let manifest = store.join(DIRECTORY).join(name);
    let mut expected = binding(name, nar_size, nar_hash);
    let header = expected.len();
    let before = snapshot(path, &mut expected).map(|()| expected);
    if let Ok(expected) = &before
        && read(store, &manifest).is_ok_and(|recorded| recorded == *expected)
    {
        return Ok(());
    }
    #[cfg(test)]
    FULL.with(|n| n.set(n.get() + 1));
    if let Err(error) = full() {
        // Only an unchanged tree can match a manifest, so a stale one could
        // only cost a walk. Remove it anyway.
        let _ = forget(store, &manifest);
        return Err(error);
    }
    // A manifest is a cache. Failing to write one leaves the next reuse
    // to hash in full, so it never fails an object.
    if let Ok(before) = before {
        let mut after = before[..header].to_vec();
        if snapshot(path, &mut after).is_ok() && after == before {
            let _ = write(store, name, &before);
        }
    }
    Ok(())
}

/// Remove every fingerprint in `store`, so that the next reuse of each
/// verbatim object hashes it in full.
pub(crate) fn forget_all(store: &Path) -> io::Result<()> {
    let directory = store.join(DIRECTORY);
    match super::open_private(&directory) {
        Ok(_) => fs::remove_dir_all(directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn forget(store: &Path, manifest: &Path) -> io::Result<()> {
    super::open_private(&store.join(DIRECTORY))?;
    match fs::remove_file(manifest) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn binding(name: &OsStr, nar_size: u64, nar_hash: &str) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.push(FORMAT);
    bytes_field(&mut bytes, name.as_bytes());
    bytes.extend(nar_size.to_le_bytes());
    bytes_field(&mut bytes, nar_hash.as_bytes());
    bytes
}

fn bytes_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
}

/// Append the metadata of every entry under `root`, root first, in sorted
/// order, without following links. Bounded like an object.
fn snapshot(root: &Path, out: &mut Vec<u8>) -> io::Result<()> {
    let mut remaining = crate::nar::MAX_NODES;
    entry(root, &mut Vec::new(), out, 0, &mut remaining)
}

fn entry(
    path: &Path,
    relative: &mut Vec<u8>,
    out: &mut Vec<u8>,
    depth: usize,
    remaining: &mut usize,
) -> io::Result<()> {
    if depth > crate::nar::MAX_DEPTH {
        return Err(invalid("stored tree exceeds depth limit"));
    }
    *remaining = remaining
        .checked_sub(1)
        .ok_or_else(|| invalid("too many entries"))?;
    let meta = path.symlink_metadata()?;
    let kind = meta.file_type();
    bytes_field(out, relative);
    out.push(if kind.is_dir() {
        b'd'
    } else if kind.is_file() {
        b'f'
    } else if kind.is_symlink() {
        b'l'
    } else if kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device()
    {
        b'o'
    } else {
        b'?'
    });
    for field in [
        meta.dev(),
        meta.ino(),
        meta.size(),
        u64::from(meta.mode()),
        u64::from(meta.uid()),
        u64::from(meta.gid()),
        meta.nlink(),
        meta.mtime() as u64,
        meta.mtime_nsec() as u64,
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
    ] {
        out.extend(field.to_le_bytes());
    }
    if kind.is_symlink() {
        bytes_field(out, fs::read_link(path)?.as_os_str().as_bytes());
    }
    if kind.is_dir() {
        let mut names = fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort_unstable();
        for name in names {
            let len = relative.len();
            if len > 0 {
                relative.push(b'/');
            }
            relative.extend(name.as_bytes());
            entry(&path.join(&name), relative, out, depth + 1, remaining)?;
            relative.truncate(len);
        }
    }
    Ok(())
}

// Only a private manifest in a private directory, both owned by this user,
// can vouch for an object.
fn read(store: &Path, manifest: &Path) -> io::Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, open};

    super::open_private(&store.join(DIRECTORY))?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(open(manifest, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > LIMIT
    {
        return Err(invalid("untrusted store fingerprint"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Neither the file nor the rename is synced: a manifest lost or cut short
// in a crash only fails to match, which costs one full hash.
fn write(store: &Path, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
    let directory = super::create_private(&store.join(DIRECTORY))?;
    drop(directory);
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp-")
        .tempfile_in(store.join(DIRECTORY))?;
    temp.write_all(bytes)?;
    temp.persist(store.join(DIRECTORY).join(name))?;
    Ok(())
}
