use super::invalid;
use jdix_relocate::AddedLink;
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
// `added` is the only difference that relocation makes, and it has to be there.
pub(super) fn verify_names(
    source: &Path,
    staged: &Path,
    added: Option<&AddedLink>,
) -> io::Result<()> {
    let kind = source.symlink_metadata()?.file_type();
    if kind != staged.symlink_metadata()?.file_type() {
        return Err(invalid("relocated object changed type"));
    }
    if !kind.is_dir() {
        return match added {
            Some(_) => Err(changed(source)),
            None => Ok(()),
        };
    }
    verify_directory(source, staged, Path::new(""), added)?;
    match added {
        Some(link) => verify_added(source, staged, link),
        None => Ok(()),
    }
}

fn verify_directory(
    source: &Path,
    staged: &Path,
    below: &Path,
    added: Option<&AddedLink>,
) -> io::Result<()> {
    let dir = source.join(below);
    let names = entries(&dir)?;
    let mut there = entries(&staged.join(below))?;
    if let Some(link) = added.filter(|link| link.directory == below) {
        // `verify_added` checks what it is.
        let first = link.parts.first().ok_or_else(|| changed(&dir))?;
        if names.contains_key(first) || there.remove(first).is_none() {
            return Err(changed(&dir));
        }
    }
    if names != there {
        return Err(changed(&dir));
    }
    for (name, kind) in names {
        if kind.is_dir() {
            verify_directory(source, staged, &below.join(name), added)?;
        }
    }
    Ok(())
}

// The new directories have nothing but the way to the link.
fn verify_added(source: &Path, staged: &Path, link: &AddedLink) -> io::Result<()> {
    let changed = || changed(&source.join(&link.directory));
    let (last, directories) = link.parts.split_last().ok_or_else(changed)?;
    let mut path = staged.join(&link.directory);
    for (at, name) in link.parts.iter().enumerate() {
        let there = entries(&path)?;
        let kind = there.get(name).ok_or_else(changed)?;
        let expected = match at < directories.len() {
            true => kind.is_dir(),
            false => kind.is_symlink(),
        };
        if !expected || at > 0 && there.len() != 1 {
            return Err(changed());
        }
        if at < directories.len() {
            path.push(name);
        }
    }
    match path.join(last).read_link()?.as_os_str() == link.target.as_os_str() {
        true => Ok(()),
        false => Err(changed()),
    }
}

pub(super) fn same_dir(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

// Check both trees before handing any cache data to the store. In addition
// to symlinks, reject aliases of a reserved directory through a bind mount.
pub(super) fn validate_paths(store: &Path, prefix: &Path) -> io::Result<File> {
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
    if prefix.read_dir()?.next().transpose()?.is_some() {
        return Err(invalid("expected an empty installation prefix"));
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
