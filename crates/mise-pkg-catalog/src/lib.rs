mod args;
mod install;
mod promote;
mod rows;

use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{
    Bundle, Resolution,
    feed::{Snapshot, encode_snapshot},
    generate, generate_install_with_preference,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub use args::{
    BundleRows, PromoteInstall, Stage, StageInstall, Verify, VerifyInstall, VerifyRows,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const LIMIT: u64 = 16 << 20; // Match mise-pkg lookup's manifest and shard limits.

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "expected a regular file at {}",
            path.display()
        )));
    }
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::other(format!(
            "{} exceeds {limit} bytes",
            path.display()
        )));
    }
    Ok(data)
}

fn raw<const N: usize>(path: &Path) -> Result<[u8; N]> {
    read(path, N as u64)?
        .try_into()
        .map_err(|_| format!("expected {N} bytes at {}", path.display()).into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn persist_directory(staged: TempDir, dest: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, staged.path(), CWD, dest, RenameFlags::NOREPLACE)?;
    let _ = staged.keep();
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn persist_directory(_: TempDir, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic create-only directory publication is unsupported on this platform",
    ))
}

// Read only the identities needed to visit every entry. Manifest owns validation
// and supplies the only digest ever used to construct a shard path.
#[derive(Deserialize)]
struct Directory {
    shards: Vec<Identity>,
}

#[derive(Deserialize)]
struct Identity {
    tool: String,
    system: String,
}

fn file_count(path: &Path) -> Result<usize> {
    Ok(fs::read_dir(path)?.try_fold(0, |count, entry| entry.map(|_| count + 1))?)
}

struct Verified {
    snapshot: Snapshot,
    snapshot_bytes: Vec<u8>,
    snapshot_signature: [u8; 64],
    manifest_signature: [u8; 64],
}

fn verify(dir: &Path, key: &[u8; 32], now: u64, previous: &str) -> Result<Verified> {
    let previous = match previous {
        "new" => None,
        text => Some(text.parse()?),
    };
    let snapshot_bytes = read(&dir.join("snapshot.json"), 4096)?;
    let snapshot_signature = raw(&dir.join("snapshot.sig"))?;
    let snapshot = Snapshot::verify(
        &snapshot_bytes,
        &snapshot_signature,
        key,
        now,
        previous.as_ref(),
    )?;
    let bytes = read(&dir.join("manifest.json"), LIMIT)?;
    let manifest_signature = raw(&dir.join("manifest.sig"))?;
    let manifest = snapshot.open_manifest(&bytes, &manifest_signature)?;
    let directory: Directory = serde_json::from_slice(&bytes)?;
    let shards = dir.join("shards");
    if !shards.symlink_metadata()?.is_dir() || directory.shards.is_empty() {
        return Err("expected a nonempty catalog".into());
    }
    if file_count(&shards)? != directory.shards.len() || file_count(dir)? != 5 {
        return Err("unexpected catalog contents".into());
    }
    for Identity { tool, system } in directory.shards {
        let hash = manifest.digest(&tool, &system).ok_or("missing shard")?;
        manifest.open(&tool, &system, &read(&shards.join(hash), LIMIT)?)?;
    }
    Ok(Verified {
        snapshot,
        snapshot_bytes,
        snapshot_signature,
        manifest_signature,
    })
}

#[derive(Deserialize, Serialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "a resolution or a preferred resolution marker"
)]
enum InputRow {
    Preferred { preferred: Resolution },
    Plain(Resolution),
}

impl InputRow {
    fn resolution(&self) -> &Resolution {
        match self {
            Self::Preferred { preferred } | Self::Plain(preferred) => preferred,
        }
    }
}

fn build(cache: Option<&Path>, compare: Option<&Path>, files: &[PathBuf]) -> Result<Bundle> {
    let rows = files
        .iter()
        .map(|file| -> Result<InputRow> {
            Ok(serde_json::from_slice(&read(file, LIMIT)?)
                .map_err(|err| format!("{}: {err}", file.display()))?)
        })
        .collect::<Result<Vec<_>>>()?;

    let Some(cache) = cache else {
        let resolutions = rows
            .into_iter()
            .map(|row| match row {
                InputRow::Plain(resolution) => Ok(resolution),
                InputRow::Preferred { .. } => {
                    Err("preferred rows require an install catalog".into())
                }
            })
            .collect::<Result<_>>()?;
        return Ok(generate(resolutions)?);
    };

    let mut preferred = HashMap::new();
    let mut records = Vec::with_capacity(rows.len());
    for row in &rows {
        let resolution = match row {
            InputRow::Plain(resolution) => resolution,
            InputRow::Preferred { preferred: row } => {
                let key = (row.tool.as_str(), row.system.as_str());
                if preferred.insert(key, row).is_some() {
                    return Err(format!(
                        "multiple preferred rows for {} on {}",
                        row.tool, row.system
                    )
                    .into());
                }
                row
            }
        };
        records.push(install::record(cache, compare, resolution.clone())?);
    }
    Ok(generate_install_with_preference(records, |record| {
        let row = &record.resolution;
        preferred.get(&(row.tool.as_str(), row.system.as_str())) == Some(&row)
    })?)
}

fn stage(
    dest: &Path,
    sequence: u64,
    issued: u64,
    expires: u64,
    cache: Option<&Path>,
    files: &[PathBuf],
) -> Result<String> {
    let bundle = build(cache, None, files)?;
    let snapshot = encode_snapshot(sequence, issued, expires, &bundle.manifest)?;
    let mut seed = [0; 32];
    let mut stdin = io::stdin().lock();
    stdin.read_exact(&mut seed)?;
    if stdin.read(&mut [0])? != 0 {
        return Err("expected exactly 32 seed bytes".into());
    }
    let key = SigningKey::from_bytes(&seed);
    let public = key.verifying_key().to_bytes();

    // Build beside the destination, then expose only a fully verified tree.
    let parent = dest.parent().ok_or("invalid destination")?;
    let tmp = tempfile::tempdir_in(parent)?;
    fs::write(tmp.path().join("public.key"), public)?;
    let catalog = tmp.path().join("catalog");
    let shards = catalog.join("shards");
    fs::create_dir_all(&shards)?;
    for (hash, bytes) in bundle.shards {
        fs::write(shards.join(hash), bytes)?;
    }
    for (name, bytes) in [("manifest", bundle.manifest), ("snapshot", snapshot)] {
        fs::write(
            catalog.join(format!("{name}.sig")),
            key.sign(&bytes).to_bytes(),
        )?;
        fs::write(catalog.join(format!("{name}.json")), bytes)?;
    }
    let checkpoint = verify(&catalog, &public, issued, "new")?
        .snapshot
        .checkpoint()
        .to_string();
    persist_directory(tmp, dest)?;
    Ok(checkpoint)
}

fn verify_install(
    verified: &Verified,
    cache: &Path,
    compare: Option<&Path>,
    files: &[PathBuf],
) -> Result<Bundle> {
    let rebuilt = build(Some(cache), compare, files)?;
    if digest(&rebuilt.manifest) != verified.snapshot.manifest_sha256() {
        return Err(
            "catalog differs from the supplied resolutions or serving cache metadata".into(),
        );
    }
    Ok(rebuilt)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn keep_empty_destination_created_during_staging() {
        let parent = tempfile::tempdir().unwrap();
        let staged = tempfile::tempdir_in(parent.path()).unwrap();
        fs::write(staged.path().join("artifact"), b"prepared catalog").unwrap();
        let dest = parent.path().join("catalog");
        fs::create_dir(&dest).unwrap();

        let error = persist_directory(staged, &dest).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(fs::read_dir(dest).unwrap().next().is_none());
    }
}
