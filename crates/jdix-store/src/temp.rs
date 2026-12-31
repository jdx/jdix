//! Temporary directories for tests that make stores.
use std::ops::Deref;
use std::path::Path;
use std::{io, thread};

/// Removed with everything in it. Objects have directories without write
/// permission, which [tempfile::TempDir] can't remove and leaves without a
/// word.
#[derive(Debug)]
pub(crate) struct TempDir(tempfile::TempDir);

pub(crate) fn tempdir() -> io::Result<TempDir> {
    tempfile::tempdir().map(TempDir)
}

pub(crate) fn tempdir_in(dir: impl AsRef<Path>) -> io::Result<TempDir> {
    tempfile::tempdir_in(dir).map(TempDir)
}

impl Deref for TempDir {
    type Target = tempfile::TempDir;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let removed = jdix_core::tree::remove(self.0.path());
        if !thread::panicking() {
            removed.unwrap();
        }
    }
}

#[test]
fn leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempdir().unwrap();
    let path = temp.path().to_owned();
    std::fs::create_dir_all(path.join("sealed/dir")).unwrap();
    let sealed = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(path.join("sealed"), sealed).unwrap();
    drop(temp);
    assert!(!path.exists());
}
