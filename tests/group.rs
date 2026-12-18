#![cfg(any(target_os = "linux", target_os = "macos"))]
//! End-to-end group selection, locking and installation with synthetic
//! Nix and Conda sources. Homebrew participates through selection only.

#[cfg(feature = "nix-eval")]
#[path = "group/nixpkgs.rs"]
mod nixpkgs;

use ed25519_dalek::{Signer, SigningKey};
use mise_pkg::group::{
    self, Artifacts, BrewSource, CondaSource, Error, GroupLock, GroupPolicy, Local, NixSource,
    Pins, RepoDataRecord, SelectionReason, Sources, Subdir,
};
use mise_pkg::nix::{Client, catalog};
use mise_pkg::{PackageEnvironment, PackageRequest, Provider};
use mise_pkg_index::{Flake, InstallRecord, Resolution, generate_install};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const SYSTEM: &str = "x86_64-linux";
const STORE_PATH: &str = "/nix/store/11111111111111111111111111111111-demo-1.0";

fn request(name: &str, version: &str) -> PackageRequest {
    PackageRequest {
        name: name.into(),
        version: version.into(),
        outputs: vec![],
    }
}

// Keep canonical roots short even on macOS, where /tmp is a symlink.
/// Removed with [mise_pkg_relocate::remove_tree]: the store and the
/// relocated prefixes inside are read-only.
struct PrivateDir(tempfile::TempDir);

impl PrivateDir {
    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = mise_pkg_relocate::remove_tree(self.0.path());
    }
}

fn private_dir() -> PrivateDir {
    PrivateDir(
        tempfile::Builder::new()
            .prefix("g")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
            .unwrap(),
    )
}

fn fresh_root(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    root
}

#[derive(Default)]
struct Fixtures {
    nix: HashMap<String, Vec<u8>>,
    conda: HashMap<String, Vec<u8>>,
}

impl Artifacts for Fixtures {
    fn nix(&mut self, key: &str) -> io::Result<Box<dyn Read>> {
        let bytes = self.nix.get(key).ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(Cursor::new(bytes.clone())))
    }

    fn conda(&mut self, package: &mise_pkg_conda::LockedPackage) -> io::Result<Vec<u8>> {
        Ok(self
            .conda
            .get(&package.filename)
            .ok_or(io::ErrorKind::NotFound)?
            .clone())
    }
}

// --- Conda: one legacy .tar.bz2 package with a library and an executable.

fn conda_archive() -> Vec<u8> {
    let files: [(&str, &[u8]); 2] = [("bin/app", b"synthetic\n"), ("lib/libapp.a", b"!<arch>\n")];
    let paths: Vec<_> = files
        .iter()
        .map(|(path, bytes)| {
            json!({
                "_path": path,
                "path_type": "hardlink",
                "sha256": hex::encode(Sha256::digest(bytes)),
                "size_in_bytes": bytes.len(),
            })
        })
        .collect();
    let index = json!({
        "name": "app", "version": "1", "build": "0", "build_number": 0,
        "subdir": "linux-64", "depends": [],
    });
    let index = serde_json::to_vec(&index).unwrap();
    let paths = serde_json::to_vec(&json!({"paths_version": 1, "paths": paths})).unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let info: [(&str, &[u8]); 2] = [("info/index.json", &index), ("info/paths.json", &paths)];
    for (path, bytes) in files.into_iter().chain(info) {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(if path.starts_with("bin/") {
            0o755
        } else {
            0o644
        });
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, path, bytes).unwrap();
    }
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    encoder.write_all(&tar.into_inner().unwrap()).unwrap();
    encoder.finish().unwrap()
}

fn conda_record(bytes: &[u8]) -> RepoDataRecord {
    serde_json::from_value(json!({
        "name": "app", "version": "1", "build": "0", "build_number": 0,
        "depends": [], "subdir": "linux-64", "fn": "app-1-0.tar.bz2",
        "url": "https://example.org/linux-64/app-1-0.tar.bz2",
        "sha256": hex::encode(Sha256::digest(bytes)),
    }))
    .unwrap()
}

// --- Nix: a signed catalog row and a signed cache entry for one directory.

fn nix32(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let len = (bytes.len() * 8 - 1) / 5 + 1;
    (0..len)
        .rev()
        .map(|n| {
            let (i, j) = (n * 5 / 8, n * 5 % 8);
            let high = bytes.get(i + 1).map_or(0, |&b| u16::from(b) << (8 - j));
            CHARS[usize::from(((u16::from(bytes[i]) >> j) | high) & 0x1f)] as char
        })
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(CHARS[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A NAR for `{ lib = { "libdemo.a" = <bytes>; }; }`.
fn nar() -> Vec<u8> {
    nar_tokens(&[
        &b"nix-archive-1"[..],
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"lib",
        b"node",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"libdemo.a",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"!<arch>\n",
        b")",
        b")",
        b")",
        b")",
        b")",
    ])
}

/// A NAR for `{ lib -> <target>; }`.
fn link_nar(target: &str) -> Vec<u8> {
    nar_tokens(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"lib",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        target.as_bytes(),
        b")",
        b")",
        b")",
    ])
}

fn nar_tokens(tokens: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

struct NixFixture {
    client: Client,
    shards: HashMap<String, catalog::Shard>,
    cache: HashMap<String, Vec<u8>>,
}

fn nix_fixture() -> NixFixture {
    nix_closure_fixture(&[(STORE_PATH, nar(), &[])])
}

fn signed_cache(objects: &[(&str, Vec<u8>, &[&str])]) -> (Client, HashMap<String, Vec<u8>>) {
    let cache_key = SigningKey::from_bytes(&[7; 32]);
    let mut cache = HashMap::new();
    for (store_path, nar, references) in objects {
        let nar_hash = format!("sha256:{}", nix32(&Sha256::digest(nar)));
        let fingerprint = format!(
            "1;{store_path};{nar_hash};{};{}",
            nar.len(),
            references.join(",")
        );
        let names: Vec<_> = references
            .iter()
            .map(|r| r.trim_start_matches("/nix/store/"))
            .collect();
        let url = format!("nar/{}.nar", nar_hash.trim_start_matches("sha256:"));
        let narinfo = format!(
            "StorePath: {store_path}\nURL: {url}\nCompression: none\nFileHash: {nar_hash}\n\
             FileSize: {size}\nNarHash: {nar_hash}\nNarSize: {size}\nReferences: {refs}\n\
             Sig: test:{sig}\n",
            size = nar.len(),
            refs = names.join(" "),
            sig = base64(&cache_key.sign(fingerprint.as_bytes()).to_bytes()),
        );
        cache.insert(
            mise_pkg::narinfo_path(store_path).unwrap(),
            narinfo.into_bytes(),
        );
        cache.insert(url, nar.clone());
    }
    let client = Client::new(&format!(
        "test:{}",
        base64(cache_key.verifying_key().as_bytes())
    ))
    .unwrap();

    (client, cache)
}

/// Sign a narinfo and NAR for each `(store path, NAR, references)`. The
/// first object is the catalog's `demo` `bin` output.
fn nix_closure_fixture(objects: &[(&str, Vec<u8>, &[&str])]) -> NixFixture {
    nix_catalog_fixture(objects, &[("bin", 50)])
}

/// Like [`nix_closure_fixture`], with a catalog row for each
/// `(output, signed prefix limit)`, all resolving to the first object.
fn nix_catalog_fixture(
    objects: &[(&str, Vec<u8>, &[&str])],
    outputs: &[(&str, usize)],
) -> NixFixture {
    let (client, cache) = signed_cache(objects);
    let narinfo = &cache[&mise_pkg::narinfo_path(objects[0].0).unwrap()];
    let records = outputs
        .iter()
        .map(|&(output, max_prefix_bytes)| InstallRecord {
            resolution: Resolution {
                tool: "demo".into(),
                version: "1.0".into(),
                system: SYSTEM.into(),
                flake: Flake::Github {
                    owner: "example".into(),
                    repo: "test".into(),
                    rev: "a".repeat(40),
                },
                attr: "demo".into(),
                output: output.into(),
                store_path: objects[0].0.into(),
            },
            narinfo_sha256: hex::encode(Sha256::digest(narinfo)),
            max_prefix_bytes,
        })
        .collect();
    let bundle = generate_install(records).unwrap();
    let catalog_key = SigningKey::from_bytes(&[42; 32]);
    let signature = catalog_key.sign(&bundle.manifest).to_bytes();
    let manifest = catalog::Manifest::verify(
        &bundle.manifest,
        &signature,
        catalog_key.verifying_key().as_bytes(),
    )
    .unwrap();
    let shard = manifest
        .open("demo", SYSTEM, bundle.shards.values().next().unwrap())
        .unwrap();

    NixFixture {
        client,
        shards: HashMap::from([("demo".into(), shard)]),
        cache,
    }
}

#[test]
fn conda_installs_after_unconfigured_and_unsupported_providers_are_skipped() {
    let bytes = conda_archive();
    let records = [conda_record(&bytes)];
    let index = mise_pkg_brew::Index::from_reader(&b"[]"[..]).unwrap();
    let manifest = |_: &mise_pkg_brew::Bottle| -> io::Result<_> { unreachable!() };
    let sources = Sources {
        brew: Some(BrewSource {
            index: &index,
            target: mise_pkg_brew::Target::LinuxX86_64 { glibc: (2, 35) },
            manifest: &manifest,
        }),
        conda: Some(CondaSource {
            platform: Subdir::Linux64,
            virtual_packages: &[],
            records: &records,
        }),
        ..Sources::default()
    };
    let requests = [request("app", "==1")];
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Nix, Provider::Brew, Provider::Conda],
    };

    let (reason, selection) = group::lock(&requests, &policy, None, &sources).unwrap();
    assert_eq!(reason, SelectionReason::Preference);
    let skipped: Vec<_> = selection.skipped.iter().map(|(p, _)| *p).collect();
    assert_eq!(skipped, [Provider::Nix, Provider::Brew]);
    assert!(selection.skipped[0].1.contains("no Nix source"));
    let (provider, lock) = selection.selected.unwrap();
    assert_eq!(provider, Provider::Conda);

    // The portable lock survives a round trip and holds no local paths.
    let text = serde_json::to_string(&lock).unwrap();
    assert!(text.contains(r#""provider":"conda""#));
    assert!(!text.contains("/tmp"));
    assert_eq!(serde_json::from_str::<GroupLock>(&text).unwrap(), lock);

    let parent = private_dir();
    let root = fresh_root(&parent.path().canonicalize().unwrap(), "r");
    let mut fixtures = Fixtures {
        conda: HashMap::from([("app-1-0.tar.bz2".into(), bytes)]),
        ..Fixtures::default()
    };
    let installed = group::install(&lock, &sources, &mut fixtures, &root).unwrap();
    let Local::Conda { prefix } = &installed.local else {
        panic!("expected a Conda installation")
    };
    assert!(prefix.starts_with(&root));
    assert_eq!(fs::read(prefix.join("bin/app")).unwrap(), b"synthetic\n");
    assert_eq!(installed.environment.library_dirs, [prefix.join("lib")]);
    assert_eq!(installed.environment.runtime_dirs, [prefix.join("lib")]);
}

#[test]
fn compatible_locks_replay_and_changed_requests_solve_again() {
    let bytes = conda_archive();
    let records = [conda_record(&bytes)];
    let sources = Sources {
        conda: Some(CondaSource {
            platform: Subdir::Linux64,
            virtual_packages: &[],
            records: &records,
        }),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Conda],
    };
    let requests = [request("app", "==1")];
    let (_, selection) = group::lock(&requests, &policy, None, &sources).unwrap();
    let (_, lock) = selection.selected.unwrap();

    let (reason, replay) = group::lock(&requests, &policy, Some(lock.clone()), &sources).unwrap();
    assert_eq!(reason, SelectionReason::Locked);
    assert_eq!(replay.selected, Some((Provider::Conda, lock.clone())));

    let changed = [request("app", ">=1")];
    let (reason, fresh) = group::lock(&changed, &policy, Some(lock.clone()), &sources).unwrap();
    assert_eq!(reason, SelectionReason::Preference);
    assert_eq!(fresh.selected.unwrap().1.requests, changed);

    // A tampered pin is an error, never a reason to solve again.
    let mut tampered = lock.clone();
    let Pins::Conda(pins) = &mut tampered.pins else {
        panic!("expected Conda pins")
    };
    pins.packages[0].sha256 = "0".repeat(64);
    let err = group::lock(&requests, &policy, Some(tampered), &sources).unwrap_err();
    assert!(matches!(
        err,
        Error::Conda(mise_pkg_conda::Error::LockMismatch)
    ));

    // A lock for a provider that is no longer configured fails closed.
    let err = group::lock(&requests, &policy, Some(lock), &Sources::default()).unwrap_err();
    assert!(matches!(err, Error::MissingSource(Provider::Conda)));
}

#[test]
fn explicit_provider_ignores_other_locks_and_never_falls_back() {
    let bytes = conda_archive();
    let records = [conda_record(&bytes)];
    let sources = Sources {
        conda: Some(CondaSource {
            platform: Subdir::Linux64,
            virtual_packages: &[],
            records: &records,
        }),
        ..Sources::default()
    };
    let requests = [request("app", "==1")];
    let any = GroupPolicy {
        explicit: None,
        preference: &[Provider::Conda],
    };
    let (_, selection) = group::lock(&requests, &any, None, &sources).unwrap();
    let lock = selection.selected.unwrap().1;

    let nix_only = GroupPolicy {
        explicit: Some(Provider::Nix),
        preference: &[Provider::Conda],
    };
    let (reason, selection) = group::lock(&requests, &nix_only, Some(lock), &sources).unwrap();
    assert_eq!(reason, SelectionReason::Explicit);
    assert_eq!(selection.selected, None);
    assert_eq!(selection.skipped.len(), 1);
    assert_eq!(selection.skipped[0].0, Provider::Nix);
}

#[test]
fn nix_installs_the_default_output_from_a_signed_catalog() {
    let fixture = nix_fixture();
    let parent = private_dir();
    let parent = parent.path().canonicalize().unwrap();
    let store = parent.join("store");
    let sources = Sources {
        nix: Some(NixSource {
            system: SYSTEM,
            shards: &fixture.shards,
            client: &fixture.client,
            store: &store,
        }),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Nix],
    };

    // Only exact catalog versions are available.
    let (_, selection) = group::lock(&[request("demo", "*")], &policy, None, &sources).unwrap();
    assert_eq!(selection.selected, None);
    assert!(selection.skipped[0].1.contains("demo *"), "{selection:?}");

    let requests = [request("demo", "1.0")];
    let (_, selection) = group::lock(&requests, &policy, None, &sources).unwrap();
    let (_, lock) = selection.selected.unwrap();
    let Pins::Nix(records) = &lock.pins else {
        panic!("expected Nix pins")
    };
    assert_eq!(records[0].resolution.output, "bin");

    let root = fresh_root(&parent, "r");
    let mut fixtures = Fixtures {
        nix: fixture.cache.clone(),
        ..Fixtures::default()
    };
    let installed = group::install(&lock, &sources, &mut fixtures, &root).unwrap();
    let Local::Nix(reports) = &installed.local else {
        panic!("expected a Nix installation")
    };
    let output = &reports[0].objects[0].path;
    assert!(output.starts_with(root.join("0")));
    assert_eq!(
        fs::read(output.join("lib/libdemo.a")).unwrap(),
        b"!<arch>\n"
    );
    assert_eq!(installed.environment.library_dirs, [output.join("lib")]);

    // The same lock replays, and a nonempty root is refused before any fetch.
    let (reason, _) = group::lock(&requests, &policy, Some(lock.clone()), &sources).unwrap();
    assert_eq!(reason, SelectionReason::Locked);
    let err = group::install(&lock, &sources, &mut Fixtures::default(), &root).unwrap_err();
    assert!(matches!(err, Error::Local(e) if e.kind() == io::ErrorKind::InvalidInput));
}

fn nix_sources<'a>(fixture: &'a NixFixture, store: &'a Path) -> NixSource<'a> {
    NixSource {
        system: SYSTEM,
        shards: &fixture.shards,
        client: &fixture.client,
        store,
    }
}

#[test]
fn requests_outside_conda_semantics_fall_back_to_the_next_provider() {
    let fixture = nix_fixture();
    let store = private_dir().path().join("store");
    let sources = Sources {
        nix: Some(nix_sources(&fixture, &store)),
        conda: Some(CondaSource {
            platform: Subdir::Linux64,
            virtual_packages: &[],
            records: &[],
        }),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Conda, Provider::Nix],
    };
    // Nix catalogs spell exact versions as `1.0`, which is not a strict Conda spec.
    let (_, selection) = group::lock(&[request("demo", "1.0")], &policy, None, &sources).unwrap();
    assert_eq!(selection.skipped.len(), 1);
    assert_eq!(selection.skipped[0].0, Provider::Conda);
    assert_eq!(selection.selected.unwrap().0, Provider::Nix);

    let err = group::lock(&[], &policy, None, &sources).unwrap_err();
    assert!(matches!(err, Error::EmptyGroup));
}

#[test]
fn nix_locks_for_another_system_solve_again_but_mixed_systems_fail() {
    let fixture = nix_fixture();
    let store = private_dir().path().join("store");
    let sources = Sources {
        nix: Some(nix_sources(&fixture, &store)),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Nix],
    };
    let requests = [request("demo", "1.0")];
    let (_, selection) = group::lock(&requests, &policy, None, &sources).unwrap();
    let (_, lock) = selection.selected.unwrap();
    let Pins::Nix(records) = &lock.pins else {
        panic!("expected Nix pins")
    };

    let mut moved = records[0].clone();
    moved.resolution.system = "aarch64-linux".into();
    let other = GroupLock {
        requests: requests.to_vec(),
        pins: Pins::Nix(vec![moved.clone()]),
    };
    let (reason, fresh) = group::lock(&requests, &policy, Some(other), &sources).unwrap();
    assert_eq!(reason, SelectionReason::Preference);
    assert_eq!(fresh.selected, Some((Provider::Nix, lock.clone())));

    let mixed = GroupLock {
        requests: requests.to_vec(),
        pins: Pins::Nix(vec![records[0].clone(), moved.clone()]),
    };
    let err = group::lock(&requests, &policy, Some(mixed), &sources).unwrap_err();
    assert!(matches!(err, Error::LockMismatch(Provider::Nix)));

    // Changed requests discard even a broken lock before its records are read.
    let stale = GroupLock {
        requests: vec![request("demo", "0.9")],
        pins: Pins::Nix(vec![records[0].clone(), moved]),
    };
    let (_, fresh) = group::lock(&requests, &policy, Some(stale), &sources).unwrap();
    assert_eq!(fresh.selected, Some((Provider::Nix, lock)));
}

#[test]
fn changed_requests_solve_again_without_the_old_provider() {
    let fixture = nix_fixture();
    let store = private_dir().path().join("store");
    let nix_only = Sources {
        nix: Some(nix_sources(&fixture, &store)),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Nix, Provider::Conda],
    };
    let (_, selection) = group::lock(&[request("demo", "1.0")], &policy, None, &nix_only).unwrap();
    let (_, nix_lock) = selection.selected.unwrap();

    let bytes = conda_archive();
    let records = [conda_record(&bytes)];
    let conda_only = Sources {
        conda: Some(CondaSource {
            platform: Subdir::Linux64,
            virtual_packages: &[],
            records: &records,
        }),
        ..Sources::default()
    };
    let requests = [request("app", "==1")];
    let (reason, selection) =
        group::lock(&requests, &policy, Some(nix_lock.clone()), &conda_only).unwrap();
    assert_eq!(reason, SelectionReason::Preference);
    assert_eq!(selection.selected.unwrap().0, Provider::Conda);

    // The same requests still need the source that pinned them.
    let pinned = nix_lock.requests.clone();
    let err = group::lock(&pinned, &policy, Some(nix_lock), &conda_only).unwrap_err();
    assert!(matches!(err, Error::MissingSource(Provider::Nix)));
}

#[test]
fn install_refuses_a_lock_without_requests() {
    let fixture = nix_fixture();
    let store = private_dir().path().join("store");
    let sources = Sources {
        nix: Some(nix_sources(&fixture, &store)),
        ..Sources::default()
    };
    let empty = GroupLock {
        requests: Vec::new(),
        pins: Pins::Nix(Vec::new()),
    };
    let parent = private_dir();
    let root = fresh_root(&parent.path().canonicalize().unwrap(), "r");
    let err = group::install(&empty, &sources, &mut Fixtures::default(), &root).unwrap_err();
    assert!(matches!(err, Error::EmptyGroup));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn nix_outputs_may_link_search_directories_into_their_closure() {
    const LIB_PATH: &str = "/nix/store/22222222222222222222222222222222-demo-lib-1.0";
    // Install `demo`, whose `lib` links to `target`, with `demo-lib` in its
    // signed closure when `referenced`.
    let install = |target: &str, referenced: bool| {
        let references: &[&str] = if referenced { &[LIB_PATH] } else { &[] };
        let fixture = nix_closure_fixture(&[
            (STORE_PATH, link_nar(target), references),
            (LIB_PATH, nar(), &[]),
        ]);
        let parent = private_dir();
        let root = fresh_root(&parent.path().canonicalize().unwrap(), "r");
        let store = parent.path().canonicalize().unwrap().join("store");
        let sources = Sources {
            nix: Some(nix_sources(&fixture, &store)),
            ..Sources::default()
        };
        let policy = GroupPolicy {
            explicit: None,
            preference: &[Provider::Nix],
        };
        let (_, selection) =
            group::lock(&[request("demo", "1.0")], &policy, None, &sources).unwrap();
        let (_, lock) = selection.selected.unwrap();
        let mut fixtures = Fixtures {
            nix: fixture.cache.clone(),
            ..Fixtures::default()
        };
        let result = group::install(&lock, &sources, &mut fixtures, &root);
        (parent, result)
    };

    // A directory of a verified dependency becomes a search directory.
    let (_parent, installed) = install(&format!("{LIB_PATH}/lib"), true);
    let installed = installed.unwrap();
    let Local::Nix(reports) = &installed.local else {
        panic!("expected a Nix installation")
    };
    let objects = &reports[0].objects;
    assert_eq!(objects.len(), 2);
    let library = objects[1].path.join("lib");
    assert_eq!(objects[0].path.join("lib").canonicalize().unwrap(), library);
    assert_eq!(
        installed.environment.library_dirs,
        std::slice::from_ref(&library)
    );
    assert_eq!(installed.environment.runtime_dirs, [library]);

    // A file of a verified dependency is never a search directory.
    let (_parent, installed) = install(&format!("{LIB_PATH}/lib/libdemo.a"), true);
    let installed = installed.unwrap();
    let Local::Nix(reports) = &installed.local else {
        panic!("expected a Nix installation")
    };
    assert_eq!(
        fs::read(reports[0].objects[0].path.join("lib")).unwrap(),
        b"!<arch>\n"
    );
    assert_eq!(installed.environment, PackageEnvironment::default());

    // The store refuses a link into an object outside the signed closure.
    let (_parent, err) = install(&format!("{LIB_PATH}/lib"), false);
    assert!(matches!(err.unwrap_err(), Error::NixInstall(_)));
}

#[test]
fn nix_prefixes_are_all_checked_before_any_output_is_installed() {
    let parent = private_dir();
    let parent = parent.path().canonicalize().unwrap();
    let root = fresh_root(&parent, "r");
    // The first output fits its signed limit, the second does not.
    let limit = root.join("1").as_os_str().len() - 1;
    let fixture = nix_catalog_fixture(&[(STORE_PATH, nar(), &[])], &[("bin", 50), ("lib", limit)]);
    let store = parent.join("store");
    let sources = Sources {
        nix: Some(nix_sources(&fixture, &store)),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Nix],
    };
    let mut demo = request("demo", "1.0");
    demo.outputs = vec!["bin".into(), "lib".into()];
    let (_, selection) = group::lock(&[demo], &policy, None, &sources).unwrap();
    let (_, lock) = selection.selected.unwrap();
    let mut fixtures = Fixtures {
        nix: fixture.cache.clone(),
        ..Fixtures::default()
    };
    let err = group::install(&lock, &sources, &mut fixtures, &root).unwrap_err();
    assert!(matches!(err, Error::NixInstall(_)), "{err:?}");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn nix_file_outputs_and_dangling_links_have_no_search_directories() {
    let install = |nar: Vec<u8>| {
        let fixture = nix_closure_fixture(&[(STORE_PATH, nar, &[])]);
        let parent = private_dir();
        let root = fresh_root(&parent.path().canonicalize().unwrap(), "r");
        let store = parent.path().canonicalize().unwrap().join("store");
        let sources = Sources {
            nix: Some(nix_sources(&fixture, &store)),
            ..Sources::default()
        };
        let policy = GroupPolicy {
            explicit: None,
            preference: &[Provider::Nix],
        };
        let (_, selection) =
            group::lock(&[request("demo", "1.0")], &policy, None, &sources).unwrap();
        let (_, lock) = selection.selected.unwrap();
        let mut fixtures = Fixtures {
            nix: fixture.cache.clone(),
            ..Fixtures::default()
        };
        let installed = group::install(&lock, &sources, &mut fixtures, &root).unwrap();
        (parent, installed)
    };

    // An output that is a single file still installs and reports.
    let file = nar_tokens(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"#!/bin/sh\n",
        b")",
    ]);
    let (_parent, installed) = install(file);
    let Local::Nix(reports) = &installed.local else {
        panic!("expected a Nix installation")
    };
    assert_eq!(
        fs::read(&reports[0].objects[0].path).unwrap(),
        b"#!/bin/sh\n"
    );
    assert_eq!(installed.environment, PackageEnvironment::default());

    // So does an output whose `lib` is a dangling link inside it.
    let (_parent, installed) = install(link_nar("missing"));
    assert_eq!(installed.environment, PackageEnvironment::default());
}

#[test]
fn brew_install_reuses_the_manifests_it_verified() {
    use std::cell::Cell;
    const TAG: &str = "x86_64_linux";
    // Not a bottle: installation stops after every manifest lookup.
    let archive = b"not a bottle".to_vec();
    let archive_sha256 = format!("{:x}", Sha256::digest(&archive));
    let tab = json!({
        "arch": "x86_64",
        "runtime_dependencies": [],
        "binary_relocation_files": [],
        "linkage_files": [],
        "changed_files": []
    });
    let manifest = serde_json::to_vec(&json!({
        "annotations": {
            "org.opencontainers.image.title": "zlib",
            "org.opencontainers.image.version": "1.4",
            "org.opencontainers.image.ref.name": "1.4"
        },
        "manifests": [{
            "platform": {"os": "linux", "architecture": "amd64"},
            "annotations": {
                "org.opencontainers.image.ref.name": format!("1.4.{TAG}"),
                "sh.brew.bottle.digest": archive_sha256,
                "sh.brew.bottle.size": archive.len().to_string(),
                "sh.brew.bottle.glibc.version": "2.39",
                "sh.brew.bottle.cpu.variant": "core2",
                "sh.brew.tab": tab.to_string()
            }
        }]
    }))
    .unwrap();
    let manifest_sha256 = format!("{:x}", Sha256::digest(&manifest));
    let formula = json!([{
        "name": "zlib",
        "versions": {"stable": "1.4"},
        "revision": 0,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": [],
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {"rebuild": 0, "files": {(TAG): {
            "cellar": ":any",
            "url": format!("https://ghcr.io/v2/homebrew/core/zlib/blobs/sha256:{archive_sha256}"),
            "sha256": archive_sha256
        }}}}
    }]);
    let index = mise_pkg_brew::Index::from_reader(formula.to_string().as_bytes()).unwrap();
    let lookups = Cell::new(0);
    let lookup = |_: &mise_pkg_brew::Bottle| {
        lookups.set(lookups.get() + 1);
        Ok(mise_pkg_brew::PinnedManifest {
            sha256: &manifest_sha256,
            bytes: &manifest,
        })
    };
    let sources = Sources {
        brew: Some(BrewSource {
            index: &index,
            target: mise_pkg_brew::Target::LinuxX86_64 { glibc: (2, 39) },
            manifest: &lookup,
        }),
        ..Sources::default()
    };
    let policy = GroupPolicy {
        explicit: None,
        preference: &[Provider::Brew],
    };
    let (_, selection) = group::lock(&[request("zlib", "*")], &policy, None, &sources).unwrap();
    let (_, lock) = selection.selected.unwrap();

    struct Bottles<'a>(&'a [u8]);
    impl Artifacts for Bottles<'_> {
        fn brew(&mut self, _: &mise_pkg_brew::Bottle) -> io::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.0.to_vec())))
        }
    }
    let parent = private_dir();
    let root = fresh_root(&parent.path().canonicalize().unwrap(), "r");
    lookups.set(0);
    assert!(matches!(
        group::install(&lock, &sources, &mut Bottles(&archive), &root),
        Err(Error::Brew(_))
    ));
    // One lookup per bottle, during verification. The installer reuses it.
    assert_eq!(lookups.get(), 1);

    // On another bottle tag the saved lock is a different target, so the
    // group solves again instead of failing to verify. This index has no
    // Apple silicon bottle, so Homebrew is skipped.
    let sequoia = Sources {
        brew: Some(BrewSource {
            index: &index,
            target: mise_pkg_brew::Target::MacOsArm64 { major: 15 },
            manifest: &lookup,
        }),
        ..Sources::default()
    };
    let replay = |lock| group::lock(&[request("zlib", "*")], &policy, Some(lock), &sequoia);
    let (reason, selection) = replay(lock.clone()).unwrap();
    assert_eq!(reason, SelectionReason::Preference);
    assert!(selection.selected.is_none());
    assert_eq!(selection.skipped[0].0, Provider::Brew);

    // An unknown tag, or Linux pins labelled with another real macOS tag, is a
    // broken lock, never a reason to solve again.
    for tag in ["arm64_unknown", "arm64_tahoe"] {
        let mut text = serde_json::to_value(&lock).unwrap();
        let mut retagged = false;
        replace_tag(&mut text, tag, &mut retagged);
        assert!(retagged);
        let broken: GroupLock = serde_json::from_value(text).unwrap();
        assert!(
            matches!(replay(broken), Err(Error::LockMismatch(Provider::Brew))),
            "{tag}"
        );
    }
}

fn replace_tag(value: &mut serde_json::Value, tag: &str, done: &mut bool) {
    match value {
        serde_json::Value::String(s) if s == "x86_64_linux" => {
            *s = tag.into();
            *done = true;
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| replace_tag(v, tag, done)),
        serde_json::Value::Object(map) => map.values_mut().for_each(|v| replace_tag(v, tag, done)),
        _ => {}
    }
}
