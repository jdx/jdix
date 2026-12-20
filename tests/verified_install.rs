#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_lib::nix::{Client, InstallError, install};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::Path;

const ROOT: &str = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";

// Keep the canonical prefix short even on macOS, where /tmp is a symlink.
fn private_parent() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)
}

#[test]
fn aliases_cannot_write_into_the_reserved_prefix() -> io::Result<()> {
    let dir = private_parent()?;
    let parent = dir.path().canonicalize()?;
    let prefix = parent.join("out");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    symlink(&prefix, parent.join("alias"))?;
    for store in [
        parent.join("alias/cache"),
        parent.join("alias"),
        parent.join("out/../out/cache"),
        parent.join("@"),
        parent.join("@abc"),
        parent.join(".mise-pkg-install-1-2"),
    ] {
        let result = install::<io::Empty>(&Client::default(), ROOT, &store, &prefix, |_| {
            panic!("unexpected fetch")
        });
        assert!(
            matches!(result, Err(InstallError::Local(e)) if e.kind()==io::ErrorKind::InvalidInput)
        );
        assert!(prefix.read_dir()?.next().is_none());
    }
    Ok(())
}

#[test]
fn invalid_metadata_and_archives_never_publish() -> io::Result<()> {
    let dir = private_parent()?;
    let parent = dir.path().canonicalize()?;
    let prefix = parent.join("out");
    let store = parent.join("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    for tamper_metadata in [true, false] {
        let mut fetched_archive = false;
        let err = install(&Client::default(), ROOT, &store, &prefix, |key| {
            if key.ends_with(".narinfo") {
                let mut text =
                    fs::read_to_string(Path::new("tests/fixtures/jq-1.8.2/cache").join(key))?;
                if tamper_metadata {
                    text = text.replace("NarSize: 35680", "NarSize: 35681");
                }
                Ok(Cursor::new(text.into_bytes()))
            } else {
                fetched_archive = true;
                Ok(Cursor::new(b"truncated".to_vec()))
            }
        })
        .unwrap_err();
        assert!(matches!(err, InstallError::Cache(_)));
        assert_eq!(fetched_archive, !tamper_metadata);
        assert!(prefix.read_dir()?.next().is_none());
        if store.exists() {
            assert!(store.read_dir()?.next().is_none());
        }
    }
    Ok(())
}

// A synthetic regular-file NAR containing its own store path. The signature
// covers the fingerprint with one self-reference, using the Ed25519 test
// seed 00 01 ... 1f. Neither Nix nor external cache access is required.
const PROBE: &str = "/nix/store/00000000000000000000000000000000-probe";
const KEY: &str = "test:A6EHv/POEL4dcN0Y50vAmWfk1jCbpQ1fHdyGZBJVMbg=";

fn fixture(key: &str) -> io::Result<Cursor<Vec<u8>>> {
    const HASH: &str = "02x4y9cds3nc7zbq8k3f0vpycqjfrwpfcv64s5hsd3c64dy6cqz7";
    let name = PROBE.strip_prefix("/nix/store/").unwrap();
    if key == "00000000000000000000000000000000.narinfo" {
        let info = format!(
            "StorePath: {PROBE}\nNarHash: sha256:{HASH}\nNarSize: 168\n\
             References: {name}\nFileSize: 168\nFileHash: sha256:{HASH}\n\
             Compression: none\nURL: nar/{HASH}.nar\n\
             Sig: test:iDytwXP5wXelQ06vSE87wE7Rv76jNrAODM2ZWRvnjOvKvvd2yjdMcJOQIjpQxJiT4ySDFFjBZrBixZ5e6PTPDA==\n"
        );
        return Ok(Cursor::new(info.into_bytes()));
    }
    assert_eq!(key, format!("nar/{HASH}.nar"));
    let mut bytes = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        PROBE,
        ")",
    ] {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    Ok(Cursor::new(bytes))
}

#[test]
fn failed_relocation_leaves_verified_input_for_atomic_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = private_parent()?;
    let parent = dir.path();
    let store = parent.join("store");
    let long = parent.join("too-long-for-a-fixed-width-store-reference");
    let client = Client::new(KEY)?;
    fs::DirBuilder::new().mode(0o700).create(&long)?;
    let err = install(&client, PROBE, &store, &long, fixture).unwrap_err();
    assert!(matches!(err, InstallError::Local(e) if e.kind() == io::ErrorKind::Unsupported));
    assert!(long.read_dir()?.next().is_none());
    assert_eq!(parent.read_dir()?.count(), 2, "staging directory leaked");

    let original = store.join(PROBE.strip_prefix("/nix/store/").unwrap());
    assert_eq!(fs::read_to_string(&original)?, PROBE);
    let prefix = parent.join("東京");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let before = prefix.metadata()?.ino();
    let report = install(&client, PROBE, &store, &prefix, |key| {
        assert!(key.ends_with(".narinfo"), "unexpected archive request");
        assert!(prefix.read_dir()?.next().is_none());
        fixture(key)
    })?;
    assert_ne!(before, prefix.metadata()?.ino());
    assert_eq!(prefix.metadata()?.mode() & 0o777, 0o700);
    assert_eq!(report.objects.len(), 1);
    let published = &report.objects[0];
    assert_eq!(published.source.store_path, PROBE);
    assert_eq!(published.path.parent(), Some(prefix.as_path()));
    assert_eq!(
        fs::read(&published.path)?,
        published.path.as_os_str().as_encoded_bytes()
    );
    assert_eq!(fs::read_to_string(original)?, PROBE);
    assert_eq!(report.text_files_changed, 1);
    Ok(())
}

#[test]
fn unsafe_or_occupied_directories_fail_before_fetch() -> io::Result<()> {
    let dir = private_parent()?;
    let parent = dir.path();
    let store = parent.join("store");
    let prefix = parent.join("p");
    let reject = || {
        let failure = install::<io::Empty>(&Client::default(), ROOT, &store, &prefix, |_| {
            panic!("unexpected fetch")
        });
        assert!(matches!(failure, Err(InstallError::Local(_))));
    };
    fs::create_dir(&prefix)?;
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o755))?;
    reject();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o777))?;
    reject();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o1777))?;
    reject();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    fs::write(prefix.join("keep"), b"data")?;
    reject();
    assert_eq!(fs::read(prefix.join("keep"))?, b"data");
    assert!(!store.exists());
    Ok(())
}

#[test]
fn publication_refuses_a_replaced_reservation() -> Result<(), Box<dyn std::error::Error>> {
    let dir = private_parent()?;
    let parent = dir.path();
    let prefix = parent.join("p");
    let store = parent.join("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let result = install(&Client::new(KEY)?, PROBE, &store, &prefix, |key| {
        if key.starts_with("nar/") {
            fs::rename(&prefix, parent.join("moved"))?;
            fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        }
        fixture(key)
    });
    assert!(
        matches!(result, Err(InstallError::Local(e)) if e.kind() == io::ErrorKind::InvalidInput)
    );
    assert!(prefix.read_dir()?.next().is_none());
    assert_eq!(parent.read_dir()?.count(), 3);
    Ok(())
}
