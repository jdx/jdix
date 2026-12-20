//! `jdix shim install | remove`: manage the optional `nix` symlink next to `jdix`.
use super::{Error, Result};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Install a `nix` symlink alongside the running `jdix` executable.
pub fn install() -> Result<()> {
    let exe = current_jdix()?;
    match install_next_to(&exe)? {
        InstallOutcome::Created(link) => {
            println!(
                "installed nix shim: {} -> {}",
                link.display(),
                exe.display()
            );
        }
        InstallOutcome::AlreadyInstalled(link) => {
            println!("nix shim already installed: {}", link.display());
        }
    }
    Ok(())
}

/// Remove the `nix` symlink alongside the running `jdix` executable, only if it points to `jdix`.
pub fn remove() -> Result<()> {
    let exe = current_jdix()?;
    match remove_next_to(&exe)? {
        RemoveOutcome::Removed(link) => {
            println!("removed nix shim: {}", link.display());
        }
        RemoveOutcome::NotFound(link) => {
            println!("no nix shim found at {}", link.display());
        }
    }
    Ok(())
}

fn current_jdix() -> Result<PathBuf> {
    std::env::current_exe()
        .map_err(|err| Error::msg(format!("cannot locate running jdix binary: {err}")))
}

#[derive(Debug, PartialEq, Eq)]
enum InstallOutcome {
    Created(PathBuf),
    AlreadyInstalled(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
enum RemoveOutcome {
    Removed(PathBuf),
    NotFound(PathBuf),
}

fn install_next_to(exe: &Path) -> Result<InstallOutcome> {
    let dir = exe.parent().ok_or_else(|| {
        Error::msg(format!(
            "cannot determine directory for jdix binary {}",
            exe.display()
        ))
    })?;
    let exe_name = exe.file_name().ok_or_else(|| {
        Error::msg(format!(
            "cannot determine filename for jdix binary {}",
            exe.display()
        ))
    })?;
    let link = dir.join("nix");

    match fs::symlink_metadata(&link) {
        Ok(meta) => {
            if meta.file_type().is_symlink() && points_to_jdix(&link, exe) {
                return Ok(InstallOutcome::AlreadyInstalled(link));
            }
            return Err(Error::msg(format!(
                "refusing to overwrite existing '{}': it does not point to jdix",
                link.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::msg(format!(
                "cannot inspect '{}': {err}",
                link.display()
            )));
        }
    }

    symlink(exe_name, &link)
        .map_err(|err| Error::msg(format!("cannot create symlink '{}': {err}", link.display())))?;
    Ok(InstallOutcome::Created(link))
}

fn remove_next_to(exe: &Path) -> Result<RemoveOutcome> {
    let dir = exe.parent().ok_or_else(|| {
        Error::msg(format!(
            "cannot determine directory for jdix binary {}",
            exe.display()
        ))
    })?;
    let link = dir.join("nix");

    let meta = match fs::symlink_metadata(&link) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(RemoveOutcome::NotFound(link));
        }
        Err(err) => {
            return Err(Error::msg(format!(
                "cannot inspect '{}': {err}",
                link.display()
            )));
        }
    };

    if !meta.file_type().is_symlink() {
        return Err(Error::msg(format!(
            "refusing to remove '{}': it is not a symlink",
            link.display()
        )));
    }
    if !points_to_jdix(&link, exe) {
        return Err(Error::msg(format!(
            "refusing to remove '{}': symlink does not point to jdix",
            link.display()
        )));
    }

    fs::remove_file(&link)
        .map_err(|err| Error::msg(format!("cannot remove symlink '{}': {err}", link.display())))?;
    Ok(RemoveOutcome::Removed(link))
}

fn points_to_jdix(link: &Path, exe: &Path) -> bool {
    match (fs::canonicalize(link), fs::canonicalize(exe)) {
        (Ok(link_canon), Ok(exe_canon)) => link_canon == exe_canon,
        _ => {
            // Only fall back to filename matching when canonicalization fails
            // (e.g. a dangling relative symlink targeting the jdix binary name).
            fs::read_link(link).ok().is_some_and(|target| {
                target.is_relative()
                    && target.components().count() == 1
                    && target.file_name() == exe.file_name()
                    && target.file_name().is_some()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_remove_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("jdix");
        fs::write(&exe, b"binary").unwrap();

        let created = install_next_to(&exe).unwrap();
        assert_eq!(created, InstallOutcome::Created(dir.path().join("nix")));
        assert_eq!(
            fs::read_link(dir.path().join("nix")).unwrap(),
            Path::new("jdix")
        );

        let again = install_next_to(&exe).unwrap();
        assert_eq!(
            again,
            InstallOutcome::AlreadyInstalled(dir.path().join("nix"))
        );

        let removed = remove_next_to(&exe).unwrap();
        assert_eq!(removed, RemoveOutcome::Removed(dir.path().join("nix")));
        assert!(!dir.path().join("nix").exists());

        let missing = remove_next_to(&exe).unwrap();
        assert_eq!(missing, RemoveOutcome::NotFound(dir.path().join("nix")));
    }

    #[test]
    fn refuses_to_overwrite_or_remove_non_jdix_nix() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("jdix");
        let other = dir.path().join("other-nix");
        let nix = dir.path().join("nix");
        fs::write(&exe, b"jdix").unwrap();
        fs::write(&other, b"other").unwrap();

        // Regular file at `nix`
        fs::write(&nix, b"real-nix").unwrap();
        assert!(install_next_to(&exe).is_err());
        assert!(remove_next_to(&exe).is_err());
        assert_eq!(fs::read(&nix).unwrap(), b"real-nix");

        // Symlink pointing to another binary
        fs::remove_file(&nix).unwrap();
        symlink(&other, &nix).unwrap();
        assert!(install_next_to(&exe).is_err());
        assert!(remove_next_to(&exe).is_err());
        assert_eq!(fs::read_link(&nix).unwrap(), other);

        // Symlink pointing to a *different* installation also named `jdix`
        let other_dir = tempfile::tempdir().unwrap();
        let other_jdix = other_dir.path().join("jdix");
        fs::write(&other_jdix, b"other-jdix").unwrap();
        fs::remove_file(&nix).unwrap();
        symlink(&other_jdix, &nix).unwrap();
        assert!(install_next_to(&exe).is_err());
        assert!(remove_next_to(&exe).is_err());
        assert_eq!(fs::read_link(&nix).unwrap(), other_jdix);
    }
}
