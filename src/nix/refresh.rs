//! Relocate an installed package again and replace it only if it comes out differently.

use super::paths::validate_installed;
use super::stage::{Stage, recover_exchange, recover_stage};
use super::{Copying, Object, Report, closure, copy_leased, verify_copy};
use jdix_core::FileLock;
use jdix_relocate::CopiedNames;
use jdix_store::{Client, Error, VerifiedGroup};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[cfg(test)]
mod tests;

/// What [refresh] did. The report describes the package that is at the prefix now.
#[derive(Debug)]
pub enum Refreshed {
    /// This version makes the same package. Nothing in the installed one was changed.
    Same(Report),
    /// The package came out differently and has replaced the installed one.
    Replaced(Report),
}

/// Why [refresh] left the installed package as it was.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RefreshError {
    /// The store no longer has this object of the closure. Installing the package again
    /// gets it.
    #[error("the original of {store_path} is missing")]
    MissingOriginal { store_path: String },
    /// The narinfos have none with this cache key, which the closure needs.
    #[error("the signed metadata {key} is missing")]
    MissingNarinfo { key: String },
    /// A signature, signed metadata or the hash of an original is wrong, or an original
    /// could not be read.
    #[error(transparent)]
    Original(Error),
    /// This package can't be refreshed in place, now or on this file system.
    #[error("cannot refresh a private Nix closure in place: {0}")]
    Unsupported(io::Error),
    #[error("cannot refresh a private Nix closure: {0}")]
    Local(io::Error),
}

impl From<io::Error> for RefreshError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::Unsupported => Self::Unsupported(error),
            _ => Self::Local(error),
        }
    }
}

/// Relocate the package that [install](super::install) put at `prefix` again, from the
/// originals in `store`, and replace it only if that gives something else. Use it after an
/// update of jdix with another [Report::transform_version], which can correct a package
/// that an earlier version relocated. The path of the package stays the same.
///
/// `root`, `store` and `prefix` are those of the installation, with the same requirements,
/// except that `prefix` has the package. `narinfos` has the text of the signed narinfo of
/// each object in the closure, by its cache key ([narinfo_path](crate::narinfo_path)).
/// Others in it are ignored. There is no network access: signatures, metadata and the hash
/// of every original are verified as for an installation, from what is there. The one
/// difference is that an original is never mended or downloaded.
///
/// The copy is made beside the installed one and compared by names, types, modes, link
/// targets and bytes, not by times. So a package that was changed after its installation is
/// replaced too, unless the change was made through a hard link to an original, which then
/// has the wrong hash.
///
/// The two directories are swapped with one system call, and then the old one is removed.
/// So `prefix` always has one of the two, whole, also if this process is killed. A later
/// call removes what that leaves behind, whether or not the package is the same by then.
/// On any error the installed package is as it was. Programs that run from it go on, and
/// what they open by path from then on is that of the new one. A program that keeps
/// a directory of the old one open, or works in it, no longer finds files there.
///
/// [RefreshError::Unsupported] says that this can't be done in place: the file system can't
/// swap directories, relocation refuses the package now, or the folder of a package of the
/// closure, directly in `prefix`, would get another name or go away. Programs that were
/// compiled against the package have those paths. Names further down, such as those of
/// ConTeXt's cache folders, are a difference like any other and get corrected. Every
/// package that jdix before 1.5 (transform version 26) relocated has other names. Install
/// such a package anew.
///
/// Needs the space of a second copy meanwhile, where files can't be shared. Hold exclusive
/// access to `prefix` against other installations and removals, and don't call this while
/// something else that writes to the package runs.
pub fn refresh(
    client: &Client,
    root: &str,
    store: &Path,
    prefix: &Path,
    narinfos: &BTreeMap<String, String>,
) -> Result<Refreshed, RefreshError> {
    let current = validate_installed(store, prefix)?;
    let objects = client
        .resolve(root, |key| {
            let text = narinfos.get(key).ok_or(io::ErrorKind::NotFound)?;
            Ok(text.as_bytes())
        })
        .map_err(|error| match error {
            Error::Fetch { key, .. } => RefreshError::MissingNarinfo { key },
            error => RefreshError::Original(error),
        })?;
    // Released even if a process that is starting has a duplicate of it.
    let current = FileLock::try_exclusive(current)?;
    recover_exchange(current.file(), prefix)?;
    let marker = recover_stage(current.file(), prefix, store)?;
    check_folders(prefix, &objects)?;
    // Holds off collection and repair until the end.
    let _originals = verify_originals(client, store, &objects, narinfos)?;

    let stage = Stage::create(prefix, marker)?;
    let tree = stage.tree.clone();
    let refreshed = copy_leased(store, &tree, prefix, &objects, Copying::Beside, |report| {
        verify_copy(store, prefix, current.file(), &stage, &report)?;
        if same_directory(&stage.tree, prefix)? {
            // Dropping the stage removes it.
            return Ok(Refreshed::Same(report));
        }
        stage.exchange(prefix, current.file())?;
        Ok(Refreshed::Replaced(report))
    })?;
    Ok(refreshed)
}

/// Refuse if something directly in `prefix`, where each package of the closure has a folder,
/// would get another name or go away, as programs can have its path.
fn check_folders(prefix: &Path, objects: &[Object]) -> io::Result<()> {
    let unsupported = |reason: String| Err(io::Error::new(io::ErrorKind::Unsupported, reason));
    let copied = CopiedNames::new(prefix, &closure(objects))?;
    let names: BTreeSet<_> = copied.objects().filter_map(Path::file_name).collect();
    for entry in prefix.read_dir()? {
        let name = entry?.file_name();
        if !names.contains(name.as_os_str()) {
            return unsupported(format!(
                "this version gives no folder of the package the name {}",
                name.display()
            ));
        }
    }
    let root = &objects[0].store_path;
    match copied.object(root).map(Path::symlink_metadata) {
        Some(Ok(_)) => Ok(()),
        _ => unsupported(format!("{root} is not installed there")),
    }
}

fn verify_originals(
    client: &Client,
    store: &Path,
    objects: &[Object],
    narinfos: &BTreeMap<String, String>,
) -> Result<VerifiedGroup, RefreshError> {
    // Those of the closure only. A saved set can be that of several packages.
    let infos = objects
        .iter()
        .filter_map(|object| {
            let key = crate::narinfo_path(&object.store_path)?;
            let text = narinfos.get(&key)?.clone();
            Some((key, text))
        })
        .collect();
    client
        .replay_group(&[&objects[0].store_path], store, infos)
        .map_err(|error| {
            let missing = objects.iter().find(|object| {
                let name = object.store_path.trim_start_matches("/nix/store/");
                let there = store.join(name).symlink_metadata();
                there.is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            });
            match missing {
                Some(object) => RefreshError::MissingOriginal {
                    store_path: object.store_path.clone(),
                },
                None => RefreshError::Original(error),
            }
        })
}

/// Whether two trees have the same names, types, modes, link targets and bytes.
fn same(new: &Path, old: &Path) -> io::Result<bool> {
    let (a, b) = (new.symlink_metadata()?, old.symlink_metadata()?);
    if a.file_type() != b.file_type() {
        return Ok(false);
    }
    if a.is_symlink() {
        return Ok(new.read_link()?.as_os_str() == old.read_link()?.as_os_str());
    }
    // First, so that what follows can read them: the new ones can be read.
    if a.mode() != b.mode() {
        return Ok(false);
    }
    if a.is_dir() {
        return same_directory(new, old);
    }
    // Hard links to the same original.
    if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
        return Ok(true);
    }
    Ok(a.is_file() && a.len() == b.len() && same_bytes(new, old)?)
}

fn same_directory(new: &Path, old: &Path) -> io::Result<bool> {
    let names = |dir: &Path| -> io::Result<BTreeSet<OsString>> {
        dir.read_dir()?.map(|e| Ok(e?.file_name())).collect()
    };
    let there = names(new)?;
    if there != names(old)? {
        return Ok(false);
    }
    for name in there {
        if !same(&new.join(&name), &old.join(&name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_bytes(new: &Path, old: &Path) -> io::Result<bool> {
    let open = |path: &Path| {
        let flags = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
        File::options().read(true).custom_flags(flags).open(path)
    };
    let (mut new, mut old) = (open(new)?, open(old)?);
    const PART: usize = 256 << 10;
    let (mut a, mut b) = (Vec::with_capacity(PART), Vec::with_capacity(PART));
    loop {
        for (file, part) in [(&mut new, &mut a), (&mut old, &mut b)] {
            part.clear();
            file.take(PART as u64).read_to_end(part)?;
        }
        if a != b {
            return Ok(false);
        }
        if a.is_empty() {
            return Ok(true);
        }
    }
}
