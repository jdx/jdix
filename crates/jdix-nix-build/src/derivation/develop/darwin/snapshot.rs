//! Materialize only the caller's selected archive, inside the existing
//! private Seatbelt write boundary. No checkout path enters the runner.

use crate::{BuildError, BuildError::Invalid, sandbox::snapshot_links};
use jdix_store::source::{ContentsReader, Entry, LargeSource, directory_nar_hash};
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

pub(super) struct Snapshot<'a> {
    source: &'a LargeSource<'a>,
    directory: PathBuf,
}

impl<'a> Snapshot<'a> {
    pub(super) fn new(source: &'a LargeSource<'a>, cwd: &Path) -> Result<Self, BuildError> {
        let directory = super::super::snapshot_directory(source, cwd)?;
        snapshot_links::check(source)?;
        Ok(Self { source, directory })
    }

    pub(super) fn stage(self, root: &Path) -> Result<PathBuf, BuildError> {
        // LargeSource indexes canonical paths in parent order. Create
        // everything exclusively, so even names that alias on this volume
        // cannot overwrite an earlier entry. Install links last.
        let mut reader = ContentsReader::new();
        for (name, entry) in self.source.entries() {
            let path = root.join(OsStr::from_bytes(name));
            match entry {
                Entry::Directory => {
                    fs::create_dir(&path)?;
                    fs::set_permissions(&path, Permissions::from_mode(0o700))?;
                }
                Entry::Regular {
                    contents,
                    executable,
                } => {
                    let mut file = File::create_new(&path)?;
                    reader.each(&contents, |bytes| file.write_all(bytes))?;
                    let mode = if executable { 0o700 } else { 0o600 };
                    file.set_permissions(Permissions::from_mode(mode))?;
                }
                Entry::Symlink { .. } => {}
            }
        }
        for (name, entry) in self.source.entries() {
            if let Entry::Symlink { target } = entry {
                symlink(
                    OsStr::from_bytes(target),
                    root.join(OsStr::from_bytes(name)),
                )?;
            }
        }
        // Reject lossy name normalization or any other change in the
        // materialized selection before setup can observe the workspace.
        if directory_nar_hash(root)? != self.source.nar_hash() {
            return Err(Invalid(
                "development snapshot changed during staging".into(),
            ));
        }
        Ok(root.join(self.directory))
    }
}
