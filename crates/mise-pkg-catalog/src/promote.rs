//! Local rehearsal of create-only artifact uploads followed by a conditional
//! channel update. Only the verified bytes and the independently rebuilt bundle
//! cross the publication boundary. Never reopen staging files here.
use crate::{Bundle, Result, Verified, digest, persist_directory, read};
use mise_pkg_index::feed::Checkpoint;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use tempfile::{NamedTempFile, TempDir};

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
    let dest_feed = version.join(digest(key));
    // A fresh mirror can start at the trusted remote checkpoint. Stage the
    // entire feed so an interrupted first write leaves the final path absent.
    let staged = match dest_feed.symlink_metadata() {
        Ok(meta) if meta.is_dir() => None,
        Ok(_) => return Err(format!("expected a directory at {}", dest_feed.display()).into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(tempfile::tempdir_in(&version)?),
        Err(e) => return Err(e.into()),
    };
    let feed = staged.as_ref().map_or(dest_feed.as_path(), TempDir::path);
    let channel = feed.join("stable.json");
    let next = verified.snapshot.checkpoint();
    // An interrupted response may leave the caller with the old checkpoint
    // even though the intended pointer was published. Recheck every object.
    let retry = if staged.is_none() {
        let current = Checkpoint::from_pointer(&read(&channel, 256)?)?;
        if &current != next && current.to_string() != previous {
            return Err("channel changed since the supplied checkpoint".into());
        }
        &current == next
    } else {
        false
    };

    let shards = feed.join("shards");
    directory(&shards)?;
    for (hash, bytes) in bundle.shards {
        immutable(&shards, &hash, &bytes)?;
    }
    let manifests = feed.join("manifests");
    directory(&manifests)?;
    let manifest = manifests.join(verified.snapshot.manifest_sha256());
    directory(&manifest)?;
    immutable(&manifest, "manifest.json", &bundle.manifest)?;
    immutable(&manifest, "manifest.sig", &verified.manifest_signature)?;

    let snapshots = feed.join("snapshots");
    directory(&snapshots)?;
    let snapshot = snapshots.join(next.snapshot_sha256());
    directory(&snapshot)?;
    immutable(&snapshot, "snapshot.json", &verified.snapshot_bytes)?;
    immutable(&snapshot, "snapshot.sig", &verified.snapshot_signature)?;

    if !retry {
        pending(feed, &serde_json::to_vec(next)?)?.persist(channel)?;
    }
    if let Some(staged) = staged {
        persist_directory(staged, &dest_feed)?;
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{Signer, SigningKey, Snapshot, build, encode_snapshot};

    #[test]
    fn retry_first_promotion_after_an_object_write_fails() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("mirror");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/jq-1.8.2");
        let bundle = build(
            Some(&fixture.join("cache")),
            None,
            &[fixture.join("resolution.json")],
        )
        .unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let previous = format!("1:{}", digest(b"remote snapshot"));
        let snapshot_bytes = encode_snapshot(2, 100, 200, &bundle.manifest).unwrap();
        let snapshot_signature = key.sign(&snapshot_bytes).to_bytes();
        let verified = Verified {
            snapshot: Snapshot::verify(
                &snapshot_bytes,
                &snapshot_signature,
                &public,
                150,
                Some(&previous.parse().unwrap()),
            )
            .unwrap(),
            snapshot_bytes,
            snapshot_signature,
            manifest_signature: key.sign(&bundle.manifest).to_bytes(),
        };
        // Fail the object write after the shard with a hexadecimal name.
        let mut broken = Bundle {
            manifest: bundle.manifest.clone(),
            shards: bundle.shards.clone(),
        };
        broken.shards.insert("missing/child".into(), Vec::new());
        let error = publish(&dest, &public, &previous, &verified, broken).unwrap_err();
        let error = error.downcast_ref::<tempfile::PersistError>().unwrap();
        assert_eq!(error.error.kind(), io::ErrorKind::NotFound);

        let version = dest.join("v1");
        assert!(fs::read_dir(&version).unwrap().next().is_none());
        let channel = version.join(digest(&public)).join("stable.json");
        publish(&dest, &public, &previous, &verified, bundle).unwrap();
        assert_eq!(
            Checkpoint::from_pointer(&fs::read(channel).unwrap()).unwrap(),
            *verified.snapshot.checkpoint(),
        );
    }
}
