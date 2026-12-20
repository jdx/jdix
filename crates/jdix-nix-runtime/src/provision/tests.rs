use super::*;
use lzma_rust2::{XzOptions, XzWriter};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Barrier;
use tar::{EntryType, Header};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn archive(link: &str, extra: Option<(&str, EntryType)>) -> Vec<u8> {
    let mut tar = tar::Builder::new(XzWriter::new(Vec::new(), XzOptions::with_preset(0)).unwrap());
    let mut append = |name: &str, kind: EntryType, mode, data: &str| {
        let mut header = Header::new_gnu();
        header.set_mode(mode);
        header.set_entry_type(kind);
        let path = format!("nix-{VERSION}-test/{name}");
        // Set raw bytes so the negative fixture can contain "..".
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        if kind == EntryType::Symlink {
            header.set_link_name(link).unwrap();
        }
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append(&header, data.as_bytes()).unwrap();
    };
    append("install", EntryType::Regular, 0o755, "never execute");
    append("store/bin", EntryType::Directory, 0o755, "");
    append("store/bin/nix", EntryType::Regular, 0o755, "fake nix");
    append("store/lib", EntryType::Regular, 0o644, "fake lib");
    append("store/bin/link", EntryType::Symlink, 0o777, "");
    if let Some((path, kind)) = extra {
        append(path, kind, 0o644, "");
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn fixture(digest: &str, size: usize) -> Release<'_> {
    Release {
        system: "test",
        archive_sha256: digest,
        size,
        store_sha256: "26182302ed34e2eb64475045228b5a86537882ab4ce0eb1f7a296311c9f475d2",
        executable: "bin/nix",
    }
}

fn offline(_: &str) -> io::Result<File> {
    panic!("unexpected fetch")
}

#[test]
fn cold_and_offline_runtime_use_only_private_store() {
    let root = temp();
    let cache = root.path().join("cache");
    let bytes = archive("../lib", None);
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let pin = fixture(&digest, bytes.len());
    let runtime = pin
        .provision(&cache, |url| {
            assert_eq!(
                url,
                "https://releases.nixos.org/nix/nix-2.36.0/nix-2.36.0-test.tar.xz"
            );
            Ok(&bytes[..])
        })
        .unwrap();
    let dest = cache.join(&digest);
    assert!(!dest.join("install").exists());
    assert_eq!(runtime.runtime_store, Some(dest.join("store")));
    assert_eq!(runtime.executable, dest.join("store/bin/nix"));
    assert_eq!(fs::read(dest.join("store/bin/link")).unwrap(), b"fake lib");
    assert_eq!(
        pin.provision(&cache, offline).unwrap().executable,
        runtime.executable
    );
}

#[test]
fn wrong_or_incomplete_download_never_reaches_extraction() {
    let cache = temp();
    let pin = fixture("wrong", 4);
    for bytes in ["bad", "junk", "longer"] {
        let error = pin
            .provision(cache.path(), |_| Ok(bytes.as_bytes()))
            .err()
            .unwrap();
        assert!(error.to_string().contains("SHA-256"));
    }
    assert!(
        pin.provision(cache.path(), |_| -> io::Result<File> {
            Err(Error::other("offline"))
        })
        .is_err()
    );
    assert_eq!(cache.path().read_dir().unwrap().count(), 0);
}

#[test]
fn damaged_installations_are_never_reused_or_overwritten() {
    let bytes = archive("../lib", None);
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let pin = fixture(&digest, bytes.len());
    for damage in [
        "lib", "bin/nix", "bin/link", "receipt", "mode", "extra", "hardlink", "store",
    ] {
        let cache = temp();
        pin.provision(cache.path(), |_| Ok(&bytes[..])).unwrap();
        let dest = cache.path().join(&digest);
        let store = dest.join("store");
        let lib = store.join("lib");
        match damage {
            "receipt" => {
                let receipt = dest.join("receipt.json");
                let mut data = fs::read(&receipt).unwrap();
                data[1] ^= 1;
                fs::remove_file(&receipt).unwrap();
                create_file(&receipt, 0o400)
                    .unwrap()
                    .write_all(&data)
                    .unwrap();
            }
            "mode" => fs::set_permissions(lib, fs::Permissions::from_mode(0o600)).unwrap(),
            "extra" => {
                create_file(&store.join("other"), 0o400).unwrap();
            }
            "hardlink" => fs::hard_link(lib, dest.join("alias")).unwrap(),
            "bin/link" => {
                fs::remove_file(store.join(damage)).unwrap();
                symlink("nix", store.join(damage)).unwrap();
            }
            "store" => {
                fs::rename(&store, dest.join("other")).unwrap();
                symlink("other", &store).unwrap();
            }
            path => {
                let file = store.join(path);
                let mode = file.metadata().unwrap().mode() & 0o777;
                fs::remove_file(&file).unwrap();
                create_file(&file, mode)
                    .unwrap()
                    .write_all(b"changed!")
                    .unwrap();
            }
        }
        assert!(pin.provision(cache.path(), offline).is_err(), "{damage}");
        assert!(dest.exists());
    }
}

#[test]
fn reject_unsafe_cache_and_ancestors_before_fetch() {
    let root = temp();
    let path = root.path();
    let pin = fixture("hash", 0);
    symlink(path, path.join("link")).unwrap();
    fs::create_dir(path.join("shared")).unwrap();
    fs::set_permissions(path.join("shared"), fs::Permissions::from_mode(0o777)).unwrap();
    for cache in ["link/", "link/new", "shared", "shared/new", "nested/../new"] {
        assert!(pin.provision(&path.join(cache), offline).is_err());
    }
    assert!(!path.join("new").exists());
    assert!(!path.join("shared/new").exists());
    symlink(path, path.join("hash")).unwrap();
    assert!(pin.provision(path, offline).is_err());
}

#[test]
fn refuse_unsupported_entries_and_clean_failed_staging() {
    for (link, extra) in [
        ("/etc/passwd", None),
        ("../../outside", None),
        ("../lib", Some(("store/../../escape", EntryType::Regular))),
        ("../lib", Some(("store/bin/link/sub", EntryType::Regular))),
        ("../lib", Some(("store/hard", EntryType::Link))),
        ("../lib", Some(("store/lib", EntryType::Regular))),
        ("../lib", Some(("store/device", EntryType::Char))),
        ("../lib", Some(("store/unpinned", EntryType::Regular))),
    ] {
        let cache = temp();
        let bytes = archive(link, extra);
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let pin = fixture(&digest, bytes.len());
        assert!(pin.provision(cache.path(), |_| Ok(&bytes[..])).is_err());
        assert_eq!(cache.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn concurrent_installers_share_one_verified_tree() {
    let root = temp();
    let cache = root.path().join("cache");
    let bytes = archive("../lib", None);
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let pin = fixture(&digest, bytes.len());
    let barrier = Barrier::new(2);
    let install = || {
        pin.provision(&cache, |_| {
            barrier.wait();
            Ok(&bytes[..])
        })
        .unwrap()
        .executable
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(install);
        assert_eq!(install(), first.join().unwrap());
    });
    assert_eq!(cache.read_dir().unwrap().count(), 1);
}

#[test]
#[ignore = "requires MISE_PKG_TEST_NIX_ARCHIVES containing both official Linux tarballs"]
fn verify_both_platform_pins_without_execution() {
    let archives =
        std::path::PathBuf::from(std::env::var_os("MISE_PKG_TEST_NIX_ARCHIVES").unwrap());
    let cache = temp();
    for release in [X86_64, AARCH64] {
        release
            .provision(cache.path(), |url| {
                File::open(archives.join(url.rsplit('/').next().unwrap()))
            })
            .unwrap();
        release.provision(cache.path(), offline).unwrap();
    }
}
