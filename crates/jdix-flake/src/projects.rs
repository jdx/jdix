//! Which project a local build belongs to, so that a later build of the same
//! one can take its finished downloads.
//!
//! Whoever knows the hash of a download gets its contents from an earlier
//! build, and a hash is often public where the contents are not. So a build
//! only looks into those of its own project: the canonical directory that trust
//! goes by, too. jdix writes a digest of it beside a new build before anything
//! runs. A build without one, as of jdix 1.5 and earlier, belongs to none.
use crate::source::Flake;
use crate::{Error, Result};
use jdix_nix_build::EarlierBuilds;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const RECORD: &str = "project";
/// The newest builds of a project to look into. An older one costs a download.
const MAX_BUILDS: usize = 64;

/// None for a remote flake, which nobody edits.
fn id(flake: &Flake) -> Option<String> {
    let root = flake.root.as_os_str().as_encoded_bytes();
    (!flake.is_remote()).then(|| hex::encode(Sha256::digest(root)))
}

/// Record in `work`, the new directory of a local build, that it is for the
/// project of `flake`.
pub(crate) fn record(work: &Path, flake: &Flake) -> Result<()> {
    if let Some(id) = id(flake) {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(work.join(RECORD))?;
        file.write_all(id.as_bytes())?;
    }
    Ok(())
}

/// What the builds in `<root>/local` for the project of `flake` left, the
/// newest first. The caller holds the runtime lock, as every build does.
pub(crate) fn earlier(root: &Path, flake: &Flake) -> Result<EarlierBuilds> {
    let Some(id) = id(flake) else {
        return Ok(EarlierBuilds::default());
    };
    let mut builds: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(root.join("local")).map_err(Error::from)? {
        let work = entry?.path();
        if let Ok(Some(modified)) = recorded(&work, &id) {
            builds.push((modified, work.join("builds")));
        }
    }
    builds.sort_by(|a, b| b.cmp(a));
    builds.truncate(MAX_BUILDS);
    Ok(EarlierBuilds::new(builds.into_iter().map(|(_, path)| path)))
}

/// When the build in `work` was recorded, if that was for the project `id`.
fn recorded(work: &Path, id: &str) -> io::Result<Option<SystemTime>> {
    if !work.symlink_metadata()?.is_dir() {
        return Ok(None);
    }
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(work.join(RECORD))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != id.len() as u64 {
        return Ok(None);
    }
    let mut text = Vec::new();
    file.take(meta.len()).read_to_end(&mut text)?;
    Ok((text == id.as_bytes()).then_some(meta.modified()?))
}
