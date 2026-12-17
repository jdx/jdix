#![forbid(unsafe_code)]

mod args;
mod install;
mod promote;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use mise_pkg_index::{Bundle, Manifest, Resolution, generate, generate_install};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub use args::{PromoteInstall, Stage, StageInstall, Verify, VerifyInstall};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const LIMIT: u64 = 16 << 20; // Match mise-pkg lookup's manifest and shard limits.
const FORMAT: &str = "mise-pkg-snapshot-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    format: String,
    sequence: u64,
    issued: u64,
    expires: u64,
    manifest_sha256: String,
}

impl Snapshot {
    fn check(&self, now: u64, previous: &str, bytes: &[u8]) -> Result<String> {
        if self.format != FORMAT || self.sequence == 0 {
            return Err("unsupported snapshot format or zero sequence".into());
        }
        if !(self.issued..self.expires).contains(&now) {
            return Err("snapshot outside validity window".into());
        }
        let hash = digest(bytes);
        if previous != "new" {
            let (number, pinned) = previous.split_once(':').ok_or("invalid checkpoint")?;
            let number = number.parse::<u64>()?;
            if number == 0 || pinned.len() != 64 || !pinned.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("invalid checkpoint".into());
            }
            if self.sequence < number || (self.sequence == number && hash != pinned) {
                return Err("catalog rollback or conflicting snapshot".into());
            }
        }
        Ok(format!("{}:{hash}", self.sequence))
    }
}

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
    checkpoint: String,
    snapshot: Snapshot,
    snapshot_bytes: Vec<u8>,
    snapshot_signature: [u8; 64],
    manifest_signature: [u8; 64],
}

fn verify(dir: &Path, key: &[u8; 32], now: u64, previous: &str) -> Result<Verified> {
    let bytes = read(&dir.join("snapshot.json"), 4096)?;
    let signature = Signature::from_bytes(&raw(&dir.join("snapshot.sig"))?);
    VerifyingKey::from_bytes(key)
        .and_then(|key| key.verify_strict(&bytes, &signature))
        .map_err(|_| "invalid snapshot signature or public key")?;
    let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    let checkpoint = snapshot.check(now, previous, &bytes)?;

    let snapshot_bytes = bytes;
    let bytes = read(&dir.join("manifest.json"), LIMIT)?;
    if digest(&bytes) != snapshot.manifest_sha256 {
        return Err("snapshot does not cover this manifest".into());
    }
    let manifest_signature = raw(&dir.join("manifest.sig"))?;
    let manifest = Manifest::verify(&bytes, &manifest_signature, key)?;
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
        checkpoint,
        snapshot,
        snapshot_bytes,
        snapshot_signature: signature.to_bytes(),
        manifest_signature,
    })
}

fn build(cache: Option<&Path>, compare: Option<&Path>, files: &[PathBuf]) -> Result<Bundle> {
    let rows = files
        .iter()
        .map(|file| -> Result<Resolution> {
            Ok(serde_json::from_slice(&read(file, LIMIT)?)
                .map_err(|err| format!("{}: {err}", file.display()))?)
        })
        .collect::<Result<Vec<_>>>()?;
    let bundle = match cache {
        Some(cache) => generate_install(
            rows.into_iter()
                .map(|row| install::record(cache, compare, row))
                .collect::<Result<_>>()?,
        )?,
        None => generate(rows)?,
    };
    Ok(bundle)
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
    let snapshot = Snapshot {
        format: FORMAT.into(),
        sequence,
        issued,
        expires,
        manifest_sha256: digest(&bundle.manifest),
    };
    let snapshot = serde_json::to_vec(&snapshot)?;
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
    let checkpoint = verify(&catalog, &public, issued, "new")?.checkpoint;
    if !matches!(dest.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Err("destination already exists".into());
    }
    fs::rename(tmp.path(), dest)?;
    let _ = tmp.keep();
    Ok(checkpoint)
}

fn verify_install(
    verified: &Verified,
    cache: &Path,
    compare: Option<&Path>,
    files: &[PathBuf],
) -> Result<Bundle> {
    let rebuilt = build(Some(cache), compare, files)?;
    if digest(&rebuilt.manifest) != verified.snapshot.manifest_sha256 {
        return Err(
            "catalog differs from the supplied resolutions or serving cache metadata".into(),
        );
    }
    Ok(rebuilt)
}
