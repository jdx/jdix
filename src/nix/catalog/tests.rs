#[cfg(any(target_os = "linux", target_os = "macos"))]
mod cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod resolve;

use super::*;
use mise_pkg_index::{Flake, Resolution, generate_install};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

const ROOT: &str = "/nix/store/00000000000000000000000000000000-demo";

// Detached Ed25519 signature over generate_install's deterministic manifest,
// using the synthetic seed [42; 32], independent of the cache key.
const PUBLIC: [u8; 32] = [
    25, 127, 107, 35, 225, 108, 133, 50, 198, 171, 200, 56, 250, 205, 94, 167, 137, 190, 12, 118,
    178, 146, 3, 52, 3, 155, 250, 139, 61, 54, 141, 97,
];
const SIGNATURE: [u8; 64] = [
    191, 168, 121, 183, 86, 31, 72, 104, 255, 159, 71, 23, 30, 159, 22, 166, 128, 193, 7, 154, 105,
    157, 60, 114, 214, 3, 202, 196, 253, 126, 166, 249, 210, 105, 36, 92, 212, 115, 46, 91, 68, 40,
    65, 100, 71, 43, 245, 14, 10, 255, 52, 3, 73, 175, 168, 40, 119, 18, 98, 9, 241, 237, 29, 0,
];

fn shard() -> Shard {
    let records = ["lts/edge", "2024.01"].map(|version| InstallRecord {
        resolution: Resolution {
            tool: "demo".into(),
            version: version.into(),
            system: "x86_64-linux".into(),
            flake: Flake::Github {
                owner: "example".into(),
                repo: "test".into(),
                rev: "a".repeat(40),
            },
            attr: "pkgs.demo".into(),
            output: "out".into(),
            store_path: ROOT.into(),
        },
        narinfo_sha256: "2cef4657a912fea76ef3b281c7ea0404dde4ea5fa4262d2e1ba6779151190525".into(),
        max_prefix_bytes: 36,
    });
    let bundle = generate_install(records.into()).unwrap();
    let manifest = Manifest::verify(&bundle.manifest, &SIGNATURE, &PUBLIC).unwrap();
    let bytes = bundle.shards.values().next().unwrap();
    manifest.open("demo", "x86_64-linux", bytes).unwrap()
}

fn selected(shard: &Shard) -> Output<'_> {
    select(
        shard,
        "demo",
        "x86_64-linux",
        "pkgs.demo",
        ["lts/edge", "2024.01"],
        "out",
    )
    .unwrap()
}

#[test]
fn binds_target_and_requests_in_provider_order() {
    let shard = shard();
    let output = selected(&shard);
    let record = output.record();
    assert_eq!(record.resolution.version, "lts/edge");
    assert_eq!(
        crate::narinfo_path(&record.resolution.store_path).as_deref(),
        Some("00000000000000000000000000000000.narinfo")
    );
    let choose =
        |tool, system, attr, version, output| select(&shard, tool, system, attr, [version], output);
    assert_eq!(
        choose("demo", "x86_64-linux", "pkgs.demo", "2024.01", "out")
            .unwrap()
            .record()
            .resolution
            .version,
        "2024.01"
    );
    for (tool, system) in [("other", "x86_64-linux"), ("demo", "aarch64-linux")] {
        assert!(matches!(
            choose(tool, system, "pkgs.demo", "lts/edge", "out"),
            Err(SelectError::WrongTarget)
        ));
    }
    for (attr, version, output) in [
        ("other", "lts/edge", "out"),
        ("pkgs.demo", "lts", "out"),
        ("pkgs.demo", "lts/edge", "dev"),
    ] {
        assert!(matches!(
            choose("demo", "x86_64-linux", attr, version, output),
            Err(SelectError::NoMatch)
        ));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn private_parent() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
        .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn checks_byte_limit_and_paths_before_fetch() {
    let shard = shard();
    let selected = selected(&shard);
    let dir = private_parent();
    let store = dir.path().join("store");
    let remaining = selected.record().max_prefix_bytes - dir.path().as_os_str().len() - 1;
    let long = dir.path().join("x".repeat(remaining + 1));
    fs::DirBuilder::new().mode(0o700).create(&long).unwrap();
    let err = selected
        .install::<io::Empty>(&Client::default(), &store, &long, |_| {
            panic!("unexpected fetch")
        })
        .unwrap_err();
    assert!(err.to_string().contains("signed catalog limit"));
    assert!(!store.exists());

    // At the exact byte limit, an independent cache key is still required.
    let exact = dir.path().join("x".repeat(remaining));
    fs::DirBuilder::new().mode(0o700).create(&exact).unwrap();
    let err = selected
        .install(&Client::default(), &store, &exact, |_| {
            Ok(cache::INFO.as_bytes())
        })
        .unwrap_err();
    assert!(matches!(
        err,
        InstallError::Cache(mise_pkg_store::Error::Metadata { .. })
    ));
    assert!(exact.read_dir().unwrap().next().is_none());
    assert!(
        selected
            .install::<io::Empty>(&Client::default(), &store, Path::new("../out"), |_| panic!(
                "unexpected fetch"
            ))
            .is_err()
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn verifies_root_bytes_on_cold_and_warm_installs() {
    let shard = shard();
    let selected = selected(&shard);
    let dir = private_parent();
    let store = dir.path().join("store");
    let key = crate::narinfo_path(ROOT).unwrap();
    let client = Client::new(cache::KEY).unwrap();
    for name in ["cold-tamper", "cold", "warm-tamper", "warm"] {
        let prefix = dir.path().join(name);
        fs::DirBuilder::new().mode(0o700).create(&prefix).unwrap();
        let mut seen = Vec::new();
        let result = selected.install(&client, &store, &prefix, |path| {
            seen.push(path.to_owned());
            let bytes = if path == key {
                // Nix signatures do not cover the trailing newline.
                if name.ends_with("tamper") {
                    cache::INFO.trim_end().as_bytes().to_vec()
                } else {
                    cache::INFO.as_bytes().to_vec()
                }
            } else {
                assert_eq!(name, "cold");
                assert!(path.starts_with("nar/"));
                cache::nar()
            };
            Ok(io::Cursor::new(bytes))
        });
        assert_eq!(seen[0], key);
        assert_eq!(seen.len(), if name == "cold" { 2 } else { 1 });
        if name.ends_with("tamper") {
            let err = result.unwrap_err();
            assert!(err.to_string().contains("root narinfo does not match"));
            assert!(prefix.read_dir().unwrap().next().is_none());
        } else {
            let report = result.unwrap();
            assert_eq!(report.objects[0].source.store_path, ROOT);
            assert_eq!(fs::read(&report.objects[0].path).unwrap(), b"hello\n");
        }
    }
}
