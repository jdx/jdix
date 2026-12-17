//! Local rehearsal of create-only artifact uploads followed by a conditional
//! channel update. Only the verified bytes and the independently rebuilt bundle
//! cross the publication boundary. Never reopen staging files here.
use crate::{Bundle, Result, Verified, digest, read};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use tempfile::NamedTempFile;

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Pointer {
    sequence: u64,
    snapshot_sha256: String,
}

fn directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.symlink_metadata()?.is_dir() => {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn pending(parent: &Path, bytes: &[u8]) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn immutable(parent: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = parent.join(name);
    match path.try_exists()? {
        true if read(&path, bytes.len() as u64)? == bytes => Ok(()),
        true => Err(format!("immutable object conflict: {name}").into()),
        false => {
            pending(parent, bytes)?.persist_noclobber(path)?;
            Ok(())
        }
    }
}

pub(super) fn publish(
    dest: &Path,
    key: &[u8; 32],
    previous: &str,
    verified: &Verified,
    bundle: Bundle,
) -> Result<()> {
    directory(dest)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dest.join(".publish.lock"))?;
    lock.try_lock()?;
    let version = dest.join("v1");
    directory(&version)?;
    let feed = version.join(digest(key));
    // A fresh mirror can start at the trusted remote checkpoint even if a
    // different local mirror got ahead of it. Never reset an existing feed.
    let fresh = !feed.try_exists()?;
    directory(&feed)?;
    let channel = feed.join("stable.json");
    let next = Pointer {
        sequence: verified.snapshot.sequence,
        snapshot_sha256: digest(&verified.snapshot_bytes),
    };
    // An interrupted response may leave the caller with the old checkpoint
    // even though the intended pointer was published. Recheck every object.
    let retry = match channel.symlink_metadata() {
        Ok(_) => {
            let current: Pointer = serde_json::from_slice(&read(&channel, 256)?)?;
            if current == next {
                true
            } else if format!("{}:{}", current.sequence, current.snapshot_sha256) == previous {
                false
            } else {
                return Err("channel changed since the supplied checkpoint".into());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && (fresh || previous == "new") => false,
        Err(e) => return Err(e.into()),
    };

    let shards = feed.join("shards");
    directory(&shards)?;
    for (hash, bytes) in bundle.shards {
        immutable(&shards, &hash, &bytes)?;
    }
    let manifests = feed.join("manifests");
    directory(&manifests)?;
    let manifest = manifests.join(&verified.snapshot.manifest_sha256);
    directory(&manifest)?;
    immutable(&manifest, "manifest.json", &bundle.manifest)?;
    immutable(&manifest, "manifest.sig", &verified.manifest_signature)?;

    let snapshots = feed.join("snapshots");
    directory(&snapshots)?;
    let snapshot = snapshots.join(&next.snapshot_sha256);
    directory(&snapshot)?;
    immutable(&snapshot, "snapshot.json", &verified.snapshot_bytes)?;
    immutable(&snapshot, "snapshot.sig", &verified.snapshot_signature)?;

    if !retry {
        pending(&feed, &serde_json::to_vec(&next)?)?.persist(channel)?;
    }
    Ok(())
}
