#![cfg(unix)]

#[path = "client/misses.rs"]
mod misses;
#[path = "client/repair.rs"]
mod repair;
#[path = "client/tree.rs"]
mod tree;
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder},
    io::{self, Cursor},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use ed25519_dalek::{Signer, SigningKey};
use jdix_index::{
    Bundle, Flake, Index, InstallRecord, Resolution, Shard,
    feed::{Checkpoint, Client, encode_snapshot},
    generate_install,
};
use sha2::{Digest, Sha256};

const SYSTEM: &str = "x86_64-linux";
const NOW: u64 = 150;
const KEY: [u8; 32] = [42; 32];

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut builder = DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        loop {
            let stamp = NEXT.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("mise-pkg-feed-client-{pid}-{stamp}"));
            match builder.create(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("creating test directory: {err}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn record(tool: &str, version: &str) -> InstallRecord {
    InstallRecord {
        resolution: Resolution {
            tool: tool.into(),
            version: version.into(),
            system: SYSTEM.into(),
            flake: Flake::Github {
                owner: "example".into(),
                repo: "packages".into(),
                rev: "a".repeat(40),
            },
            attr: format!("pkgs.{tool}"),
            output: "out".into(),
            store_path: format!("/nix/store/{}-{tool}-{version}", "0".repeat(32)),
        },
        narinfo_sha256: sha(tool.as_bytes()),
        max_prefix_bytes: 40,
    }
}

struct Feed {
    paths: BTreeMap<String, Vec<u8>>,
    checkpoint: Checkpoint,
    prefix: String,
    root: String,
    demo_bucket: String,
    demo_shard: String,
}

impl Feed {
    fn new(key: &SigningKey, sequence: u64, expires: u64, version: &str) -> Self {
        Self::with_rows(
            key,
            sequence,
            expires,
            vec![record("demo", version), record("other", "fixed")],
        )
    }

    fn with_rows(key: &SigningKey, sequence: u64, expires: u64, rows: Vec<InstallRecord>) -> Self {
        Self::from_bundle(key, sequence, expires, generate_install(rows).unwrap())
    }

    // Sign any root, including a forged one, with the trusted key.
    fn from_bundle(key: &SigningKey, sequence: u64, expires: u64, bundle: Bundle) -> Self {
        let root_sha = bundle.root_sha256();
        let snapshot = encode_snapshot(sequence, 100, expires, &bundle.root).unwrap();
        let snapshot_sha = sha(&snapshot);
        let checkpoint = format!("{sequence}:{snapshot_sha}").parse().unwrap();
        let public = key.verifying_key().to_bytes();
        let prefix = format!("v1/{}", sha(&public));
        let stable = format!("{prefix}/stable.json");
        let index = Index::open(&bundle.root, &root_sha).unwrap();
        let bucket_hash = index.bucket_sha256("demo");
        let demo_bucket = format!("{prefix}/buckets/{bucket_hash}");
        // A forged root may list a bucket that does not open.
        let demo_shard = bundle
            .buckets
            .get(bucket_hash)
            .and_then(|bytes| index.open_bucket("demo", bytes).ok())
            .and_then(|bucket| Some(bucket.digest("demo", SYSTEM).ok()??.to_owned()))
            .map_or_else(String::new, |hash| format!("{prefix}/shards/{hash}"));
        let pointer = serde_json::to_vec(&checkpoint).unwrap();
        let mut paths = BTreeMap::from([(stable, pointer)]);
        let base = format!("{prefix}/snapshots/{snapshot_sha}/snapshot");
        paths.insert(
            format!("{base}.sig"),
            key.sign(&snapshot).to_bytes().to_vec(),
        );
        paths.insert(format!("{base}.json"), snapshot);
        let root = format!("{prefix}/roots/{root_sha}");
        paths.insert(root.clone(), bundle.root);
        for (kind, objects) in [("buckets", bundle.buckets), ("shards", bundle.shards)] {
            for (hash, bytes) in objects {
                paths.insert(format!("{prefix}/{kind}/{hash}"), bytes);
            }
        }
        Self {
            paths,
            checkpoint,
            prefix,
            root,
            demo_bucket,
            demo_shard,
        }
    }

    fn fetch(&self, path: &str) -> io::Result<Cursor<&[u8]>> {
        let bytes = self.paths.get(path).ok_or(io::ErrorKind::NotFound)?;
        Ok(Cursor::new(bytes))
    }
}

fn assert_demo(shard: &Shard, version: &str) {
    assert_eq!(
        shard.select_install("pkgs.demo", [version], "out"),
        Some(&record("demo", version))
    );
}

#[test]
fn refresh_reads_one_shard_and_current_uses_the_persisted_checkpoint() {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let minimum = Feed::new(&key, 1, 200, "old").checkpoint;
    let feed = Feed::new(&key, 2, 200, "edge");
    let public = key.verifying_key().to_bytes();
    let client = Client::new(&dir.0, public, minimum.clone());
    client.initialize().unwrap();
    let mut shards = Vec::new();
    let shard = client
        .refresh("demo", SYSTEM, NOW, |path| {
            if path.contains("/shards/") {
                shards.push(path.to_owned());
            }
            feed.fetch(path)
        })
        .unwrap();
    assert_demo(&shard, "edge");
    assert_eq!(shards, [feed.demo_shard.as_str()]);
    let objects: Vec<_> = feed
        .paths
        .keys()
        .filter(|p| !p.contains("/snapshots/"))
        .collect();
    assert!(objects.iter().any(|p| **p == feed.root));
    assert!(objects.iter().any(|p| **p == feed.demo_bucket));

    let reopened = Client::new(&dir.0, public, minimum);
    assert_eq!(reopened.checkpoint().unwrap(), feed.checkpoint);
    assert_demo(&reopened.cached("demo", SYSTEM, NOW).unwrap(), "edge");
    let mut calls = Vec::new();
    let other = reopened
        .current("other", SYSTEM, NOW, |path| {
            calls.push(path.to_owned());
            feed.fetch(path)
        })
        .unwrap();
    // Another tool needs only its own bucket and shard.
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains("/buckets/"));
    assert!(calls[1].contains("/shards/"));
    assert!(other.lookup("pkgs.other", "fixed", "out").is_some());
}

#[test]
fn tampered_or_expired_refresh_leaves_the_verified_checkpoint_usable() {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let first = Feed::new(&key, 1, 200, "edge");
    let next = Feed::new(&key, 2, NOW, "next");
    let public = key.verifying_key().to_bytes();
    let client = Client::new(&dir.0, public, first.checkpoint.clone());
    client.initialize().unwrap();
    client
        .refresh("demo", SYSTEM, NOW, |path| first.fetch(path))
        .unwrap();

    let mut changed = next.paths[&next.demo_shard].clone();
    changed.push(b' ');
    let tampered = client.refresh("demo", SYSTEM, NOW - 1, |path| {
        if path == next.demo_shard {
            return Ok(Cursor::new(changed.as_slice()));
        }
        next.fetch(path)
    });
    assert!(tampered.is_err());
    assert_eq!(client.checkpoint().unwrap(), first.checkpoint);

    let expired = client.refresh("demo", SYSTEM, NOW, |path| next.fetch(path));
    assert!(expired.is_err());
    assert_eq!(client.checkpoint().unwrap(), first.checkpoint);
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");
    assert!(client.cached("demo", SYSTEM, 200).is_err());
}

#[test]
fn a_refresh_interleaved_with_a_newer_commit_cannot_roll_back() {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let old = Feed::new(&key, 1, 200, "old");
    let new = Feed::new(&key, 2, 200, "new");
    let public = key.verifying_key().to_bytes();
    let client = Client::new(&dir.0, public, old.checkpoint.clone());
    let concurrent = Client::new(&dir.0, public, old.checkpoint.clone());
    client.initialize().unwrap();

    let stale = client.refresh("demo", SYSTEM, NOW, |path| {
        if path == old.demo_shard {
            let newer = concurrent.refresh("demo", SYSTEM, NOW, |path| new.fetch(path));
            assert!(newer.is_ok());
        }
        old.fetch(path)
    });
    assert!(stale.is_err());
    assert_eq!(client.checkpoint().unwrap(), new.checkpoint);
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "new");
}

#[test]
fn missing_or_corrupt_state_never_restarts_at_the_floor() {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let public = key.verifying_key().to_bytes();
    let feed = Feed::new(&key, 1, 200, "old");
    let client = Client::new(&dir.0, public, feed.checkpoint.clone());
    client.initialize().unwrap();
    let checkpoint = dir.0.join(sha(&public)).join("checkpoint");
    fs::write(&checkpoint, "1:broken").unwrap();
    assert!(
        client
            .current("demo", SYSTEM, NOW, |p| feed.fetch(p))
            .is_err()
    );
    fs::remove_file(checkpoint).unwrap();
    assert!(
        client
            .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
            .is_err()
    );
    assert!(client.initialize().is_err());
}

#[test]
fn cached_shards_are_verified_and_network_errors_never_fall_back() {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let public = key.verifying_key().to_bytes();
    let feed = Feed::new(&key, 1, 200, "old");
    let client = Client::new(&dir.0, public, feed.checkpoint.clone());
    client.initialize().unwrap();
    client
        .current("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();
    assert!(
        client
            .refresh("demo", SYSTEM, NOW, |_| {
                Err::<io::Empty, _>(io::ErrorKind::TimedOut.into())
            })
            .is_err()
    );
    let state = dir.0.join(sha(&public));
    for file in fs::read_dir(state).unwrap() {
        let file = file.unwrap();
        let name = file.file_name();
        if name == "lock" || name == "checkpoint" {
            continue;
        }
        let mut bytes = fs::read(file.path()).unwrap();
        bytes[0] ^= 1;
        fs::write(file.path(), &bytes).unwrap();
        assert!(client.cached("demo", SYSTEM, NOW).is_err());
        bytes[0] ^= 1;
        fs::write(file.path(), bytes).unwrap();
    }
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "old");
}

#[test]
fn bounded_pointer_and_independent_minimum_reject_before_immutable_fetches() {
    use std::io::Read;
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let old = Feed::new(&key, 1, 200, "old");
    let floor = Feed::new(&key, 2, 200, "new").checkpoint;
    let client = Client::new(&dir.0, key.verifying_key().to_bytes(), floor.clone());
    client.initialize().unwrap();
    let mut reader = io::repeat(b' ').take(1024);
    let mut once = Some(&mut reader);
    assert!(
        client
            .refresh("demo", SYSTEM, NOW, |_| Ok(once.take().unwrap()))
            .is_err()
    );
    assert_eq!(reader.limit(), 1024 - 257);
    assert!(
        client
            .refresh("demo", SYSTEM, NOW, |p| {
                assert!(p.ends_with("/stable.json"));
                old.fetch(p)
            })
            .is_err()
    );
    assert_eq!(client.checkpoint().unwrap(), floor);
}

#[test]
fn cached_use_rechecks_expiry_after_sync_and_propagates_clock_failure() {
    use jdix_index::feed::{ClientError, Error};
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let feed = Feed::new(&key, 1, 200, "edge");
    let client = Client::new(
        &dir.0,
        key.verifying_key().to_bytes(),
        feed.checkpoint.clone(),
    );
    client.initialize().unwrap();
    client
        .current("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();

    for end in [99, 200] {
        let mut times = [199, end].into_iter();
        let result = client.with_cached(
            "demo",
            SYSTEM,
            || Ok(times.next().unwrap()),
            |_| panic!("invalid time"),
        );
        assert!(matches!(result, Err(ClientError::Feed(Error::Expired))));
    }
    let mut times = [Ok(NOW), Err(io::ErrorKind::Interrupted.into())].into_iter();
    let result = client.with_cached(
        "demo",
        SYSTEM,
        || times.next().unwrap(),
        |_| panic!("missing clock"),
    );
    assert!(matches!(result, Err(ClientError::Io(e)) if e.kind() == io::ErrorKind::Interrupted));
    client
        .with_cached(
            "demo",
            SYSTEM,
            || Ok(199),
            |shard| assert_demo(shard, "edge"),
        )
        .unwrap();
}

#[test]
fn cached_use_rejects_rotation_during_the_clock_callback() {
    use jdix_index::feed::{ClientError, Error};
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let old = Feed::new(&key, 1, 200, "old");
    let next = Feed::new(&key, 2, 300, "new");
    let client = Client::new(
        &dir.0,
        key.verifying_key().to_bytes(),
        old.checkpoint.clone(),
    );
    client.initialize().unwrap();
    client
        .current("demo", SYSTEM, NOW, |p| old.fetch(p))
        .unwrap();

    let mut ticks = 0;
    let result = client.with_cached(
        "demo",
        SYSTEM,
        || {
            ticks += 1;
            if ticks == 2 {
                client
                    .refresh("demo", SYSTEM, NOW, |p| next.fetch(p))
                    .unwrap();
            }
            Ok(NOW)
        },
        |_| panic!("stale shard"),
    );
    assert!(matches!(result, Err(ClientError::Feed(Error::Rollback))));
    client
        .with_cached(
            "demo",
            SYSTEM,
            || Ok(NOW),
            |shard| assert_demo(shard, "new"),
        )
        .unwrap();
}

// Measure the client in a fresh process to exclude the generator's allocations.
// Run with cargo test --release -p jdix-index --test client -- --ignored --nocapture
#[test]
#[ignore = "manual client scale measurement"]
fn client_scale() {
    use std::{process::Command, time::Instant};
    const TOOL: &str = "tool-000000";
    let key = SigningKey::from_bytes(&KEY);
    let public = key.verifying_key().to_bytes();
    let dir = TempDir::new();

    if let Some(source) = std::env::var_os("MISE_PKG_TEST_FEED") {
        let source = PathBuf::from(source);
        let pointer = fs::read(source.join("stable.json")).unwrap();
        let client = Client::new(&dir.0, public, Checkpoint::from_pointer(&pointer).unwrap());
        client.initialize().unwrap();
        let start = Instant::now();
        client
            .refresh(TOOL, SYSTEM, NOW, |name| {
                fs::File::open(source.join(name.rsplit('/').next().unwrap()))
            })
            .unwrap();
        let cold = start.elapsed();
        let mut times = [std::time::Duration::ZERO; 11];
        for elapsed in &mut times {
            let start = Instant::now();
            client.cached(TOOL, SYSTEM, NOW).unwrap();
            *elapsed = start.elapsed();
        }
        times.sort();
        println!("cold {cold:?}, warm median {:?}", times[5]);
        if let Ok(status) = fs::read_to_string("/proc/self/status")
            && let Some(peak) = status.lines().find(|s| s.starts_with("VmHWM:"))
        {
            println!("{peak}");
        }
        return;
    }

    // Up to nixpkgs scale: 100,000 tools on each of four systems.
    for count in [12, 449, 100_000] {
        let rows = (0..count).flat_map(|i| {
            [
                "x86_64-linux",
                "aarch64-linux",
                "x86_64-darwin",
                "aarch64-darwin",
            ]
            .map(|system| {
                let mut row = record(&format!("tool-{i:06}"), "edge");
                row.resolution.system = system.into();
                row
            })
        });
        let bundle = generate_install(rows.collect()).unwrap();
        let snapshot = encode_snapshot(1, 100, 200, &bundle.root).unwrap();
        let checkpoint: Checkpoint = format!("1:{}", sha(&snapshot)).parse().unwrap();
        let index = Index::open(&bundle.root, &bundle.root_sha256()).unwrap();
        let bucket_hash = index.bucket_sha256(TOOL);
        let bucket = &bundle.buckets[bucket_hash];
        let hash = index
            .open_bucket(TOOL, bucket)
            .unwrap()
            .digest(TOOL, SYSTEM)
            .unwrap()
            .unwrap()
            .to_owned();
        let largest = bundle.buckets.values().map(Vec::len).max().unwrap();
        println!(
            "{count} tools: root {} bytes, largest bucket {largest} bytes",
            bundle.root.len()
        );
        fs::write(
            dir.0.join("stable.json"),
            serde_json::to_vec(&checkpoint).unwrap(),
        )
        .unwrap();
        fs::write(dir.0.join(&hash), &bundle.shards[&hash]).unwrap();
        fs::write(dir.0.join(bucket_hash), bucket).unwrap();
        fs::write(dir.0.join(bundle.root_sha256()), &bundle.root).unwrap();
        fs::write(dir.0.join("snapshot.sig"), key.sign(&snapshot).to_bytes()).unwrap();
        fs::write(dir.0.join("snapshot.json"), snapshot).unwrap();
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "client_scale", "--nocapture"])
                .env("MISE_PKG_TEST_FEED", &dir.0)
                .status()
                .unwrap()
                .success()
        );
    }
}
