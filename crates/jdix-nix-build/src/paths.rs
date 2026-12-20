use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Check every referenced object, including symlinks in intermediate
/// directories. Checking the final canonical path alone would accept an
/// external alias pointing back into the store. Ancestors of roots must be
/// canonical real directories, as checked during planning.
pub(super) fn resolve(path: &Path, roots: &[PathBuf]) -> io::Result<PathBuf> {
    let mut candidate = path.to_owned();
    'walk: for _ in 0..=40 {
        let mut current = PathBuf::new();
        let mut components = candidate.components();
        while let Some(part) = components.next() {
            if part == Component::ParentDir {
                if !current.pop() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                continue;
            }
            current.push(part);
            if !roots.iter().any(|root| current.starts_with(root)) {
                if roots.iter().any(|root| root.starts_with(&current)) {
                    continue;
                }
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if current.symlink_metadata()?.is_symlink() {
                let target = fs::read_link(&current)?;
                current.pop();
                current.push(target);
                if !components.as_path().as_os_str().is_empty() {
                    current.push(components.as_path());
                }
                candidate = current;
                continue 'walk;
            }
        }
        if roots.iter().any(|root| current.starts_with(root)) && path.canonicalize()? == current {
            return Ok(current);
        }
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Err(io::ErrorKind::InvalidInput.into())
}
