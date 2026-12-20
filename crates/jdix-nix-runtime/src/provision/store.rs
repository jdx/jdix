use super::{create_file, invalid, private_dir, private_file};
use lzma_rust2::XzReader;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::path::{Component, Path};

/// Only called after authenticating the whole compressed archive. Extract the
/// store alone, ignoring top-level installers and registration data. Both pinned
/// releases list parent directories before children and contain no hard links.
pub(super) fn extract(bytes: &[u8], prefix: &str, store: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(store)?;
    let mut archive = tar::Archive::new(XzReader::new(bytes, false));
    let mut directories = vec![store.to_owned()];
    let mut links = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(invalid("invalid Nix archive path"));
        }
        let path = path
            .strip_prefix(prefix)
            .map_err(|_| invalid("unexpected Nix archive root"))?;
        let Ok(relative) = path.strip_prefix("store") else {
            continue;
        };
        let dest = store.join(relative);
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                DirBuilder::new().mode(0o700).create(&dest)?;
                directories.push(dest);
            }
            tar::EntryType::Regular => {
                let mode = if entry.header().mode()? & 0o111 == 0 {
                    0o400
                } else {
                    0o500
                };
                let mut file = create_file(&dest, mode)?;
                io::copy(&mut entry, &mut file)?;
                file.sync_all()?;
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| invalid("missing Nix link target"))?;
                if !valid_target(relative, &target) {
                    return Err(invalid("Nix link outside runtime store"));
                }
                links.push((dest, target.into_owned()));
            }
            _ => return Err(invalid("unsupported Nix archive entry")),
        }
    }
    // All parent directories must exist before any link is created. A missing
    // parent must never cause a subsequent link to traverse an earlier one.
    for (path, _) in &links {
        private_dir(
            path.parent()
                .ok_or_else(|| invalid("invalid Nix link path"))?,
        )?;
    }
    for (path, target) in links {
        symlink(target, path)?;
    }
    // Parents were created first. Persist children and link entries before
    // their parents, ending with the root of the extracted store.
    for dir in directories.into_iter().rev() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn valid_target(relative: &Path, target: &Path) -> bool {
    if let Ok(absolute) = target.strip_prefix("/nix/store") {
        return absolute
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    }
    // Only leading ".." components can walk up. Do not allow a preceding
    // link component to change the meaning of a later "..".
    let mut depth = relative.components().count().saturating_sub(1);
    for component in target.components() {
        match component {
            Component::Normal(_) => depth = 0,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

/// SHA-256 of records in raw relative pathname byte order. Each record is
/// type (d/f/x/l), big-endian u64 path length, path bytes and, except for
/// directories, SHA-256 of file contents or literal symlink target bytes.
/// Check owner, permissions and link counts separately. Bound traversal even
/// when the on-disk cache is damaged.
pub(super) fn store_digest(store: &Path) -> io::Result<String> {
    let mut pending = vec![store.to_owned()];
    let mut entries = BTreeMap::new();
    let mut remaining = 256 * 1024 * 1024;
    while let Some(dir) = pending.pop() {
        private_dir(&dir)?;
        for entry in dir.read_dir()? {
            if entries.len() >= 4096 {
                return Err(invalid("too many Nix runtime files"));
            }
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(store)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec();
            let meta = entry.metadata()?;
            let record = if meta.is_dir() {
                pending.push(path);
                (b'd', None)
            } else if meta.is_symlink()
                && meta.nlink() == 1
                && meta.uid() == rustix::process::geteuid().as_raw()
            {
                let target = fs::read_link(path)?;
                (b'l', Some(Sha256::digest(target.as_os_str().as_bytes())))
            } else {
                let tag = if private_file(&meta, 0o500) {
                    b'x'
                } else if private_file(&meta, 0o400) {
                    b'f'
                } else {
                    return Err(invalid("unexpected Nix runtime file type or permissions"));
                };
                let mut hash = Sha256::new();
                let len = io::copy(
                    &mut File::open(path)?.take(remaining + 1),
                    &mut super::HashWriter(&mut hash),
                )?;
                if len > remaining {
                    return Err(invalid("Nix runtime too large"));
                }
                remaining -= len;
                (tag, Some(hash.finalize()))
            };
            entries.insert(relative, record);
        }
    }
    let mut digest = Sha256::new();
    for (path, (tag, hash)) in entries {
        digest.update([tag]);
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path);
        if let Some(hash) = hash {
            digest.update(hash);
        }
    }
    Ok(super::hex_encode(&digest.finalize()))
}
