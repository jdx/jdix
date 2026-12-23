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
//! cache records, which is 1 for all in a Nix store ([super::seal]). It reads
//! the fonts again if there is no such cache.

use super::{context::Renames, input_limit, read_file};
use crate::{binary, paths::Paths, unsupported};
use md5::{Digest as _, Md5};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Every entry of a Nix store has this modification time, since 1970.
pub(super) const STORE_MTIME: Duration = Duration::from_secs(1);

const MD5_LEN: usize = 32;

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

/// The new target of the link `input` to `target`, if that is the name of a
/// cache next to it that changes. Refuses any other link to such a name,
/// because it can lead through other links and objects. Fontconfig links to
/// the cache itself, never to another link.
pub(super) fn link(input: &Path, target: &Path, paths: &Paths) -> io::Result<Option<PathBuf>> {
    let Some(name) = target.file_name().filter(|name| is_cache_name(name)) else {
        return Ok(None);
    };
    if paths.renames_store() {
        return Ok(None);
    }
    if target.as_os_str() != name {
        return Err(unsupported("symlink to a Fontconfig cache elsewhere"));
    }
    let cache = input.with_file_name(name);
    if cache.is_symlink() {
        return Err(unsupported("symlink to a link to a Fontconfig cache"));
    }
    let Some(new) = renamed(&cache, paths)? else {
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
