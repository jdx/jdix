//! The compiled files of Racket, which nixpkgs' `racket` and `racket-minimal`
//! keep apart from their sources:
//!
//! `lib/racket/compiled/nix/store/<object>/share/racket/collects/racket/compiled/base_rkt.zo`
//!
//! Racket's Reference has this under "current-compiled-file-roots": below such a
//! root, the full path of the source is repeated. `etc/racket/config.rktd` names the
//! root, and relocation rewrites that. The sources are at a new path then, so
//! Racket finds nothing in the folder and compiles every module it needs in memory, at
//! every start. A link at the new path below the root leads to the old one.
//!
//! Racket also skips a compiled file that is older than its source, unless told
//! otherwise. All files of a Nix store have the same time, so those of the copy
//! need that too ([set_times]). Which ones relocation copies, writes and clones, and in
//! which order, depends on the host.

use super::{Copied, CopyState, DirectoryDigest, Existing, link_digest};
use crate::paths::Paths;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

/// The root of the compiled files in an object.
const ROOT: &str = "lib/racket/compiled";

/// The modification time of everything in a Nix store, in seconds.
const STORE_MTIME: i64 = 1;

/// A link that relocation adds to a copy, which the original doesn't have.
#[derive(Debug)]
#[non_exhaustive]
pub struct AddedLink {
    /// The directory of the original that the copy has with one more entry, relative to
    /// the object.
    pub directory: PathBuf,
    /// The names from that directory to the link. All but the last are new directories
    /// with only the next name in them.
    pub parts: Vec<OsString>,
    /// The text of the link.
    pub target: PathBuf,
}

/// The link to add to the copy of the directory `input`, which is `depth` levels below
/// the object `source`. None for any other directory.
///
/// Renaming the store keeps every name, so a build finds what it would in the
/// original store only if that is what it asks for.
pub(super) fn link(input: &Path, depth: usize, paths: &Paths, source: &str) -> Option<AddedLink> {
    if depth != Path::new(ROOT).components().count() || !input.ends_with(ROOT) {
        return None;
    }
    let object = input
        .ancestors()
        .nth(Path::new(ROOT).components().count())?;
    if paths.renames_store() {
        return None;
    }
    added(object, source, paths.by_source.get(source)?)
}

/// The link that the copy `local` of the object `source` gets, whose original is the tree
/// `object`. Not for a copy that only renames the store.
pub(crate) fn added(object: &Path, source: &str, local: &Path) -> Option<AddedLink> {
    if !compiled(object, source) {
        return None;
    }
    // The path of the copied object, without the first `/`.
    let parts: Vec<_> = (local.components())
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            _ => None,
        })
        .collect();
    // A home directory below `/nix`, or a name that is the same on a file system
    // that ignores case. Racket still works without the link.
    let first = parts.first()?;
    let mut entries = object.join(ROOT).read_dir().ok()?;
    if entries.any(|entry| entry.is_ok_and(|e| e.file_name().eq_ignore_ascii_case(first))) {
        return None;
    }
    let up: PathBuf = vec![".."; parts.len() - 1].into_iter().collect();
    Some(AddedLink {
        directory: ROOT.into(),
        target: up.join(&source[1..]),
        parts,
    })
}

/// Whether the tree `object` has compiled files for the object `source`, all in
/// directories of its own.
///
/// A link on the way could lead to another object. Whether that is found depends on where
/// the inputs are, and a copy has to be the same for all of those places.
fn compiled(object: &Path, source: &str) -> bool {
    let mut path = object.to_owned();
    let below = Path::new(ROOT).join(&source[1..]);
    below.components().all(|part| {
        path.push(part);
        path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
    })
}

impl AddedLink {
    /// The entry that the root gets.
    pub(super) fn name(&self) -> &OsString {
        &self.parts[0]
    }

    /// Make the entry in the copied root `output`, or compare it with an existing one.
    pub(super) fn copy(&self, output: &Path, state: &mut CopyState) -> io::Result<Copied> {
        if let Some(existing) = &state.existing {
            let compared = self.compare(output, existing);
            state.compared(compared)?;
        } else {
            let mut path = output.to_owned();
            let (last, directories) = self.parts.split_last().expect("an object has a name");
            for name in directories {
                path.push(name);
                fs::create_dir(&path)?;
                // Creation modes are filtered through the caller's umask.
                fs::set_permissions(&path, Permissions::from_mode(0o700))?;
                state.created();
            }
            symlink(&self.target, path.join(last))?;
            state.created();
        }
        let mut digest = link_digest(&self.target);
        for name in self.parts[1..].iter().rev() {
            let mut directory = DirectoryDigest::new();
            directory.add(name, digest);
            digest = directory.finish();
        }
        Ok(Copied::Ready(digest))
    }

    fn compare(&self, output: &Path, existing: &Existing) -> io::Result<()> {
        let mut path = output.join(self.name());
        for name in &self.parts[1..] {
            existing.directory(&path)?;
            super::existing::names(&path, [name.as_os_str()].into_iter())?;
            path.push(name);
        }
        existing.link(&path, &self.target)
    }
}

/// Give everything in the copy `object` of `source` the time of the store, if that has
/// compiled files of Racket.
///
/// Files of other packages keep the times that the copy gave them. Programs keep caches of
/// their own by path and time, and a local name that is not from a digest can stand
/// for another object later.
pub(crate) fn set_times(object: &Path, source: &str) -> io::Result<()> {
    match compiled(object, source) {
        true => set_store_times(object),
        false => Ok(()),
    }
}

fn set_store_times(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        for entry in path.read_dir()? {
            set_store_times(&entry?.path())?;
        }
    }
    // A clone of a store file has the time already. So does a hard link to one, whose
    // inode is the store's.
    let stored = meta.mtime() == STORE_MTIME && meta.mtime_nsec() == 0;
    if stored || !meta.is_dir() && meta.nlink() != 1 {
        return Ok(());
    }
    let time = |tv_sec, tv_nsec| Timespec { tv_sec, tv_nsec };
    let times = Timestamps {
        last_access: time(0, UTIME_OMIT),
        last_modification: time(STORE_MTIME, 0),
    };
    Ok(utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?)
}
