use super::invalid;
use jdix_relocate::{AddedLink, CopiedNames};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{File, FileType, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn entries(dir: &Path) -> io::Result<BTreeMap<OsString, FileType>> {
    dir.read_dir()?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name(), entry.file_type()?))
        })
        .collect()
}

fn changed(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "destination changed names or file types in {}",
            dir.display()
        ),
    )
}

// The relocation digest covers the exact input filename bytes. A lookup by
// name can succeed even when the destination normalized those bytes on write.
// Enumerate both directories and never descend through links.
//
// The names have to be exactly those that relocation gives the copy.
pub(super) fn verify_names(
    source: &Path,
    staged: &Path,
    copied: &CopiedNames,
    store_path: &str,
) -> io::Result<()> {
    let kind = source.symlink_metadata()?.file_type();
    if kind != staged.symlink_metadata()?.file_type() {
        return Err(invalid("relocated object changed type"));
    }
    match kind.is_dir() {
        true => verify_directory(source, staged, 0, copied, store_path),
        false => Ok(()),
    }
}

fn verify_directory(
    source: &Path,
    staged: &Path,
    depth: usize,
    copied: &CopiedNames,
    store_path: &str,
) -> io::Result<()> {
    let changed = || changed(source);
    let changes = copied.changes(source, depth, store_path)?;
    let mut there = entries(staged)?;
    if let Some(link) = &changes.added {
        verify_added(staged, link)?
            .then_some(())
            .ok_or_else(changed)?;
        let first = link.parts.first().ok_or_else(changed)?;
        there.remove(first).ok_or_else(changed)?;
    }
    for (name, kind) in entries(source)? {
        let new = match changes.renamed.get(&name) {
            Some(None) => continue,
            Some(Some(new)) => new,
            None => &name,
        };
        if there.remove(new) != Some(kind) {
            return Err(changed());
        }
        if kind.is_dir() {
            verify_directory(
                &source.join(&name),
                &staged.join(new),
                depth + 1,
                copied,
                store_path,
            )?;
        }
    }
    match there.is_empty() {
        true => Ok(()),
        false => Err(changed()),
    }
}

// Whether `link` is below `staged`, and the new directories have nothing but the way to it.
fn verify_added(staged: &Path, link: &AddedLink) -> io::Result<bool> {
    let Some((last, directories)) = link.parts.split_last() else {
        return Ok(false);
    };
    let mut path = staged.to_owned();
    for (at, name) in directories.iter().enumerate() {
        let there = entries(&path)?;
        if !there.get(name).is_some_and(FileType::is_dir) || at > 0 && there.len() != 1 {
            return Ok(false);
        }
        path.push(name);
    }
    let there = entries(&path)?;
    if !there.get(last).is_some_and(FileType::is_symlink)
        || !directories.is_empty() && there.len() != 1
    {
        return Ok(false);
    }
    Ok(path.join(last).read_link()?.as_os_str() == link.target.as_os_str())
}

pub(super) fn same_dir(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

// Check both trees before handing any cache data to the store. In addition
// to symlinks, reject aliases of a reserved directory through a bind mount.
pub(super) fn validate_paths(store: &Path, prefix: &Path) -> io::Result<File> {
    validate_with(store, prefix, false)
}

// [validate_paths] for a prefix that has a package, which must not be empty.
pub(super) fn validate_installed(store: &Path, prefix: &Path) -> io::Result<File> {
    validate_with(store, prefix, true)
}

fn validate_with(store: &Path, prefix: &Path, installed: bool) -> io::Result<File> {
    if prefix.iter().chain(store.iter()).any(|component| {
        let name = component.as_encoded_bytes();
        name.starts_with(b"@") || name.to_ascii_lowercase().starts_with(b".mise-pkg-install-")
    }) {
        return Err(invalid("installation paths use a reserved staging name"));
    }
    if !prefix.is_absolute()
        || !store.is_absolute()
        || prefix.starts_with("/nix")
        || store.starts_with("/nix")
        || prefix.starts_with(store)
        || store.starts_with(prefix)
        || prefix.canonicalize()?.as_os_str() != prefix.as_os_str()
    {
        return Err(invalid("expected disjoint canonical paths outside /nix"));
    }
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("missing installation parent"))?
        .symlink_metadata()?;
    // A sticky shared directory protects existing entries, but cannot reserve
    // a recovery filename against another user's preemptive creation.
    if parent.uid() != rustix::process::geteuid().as_raw() || parent.mode() & 0o022 != 0 {
        return Err(invalid("expected a user-controlled installation parent"));
    }
    let reserved = prefix.symlink_metadata()?;
    check_private(&reserved)?;
    match (prefix.read_dir()?.next().transpose()?, installed) {
        (Some(_), false) => return Err(invalid("expected an empty installation prefix")),
        (None, true) => return Err(invalid("expected an installed package")),
        _ => {}
    }
    let existing = match store.symlink_metadata() {
        Ok(meta) => {
            if store.canonicalize()?.as_os_str() != store.as_os_str() || same_dir(&meta, &reserved)
            {
                return Err(invalid("expected an independent canonical store"));
            }
            check_private(&meta)?;
            Some(meta)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (store.parent(), store.file_name()) else {
                return Err(invalid("missing store parent or name"));
            };
            if parent.canonicalize()?.join(name).as_os_str() != store.as_os_str() {
                return Err(invalid("expected a canonical store parent"));
            }
            None
        }
        Err(e) => return Err(e),
    };
    check_parents(store, Some(&reserved))?;
    check_parents(prefix, existing.as_ref())?;
    File::open(prefix)
}

pub(super) fn check_private(meta: &Metadata) -> io::Result<()> {
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o777 != 0o700
    {
        return Err(invalid("expected a private user-owned 0700 directory"));
    }
    Ok(())
}

pub(super) fn check_parents(path: &Path, other: Option<&Metadata>) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    for parent in path.ancestors().skip(1) {
        let meta = parent.symlink_metadata()?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
            || other.is_some_and(|dir| same_dir(dir, &meta))
        {
            return Err(invalid("expected trusted, disjoint installation parents"));
        }
    }
    Ok(())
}
