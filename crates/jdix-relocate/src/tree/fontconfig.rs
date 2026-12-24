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
//! cache records, which is 1 for all in a Nix store ([DirectoryTimes]). It reads
//! the fonts again if there is no such cache.

use super::{context::Renames, input_limit, read_file};
use crate::{
    binary,
    paths::{Paths, is_hash_alias},
    unsupported,
};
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

/// The modification times for the directories of a prefix with a cache.
///
/// Fontconfig also keeps caches of its own, by the path it was given and with
/// the time of the directory where that leads. A short name comes from a rank,
/// so it can stand for another object in a later prefix at the same path. If
/// directories that such a path leads to had the time 1 in both, Fontconfig
/// would take its cache of the old fonts as valid.
pub(crate) struct DirectoryTimes {
    /// The names of the objects with the time that the caches record.
    stored: BTreeSet<OsString>,
    now: SystemTime,
}

impl DirectoryTimes {
    /// For the complete copy in `output`.
    pub(crate) fn new(output: &Path, paths: &Paths) -> io::Result<Self> {
        Ok(Self {
            stored: stored(output, paths)?,
            now: SystemTime::now(),
        })
    }

    pub(crate) fn of(&self, name: &OsStr) -> SystemTime {
        match self.stored.contains(name) {
            true => UNIX_EPOCH + STORE_MTIME,
            false => self.now,
        }
    }
}

/// The names of the objects that no path through a short name leads to. Walks
/// only the others, each once.
///
/// A link out of the prefix is followed as it is now. If it leads into the
/// prefix only later, that isn't noticed: what such a path leads to can change
/// without a new prefix, as in a Nix store. One to a path of the system that
/// NixOS links to is not followed and leads nowhere ([resolve]).
fn stored(output: &Path, paths: &Paths) -> io::Result<BTreeSet<OsString>> {
    let names = paths.by_source.values().filter_map(|path| path.file_name());
    let (mut stored, short): (BTreeSet<_>, BTreeSet<_>) = names
        .map(OsStr::to_owned)
        .partition(|name| is_hash_alias(name.as_bytes()));
    let mut reached = Vec::from_iter(short);
    let staged = (paths.by_source.values()).any(|path| path.parent() != Some(output));
    if staged && !reached.is_empty() {
        // The links lead to where the copy will be.
        return Ok(BTreeSet::new());
    }
    while let Some(name) = reached.pop() {
        let mut entries = vec![output.join(name)];
        while let Some(path) = entries.pop() {
            let kind = path.symlink_metadata()?.file_type();
            if kind.is_dir() {
                for entry in path.read_dir()? {
                    entries.push(entry?.path());
                }
            }
            if !kind.is_symlink() {
                continue;
            }
            let target = match resolve(&path) {
                Ok(Some(target)) => target,
                Ok(None) => continue,
                // It leads to no directory, so there is no time either.
                Err(error) if leads_nowhere(&error) => continue,
                Err(_) => return Ok(BTreeSet::new()),
            };
            // The time is that of the directory with the link to a file.
            if !target.is_dir() {
                continue;
            }
            if output.starts_with(&target) {
                return Ok(BTreeSet::new());
            }
            let object = target.strip_prefix(output).ok();
            if let Some(name) = object.and_then(|path| path.iter().next()) {
                reached.extend(stored.take(name));
            }
        }
    }
    Ok(stored)
}

/// Like [Path::canonicalize], but None if a link on the way is one that must
/// never be followed ([jdix_core::is_system_link]).
fn resolve(path: &Path) -> io::Result<Option<PathBuf>> {
    /// As many links as Linux follows.
    const MAX_LINKS: usize = 40;
    let parts = |path: &Path| {
        let parts = path.components().rev();
        Vec::from_iter(parts.map(|part| part.as_os_str().to_owned()))
    };
    let mut real = PathBuf::new();
    let mut rest = parts(path);
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == ".." {
            real.pop();
            continue;
        }
        // The root replaces what is there.
        let next = real.join(part);
        if !next.symlink_metadata()?.is_symlink() {
            real = next;
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(rustix::io::Errno::LOOP.into());
        }
        let target = fs::read_link(&next)?;
        if jdix_core::is_system_link(target.as_os_str().as_bytes()) {
            return Ok(None);
        }
        rest.extend(parts(&target));
    }
    Ok(Some(real))
}

fn leads_nowhere(error: &io::Error) -> bool {
    use rustix::io::Errno;
    let errno = Errno::from_io_error(error);
    matches!(errno, Some(Errno::NOENT | Errno::NOTDIR | Errno::LOOP))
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

    /// For a link `input` to `target` that [link] has no new target for.
    pub(super) fn kept(&mut self, input: &Path, target: &Path) {
        if let Some(name) = cache_name(target) {
            self.kept.push((input.to_owned(), name.to_owned()));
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

#[cfg(test)]
mod tests {
    use super::resolve;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    #[test]
    fn resolves_links_but_never_one_to_the_system() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/file"), "").unwrap();
        for (name, target) in [
            ("up", "../a/./b/.."),
            ("abs", root.join("a/b/").to_str().unwrap()),
            ("chain", "up/../abs"),
            ("root", "/"),
            ("loop", "loop"),
            ("none", "missing/x"),
            ("under", "file/x"),
        ] {
            symlink(target, root.join("a").join(name)).unwrap();
            let link = root.join("a").join(name);
            let kind = |error: std::io::Error| error.raw_os_error();
            assert_eq!(
                resolve(&link).map_err(kind),
                link.canonicalize().map(Some).map_err(kind),
                "{name}"
            );
        }
        // `/dev/null` is there on every system.
        for target in ["/dev/null", "/var/lib/cups", "/etc/zoneinfo/UTC"] {
            let link = root.join("system");
            symlink(target, &link).unwrap();
            symlink("../system", root.join("a/through")).unwrap();
            assert_eq!(resolve(&link).unwrap(), None);
            assert_eq!(resolve(&root.join("a/through")).unwrap(), None);
            fs::remove_file(link).unwrap();
            fs::remove_file(root.join("a/through")).unwrap();
        }
        assert_eq!(resolve(Path::new("/")).unwrap(), Some("/".into()));
    }
}
