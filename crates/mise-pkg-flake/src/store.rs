//! Result links as GC roots, store-path lookups and `jdix store gc`.
//!
//! Each kept prefix `<root>/<id>` holds a marker naming its logical output and
//! realised path. A root record in `<root>/roots` names a link the user owns,
//! such as `result` or a `--profile` generation. Collection keeps every prefix a
//! live link points into and removes the rest.
use crate::realise::{self, MARKER, Marker, Realised};
use crate::{Error, Result};
use rustix::fs::FlockOperation;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Shared locks on the prefixes this process uses, held until it exits.
/// `store gc` deletes only a prefix it can lock exclusively.
static HELD: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Hold a shared lock on prefix `dir` for the rest of this process. This
/// waits while `store gc` deletes it, so check the prefix again after.
pub(crate) fn hold(dir: &Path) -> io::Result<()> {
    let file = File::open(dir)?;
    rustix::fs::flock(&file, FlockOperation::LockShared)?;
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((dir.to_owned(), file));
    Ok(())
}

/// The prefixes this process holds. Before it execs a program, a CLI can
/// pass them to a helper process that calls [hold_prefixes], so they stay
/// held while the program runs. The locks are never handed to the program
/// itself, which could close them.
pub fn held_prefixes() -> Vec<PathBuf> {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(dir, _)| dir.clone())
        .collect()
}

/// Hold shared locks on `dirs` for the rest of this process, as a helper
/// does for a program its parent execs. A prefix that is gone is skipped.
pub fn hold_prefixes(dirs: &[PathBuf]) -> io::Result<()> {
    for dir in dirs {
        match hold(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// The store-wide lock: shared while a prefix is created, exclusive while
/// `store gc` picks what to delete.
pub(crate) fn store_lock(root: &Path, operation: FlockOperation) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("gc.lock"))?;
    rustix::fs::flock(&file, operation)?;
    Ok(file)
}

fn roots_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("roots");
    crate::fs::private_dir(&dir)?;
    Ok(dir)
}

/// Point `link` at `target`, replacing an existing symlink, and record it as
/// a root. Anything other than a symlink at `link` is left alone.
pub fn link_root(root: &Path, link: &Path, target: &Path) -> Result<()> {
    match link.symlink_metadata() {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(Error::msg(format!(
                "cannot create symlink '{}': a file is in the way",
                link.display()
            )));
        }
        _ => {}
    }
    let parent = match link.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    };
    // Create beside the link, then rename over it, so the link is never missing.
    let temp = parent.join(format!(
        ".{}.jdix-tmp-{}",
        link.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = fs::remove_file(&temp);
    symlink(target, &temp)?;
    fs::rename(&temp, link).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })?;
    register(root, link)
}

/// Record `link` as a root. The record is a symlink to the absolute link path.
pub fn register(root: &Path, link: &Path) -> Result<()> {
    let absolute = std::path::absolute(link)?;
    let dir = roots_dir(root)?;
    let name = hex::encode(Sha256::digest(absolute.as_os_str().as_bytes()));
    let record = dir.join(&name);
    if fs::read_link(&record).is_ok_and(|t| t == absolute) {
        return Ok(());
    }
    let temp = dir.join(format!("{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    symlink(&absolute, &temp)?;
    fs::rename(&temp, &record)?;
    Ok(())
}

/// Kept prefixes and their markers.
fn prefixes(root: &Path) -> Result<Vec<(PathBuf, Option<Marker>)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Prefix ids are short; everything else under the root has a longer name.
        if name.len() > 4 || !entry.file_type()?.is_dir() {
            continue;
        }
        let marker = fs::read(entry.path().join(MARKER))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        found.push((entry.path(), marker));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// The logical path of a realised output that `text` names, so jdix's own
/// printed paths work as installables. A symlink such as `result` counts.
pub fn logical_for(root: &Path, text: &str) -> Option<String> {
    let path = Path::new(text);
    if !path.is_absolute() && !text.starts_with('.') {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    let root = fs::canonicalize(root).ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    prefixes(&root).ok()?.into_iter().find_map(|(_, marker)| {
        let marker = marker?;
        let realised = fs::canonicalize(&marker.path).ok()?;
        (realised == path).then_some(marker.logical)
    })
}

/// Find a realised output by its logical path.
pub fn find_realised(root: &Path, logical: &str) -> Result<Option<Realised>> {
    for (dir, marker) in prefixes(root)? {
        if let Some(marker) = marker
            && marker.logical == logical
            && marker.path.starts_with(&dir)
            && hold(&dir).is_ok()
            && marker.path.symlink_metadata().is_ok()
        {
            return Ok(Some(Realised { path: marker.path }));
        }
    }
    Ok(None)
}

/// Every realised output a live root points into, by prefix directory.
fn live_prefixes(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = roots_dir(root)?;
    let mut live = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let record = entry?.path();
        let Ok(link) = fs::read_link(&record) else {
            continue;
        };
        // A missing link, or one that no longer points here, is no longer a root.
        let target = fs::read_link(&link)
            .ok()
            .and_then(|t| resolve_profile(&link, t))
            .filter(|t| t.starts_with(root));
        match target {
            Some(target) => {
                if let Ok(rel) = target.strip_prefix(root)
                    && let Some(first) = rel.components().next()
                {
                    live.push(root.join(first));
                }
            }
            None => {
                let _ = fs::remove_file(&record);
            }
        }
    }
    Ok(live)
}

// A profile link points at a generation link beside it; follow that hop.
fn resolve_profile(link: &Path, target: PathBuf) -> Option<PathBuf> {
    let target = if target.is_relative() {
        link.parent()?.join(target)
    } else {
        target
    };
    match fs::read_link(&target) {
        Ok(next) if next.is_absolute() => Some(next),
        _ => Some(target),
    }
}

fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| tree_size(&e.path())).sum::<u64>())
        .unwrap_or(0)
}

/// Sizes as upstream's `-h` format prints them: `273.0 KiB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A kept prefix no live root points into, locked so that nothing starts
/// using it until it is deleted or dropped.
#[derive(Debug)]
pub struct Garbage {
    pub dir: PathBuf,
    /// The logical store path it held, if its marker is readable.
    pub logical: Option<String>,
    _lock: File,
}

/// Every prefix no live root points into and no process uses, in order.
/// A prefix still being written, or that a running program uses, is
/// skipped.
pub fn garbage(root: &Path) -> Result<Vec<Garbage>> {
    // No prefix is created while this one looks.
    let _store = store_lock(root, FlockOperation::LockExclusive)?;
    let live = live_prefixes(root)?;
    let mut garbage = Vec::new();
    for (dir, marker) in prefixes(root)? {
        if live.contains(&dir) {
            continue;
        }
        let lock = File::open(&dir)?;
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => continue,
            Err(err) => return Err(io::Error::from(err).into()),
        }
        garbage.push(Garbage {
            dir,
            logical: marker.map(|m| m.logical),
            _lock: lock,
        });
    }
    Ok(garbage)
}

/// Delete one prefix and return the bytes it held. Already gone is 0.
pub fn delete(garbage: &Garbage) -> Result<u64> {
    let size = tree_size(&garbage.dir);
    match realise::remove_tree(&garbage.dir) {
        Ok(()) => Ok(size),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human(279_592), "273.0 KiB");
        assert_eq!(human(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(human(0), "0.0 KiB");
    }

    #[test]
    fn links_are_roots_until_removed() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let prefix = root.join("ab");
        fs::create_dir_all(prefix.join("r/x")).unwrap();
        let work = tempfile::tempdir().unwrap();
        let link = work.path().join("result");
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(live_prefixes(&root).unwrap(), vec![prefix.clone()]);
        // Replacing the link keeps one record.
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(fs::read_dir(root.join("roots")).unwrap().count(), 1);
        fs::remove_file(&link).unwrap();
        assert!(live_prefixes(&root).unwrap().is_empty());
        assert_eq!(fs::read_dir(root.join("roots")).unwrap().count(), 0);
    }
}
