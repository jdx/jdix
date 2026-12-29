//! The names of Fontconfig's caches, which nixpkgs' `makeFontsCache` writes
//! for the fonts of a NixOS system:
//!
//! `<MD5 of the directory's path>-<architecture>.cache-<version>`
//!
//! Fontconfig looks for a cache by that name alone, so a relocated one needs
//! the name for the relocated directory. Since 2.18.3 it also writes links
//! with the names of older versions to the cache next to them.
//!
//! It takes a cache only if the directory has the modification time that the
//! cache records, which is 1 for all in a Nix store ([directory_time]). It reads
//! the fonts again if there is no such cache.

use super::{context::Renames, input_limit, read_file};
use crate::{binary, paths::Paths, unsupported};
use md5::{Digest as _, Md5};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Every entry of a Nix store has this modification time, since 1970.
const STORE_MTIME: Duration = Duration::from_secs(1);

const MD5_LEN: usize = 32;

/// The modification time for the directories of a prefix with a cache.
///
/// Fontconfig also keeps caches of its own, by the path it was given and with
/// the time of the directory where that leads. A local name that is not from a
/// digest can stand for another object in a later prefix at the same path. If
/// both directories had the time 1, Fontconfig would take its cache of the old
/// fonts as valid. So they only have it with names from digests.
pub(crate) fn directory_time(paths: &Paths) -> SystemTime {
    match paths.hashed() {
        true => UNIX_EPOCH + STORE_MTIME,
        false => SystemTime::now(),
    }
}

/// The entries of `names` in the directory `input` to rename.
pub(super) fn renames(input: &Path, names: &[OsString], paths: &Paths) -> io::Result<Renames> {
    let mut renames = Renames::new();
    if paths.renames_store() {
        return Ok(renames);
    }
    for name in names.iter().filter(|name| is_cache_name(name)) {
        let path = input.join(name);
        let new = match path.symlink_metadata()?.is_symlink() {
            false => renamed(&path, paths)?,
            true => link(&path, &fs::read_link(&path)?, paths)?
                .map(|new| with_hash(name, hash(new.as_os_str()))),
        };
        if let Some(new) = new {
            renames.insert(name.clone(), Some(new));
        }
    }
    Ok(renames)
}

/// What [link] can't tell before every object is copied. A link can lead to a
/// cache through other links and objects, so the names decide.
#[derive(Default)]
pub(crate) struct Links {
    /// The old names of the caches, and of links to them, that got a new one.
    renamed: BTreeSet<OsString>,
    /// Links that keep a target with the name of a cache, with that name.
    kept: Vec<(PathBuf, OsString)>,
}

impl Links {
    /// Whether a cache got a new name.
    pub(crate) fn has_caches(&self) -> bool {
        !self.renamed.is_empty()
    }

    pub(super) fn renamed(&mut self, renames: &Renames) {
        self.renamed.extend(renames.keys().cloned());
    }

    /// Add those of another object.
    #[cfg(target_os = "macos")]
    pub(crate) fn append(&mut self, mut other: Self) {
        self.renamed.append(&mut other.renamed);
        self.kept.append(&mut other.kept);
    }

    /// For a link `input` to `target` that [link] has no new target for.
    pub(super) fn kept(&mut self, input: &Path, target: &Path) {
        if let Some(name) = cache_name(target) {
            self.kept.push((input.to_owned(), name.to_owned()));
        }
    }

    /// [Self::check] for a copy of some objects of a closure only, which can't
    /// tell the caches of the others that got a new name. None does if only the store
    /// directory changes: see [renames].
    pub(crate) fn check_alone(&self, paths: &Paths) -> io::Result<()> {
        match self.kept.first() {
            Some((input, _)) if !paths.renames_store() => Err(unsupported(format!(
                "{}: symlink that can lead to a Fontconfig cache of another object",
                input.display()
            ))),
            _ => Ok(()),
        }
    }

    /// Refuses a link that keeps the old name of a cache. Fontconfig only
    /// links to the cache itself, next to the link.
    pub(crate) fn check(&self) -> io::Result<()> {
        let mut kept = self.kept.iter();
        match kept.find(|(_, name)| self.renamed.contains(name)) {
            Some((input, _)) => Err(unsupported(format!(
                "{}: symlink to a Fontconfig cache that is not next to it, or to another link",
                input.display()
            ))),
            None => Ok(()),
        }
    }
}

/// The name of a cache, going by the name alone, that `target` ends with.
pub(super) fn cache_name(target: &Path) -> Option<&OsStr> {
    target.file_name().filter(|name| is_cache_name(name))
}

/// The new target of the link `input` to `target`, if that is the name of a
/// cache next to it that changes. [Links] refuses any other link to a cache.
pub(super) fn link(input: &Path, target: &Path, paths: &Paths) -> io::Result<Option<PathBuf>> {
    let Some(name) = cache_name(target) else {
        return Ok(None);
    };
    if paths.renames_store() || target.as_os_str() != name {
        return Ok(None);
    }
    let Some(new) = renamed(&input.with_file_name(name), paths)? else {
        return Ok(None);
    };
    let own = input.file_name().filter(|name| is_cache_name(name));
    if own.is_some_and(|own| hash(own) != hash(name)) {
        return Err(unsupported("Fontconfig cache of another directory"));
    }
    Ok(Some(new.into()))
}

/// The new name of the cache at `path`, or None if it keeps its name.
fn renamed(path: &Path, paths: &Paths) -> io::Result<Option<OsString>> {
    let meta = match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => meta?,
    };
    if !meta.is_file() || meta.len() > input_limit() {
        return Ok(None);
    }
    let bytes = read_file(path, input_limit())?;
    // Any other file is refused if it has a reference.
    let Some(directory) = binary::fontconfig::directory(&bytes) else {
        return Ok(None);
    };
    let name = path.file_name().unwrap_or_default();
    // Fontconfig can add a salt from its configuration to the path.
    if hash(name) != md5(directory).as_bytes() {
        return Err(unsupported("Fontconfig cache of another directory"));
    }
    let mut directory = directory.to_vec();
    paths.rewrite(&mut directory)?;
    Ok(Some(with_hash(name, md5(&directory).as_bytes())))
}

fn hash(name: &OsStr) -> &[u8] {
    &name.as_bytes()[..MD5_LEN]
}

fn with_hash(name: &OsStr, hash: &[u8]) -> OsString {
    OsString::from_vec([hash, &name.as_bytes()[MD5_LEN..]].concat())
}

fn md5(path: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Md5::digest(path))
}

fn is_cache_name(name: &OsStr) -> bool {
    let Some((hash, rest)) = name.to_str().and_then(|name| name.split_once('-')) else {
        return false;
    };
    let digits = |digits: &str| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    hash.len() == MD5_LEN
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && rest
            .rsplit_once(".cache-")
            .is_some_and(|(_, version)| digits(version))
}
