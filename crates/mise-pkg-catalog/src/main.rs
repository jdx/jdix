#![forbid(unsafe_code)]

use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{
    Bundle, Resolution,
    feed::{Snapshot, encode_snapshot},
    generate, generate_install,
};
mod install;
mod promote;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const LIMIT: u64 = 16 << 20; // Match mise-pkg lookup's manifest and shard limits.
const USAGE: &str = "mise-pkg-catalog stage DEST SEQUENCE ISSUED EXPIRES ROW.json... < seed.raw
mise-pkg-catalog stage-install DEST SEQUENCE ISSUED EXPIRES CACHE ROW.json... < seed.raw
mise-pkg-catalog verify CATALOG PUBLIC.key NOW new|SEQUENCE:SNAPSHOT_SHA256
mise-pkg-catalog verify-install CATALOG PUBLIC.key NOW CHECKPOINT CACHE ROW.json...
mise-pkg-catalog promote-install DEST CATALOG PUBLIC.key NOW CHECKPOINT STAGING_CACHE SERVING_CACHE ROW.json...
Times are Unix seconds. The seed must contain exactly 32 raw bytes.";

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

fn build(cache: Option<&Path>, compare: Option<&Path>, files: &[String]) -> Result<Bundle> {
    let rows = files
        .iter()
        .map(|file| -> Result<Resolution> {
            Ok(serde_json::from_slice(&read(Path::new(file), LIMIT)?)
                .map_err(|err| format!("{file}: {err}"))?)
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
    files: &[String],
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
    files: &[String],
) -> Result<Bundle> {
    let rebuilt = build(Some(cache), compare, files)?;
    if digest(&rebuilt.manifest) != verified.snapshot.manifest_sha256() {
        return Err(
            "catalog differs from the supplied resolutions or serving cache metadata".into(),
        );
    }
    Ok(rebuilt)
}

fn run() -> Result<String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [
            cmd,
            dest,
            dir,
            key,
            now,
            previous,
            staging,
            serving,
            files @ ..,
        ] if cmd == "promote-install" && !files.is_empty() => {
            if fs::canonicalize(staging)? == fs::canonicalize(serving)? {
                return Err("expected an independent serving cache capture".into());
            }
            let key = raw(Path::new(key))?;
            let verified = verify(Path::new(dir), &key, now.parse()?, previous)?;
            let bundle = verify_install(
                &verified,
                Path::new(serving),
                Some(Path::new(staging)),
                files,
            )?;
            promote::publish(Path::new(dest), &key, previous, &verified, bundle)?;
            Ok(verified.snapshot.checkpoint().to_string())
        }
        [cmd, dir, key, now, previous, extra @ ..]
            if cmd == "verify" || cmd == "verify-install" =>
        {
            let verified = verify(
                Path::new(dir),
                &raw(Path::new(key))?,
                now.parse()?,
                previous,
            )?;
            match (cmd.as_str(), extra) {
                ("verify", []) => (),
                ("verify-install", [cache, files @ ..]) if !files.is_empty() => {
                    verify_install(&verified, Path::new(cache), None, files)?;
                }
                _ => return Err(USAGE.into()),
            }
            Ok(verified.snapshot.checkpoint().to_string())
        }
        [cmd, dest, seq, issued, expires, args @ ..] => {
            let (cache, files) = match (cmd.as_str(), args) {
                ("stage", [_, ..]) => (None, args),
                ("stage-install", [cache, files @ ..]) if !files.is_empty() => {
                    (Some(Path::new(cache)), files)
                }
                _ => return Err(USAGE.into()),
            };
            stage(
                Path::new(dest),
                seq.parse()?,
                issued.parse()?,
                expires.parse()?,
                cache,
                files,
            )
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(checkpoint) => {
            println!("{checkpoint}");
            std::process::ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("mise-pkg-catalog: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}
