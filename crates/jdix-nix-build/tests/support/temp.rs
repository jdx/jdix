//! A temporary directory for builds.
use std::ops::Deref;

/// Removed with everything in it. Outputs have directories without write
/// permission, as in Nix, which [tempfile::TempDir] can't remove and leaves
/// without a word.
#[derive(Debug)]
pub struct TempDir(tempfile::TempDir);

impl Deref for TempDir {
    type Target = tempfile::TempDir;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<tempfile::TempDir> for TempDir {
    fn from(dir: tempfile::TempDir) -> Self {
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let removed = jdix_relocate::remove_tree(self.0.path());
        if !std::thread::panicking() {
            removed.unwrap();
        }
    }
}
