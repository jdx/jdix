#![cfg(any(target_os = "linux", target_os = "macos"))]

use flate2::{Compression, write::GzEncoder};
use mise_pkg_brew::{Bottle, Cellar};
use mise_pkg_core::PackageEnvironment;
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path};
use tar::{Builder, EntryType, Header};
use tempfile::tempdir;

const TAG: &str = "x86_64_linux";
const PC_BODY: &str = "Name: zlib
Description: Synthetic compression library
Version: 1.4
Libs: -L${prefix}/lib -lz
Cflags: -I${prefix}/include
";

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn append_file(builder: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, content: &[u8]) {
    let mut header = Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, path, content).unwrap();
}

fn archive(target: &str) -> Vec<u8> {
    archive_with_extra("zlib", target, None)
}

fn archive_with_extra(formula: &str, target: &str, extra: Option<&str>) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    append_file(
        &mut builder,
        &format!("{formula}/1.4/include/zlib.h"),
        b"header\n",
    );
    append_file(
        &mut builder,
        &format!("{formula}/1.4/lib/pkgconfig/zlib.pc"),
        format!("prefix=@@HOMEBREW_PREFIX@@/opt/{formula}\n{PC_BODY}").as_bytes(),
    );
    append_file(
        &mut builder,
        &format!("{formula}/1.4/lib/libz.a"),
        b"static library\n",
    );
    for (name, target) in [("libchain.a", "libalias.a"), ("libalias.a", target)] {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name(target).unwrap();
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("{formula}/1.4/lib/{name}"),
                io::empty(),
            )
            .unwrap();
    }
    if let Some(path) = extra {
        append_file(&mut builder, path, b"extra");
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn manifest(archive: &[u8], runtime_dependencies: &[&str], glibc: &str) -> Vec<u8> {
    let tab = serde_json::json!({
        "arch": "x86_64",
        "runtime_dependencies": runtime_dependencies,
        "binary_relocation_files": [],
        "linkage_files": [],
        "changed_files": ["lib/pkgconfig/zlib.pc"]
    });
    serde_json::to_vec(&serde_json::json!({
        "annotations": {
            "org.opencontainers.image.title": "zlib",
            "org.opencontainers.image.version": "1.4",
            "org.opencontainers.image.ref.name": "1.4"
        },
        "manifests": [{
            "platform": {"os": "linux", "architecture": "amd64"},
            "annotations": {
                "org.opencontainers.image.ref.name": format!("1.4.{TAG}"),
                "sh.brew.bottle.digest": sha256(archive),
                "sh.brew.bottle.size": archive.len().to_string(),
                "sh.brew.bottle.glibc.version": glibc,
                "sh.brew.bottle.cpu.variant": "core2",
                "sh.brew.tab": serde_json::to_string(&tab).unwrap()
            }
        }]
    }))
    .unwrap()
}

fn bottle(archive: &[u8]) -> Bottle {
    Bottle {
        name: "zlib".into(),
        version: "1.4".into(),
        revision: 0,
        rebuild: 0,
        tag: TAG.into(),
        url: format!(
            "https://ghcr.io/v2/homebrew/core/zlib/blobs/sha256:{}",
            sha256(archive)
        ),
        sha256: sha256(archive),
        cellar: Cellar::Any,
        dependencies: vec![],
    }
}

fn secure_prefix(parent: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    parent.join("private")
}

#[test]
fn installs_verified_bottle_into_private_prefix_and_reports_environment() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let bottle = bottle(&archive);

    let installed = bottle
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap();
    assert_eq!(installed.prefix, prefix);
    let opt = prefix.join("opt/zlib");
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [
        (dir.path().join(".mise-pkg-brew.lock"), 0o600),
        (prefix.clone(), 0o700),
        (opt.join("include"), 0o700),
        (opt.join("include/zlib.h"), 0o600),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    // A second call must be able to reopen the lock.
    bottle
        .install_linux_x86_64(
            &sha256(&manifest),
            &manifest,
            &archive,
            (2, 39),
            &dir.path().join("other"),
        )
        .unwrap();
    assert_eq!(
        fs::read_link(opt.join("lib/libalias.a")).unwrap(),
        Path::new("libz.a")
    );
    assert_eq!(
        fs::read(opt.join("lib/libchain.a")).unwrap(),
        b"static library\n"
    );
    assert_eq!(fs::read(opt.join("include/zlib.h")).unwrap(), b"header\n");
    assert_eq!(
        fs::read(opt.join("lib/libz.a")).unwrap(),
        b"static library\n"
    );
    assert_eq!(
        fs::read_to_string(opt.join("lib/pkgconfig/zlib.pc")).unwrap(),
        format!("prefix=${{pcfiledir}}/../..\n{PC_BODY}")
    );
    assert_eq!(
        installed.environment,
        PackageEnvironment {
            include_dirs: vec![opt.join("include")],
            library_dirs: vec![opt.join("lib")],
            pkg_config_dirs: vec![opt.join("lib/pkgconfig")],
            cmake_prefixes: vec![opt.clone()],
            runtime_dirs: vec![opt.join("lib")],
        }
    );
}

#[test]
fn refuses_an_existing_empty_prefix() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    fs::create_dir(&prefix).unwrap();
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let err = bottle(&archive)
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_dir(&prefix).unwrap().count(), 0);
}

#[test]
fn refuses_existing_prefix_without_touching_it() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    fs::create_dir(&prefix).unwrap();
    fs::write(prefix.join("keep"), b"existing").unwrap();
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let bottle = bottle(&archive);
    assert!(
        bottle
            .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
            .is_err()
    );
    assert_eq!(fs::read(prefix.join("keep")).unwrap(), b"existing");
    assert!(!prefix.join("opt/zlib/include/zlib.h").exists());
}

#[test]
fn rejects_tampered_manifest_and_archive() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let bottle = bottle(&archive);
    let mut tampered_manifest = manifest.clone();
    tampered_manifest.push(b' ');
    assert!(
        bottle
            .install_linux_x86_64(
                &sha256(&manifest),
                &tampered_manifest,
                &archive,
                (2, 39),
                &prefix
            )
            .is_err()
    );
    assert!(!prefix.exists());

    let mut tampered_archive = archive.clone();
    tampered_archive[4] ^= 1;
    assert!(
        bottle
            .install_linux_x86_64(
                &sha256(&manifest),
                &manifest,
                &tampered_archive,
                (2, 39),
                &prefix
            )
            .is_err()
    );
    assert!(!prefix.exists());
}

#[test]
fn rejects_untrusted_symlink_target() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    for target in [
        "../../../../outside",
        "libchain.a",
        "libalias.a",
        "missing",
        "pkgconfig",
    ] {
        let archive = archive(target);
        let manifest = manifest(&archive, &[], "2.39");
        let bottle = bottle(&archive);
        assert!(
            bottle
                .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
                .is_err()
        );
        assert!(!prefix.exists());
    }
}

#[test]
fn rejects_bottle_for_newer_glibc() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let bottle = bottle(&archive);
    assert!(
        bottle
            .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 38), &prefix)
            .is_err()
    );
    assert!(!prefix.exists());
}

#[test]
fn rejects_unplanned_runtime_dependencies() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &["openssl@3"], "2.39");
    let bottle = bottle(&archive);
    assert!(
        bottle
            .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
            .is_err()
    );
    assert!(!prefix.exists());
}

#[test]
fn verifies_oci_binding_even_when_both_inputs_match_their_pins() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let mut index: serde_json::Value =
        serde_json::from_slice(&manifest(&archive, &[], "2.39")).unwrap();
    index["manifests"][0]["annotations"]["sh.brew.bottle.digest"] = "a".repeat(64).into();
    let manifest = serde_json::to_vec(&index).unwrap();
    let bottle = bottle(&archive);
    let err = bottle
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap_err();
    assert!(err.to_string().contains("OCI bottle"));
    assert!(!prefix.exists());
}

#[test]
fn rejects_wrong_keg_and_trailing_gzip_data_without_leaving_a_stage() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    append_file(&mut builder, "other/1.4/include/zlib.h", b"header");
    let wrong = builder.into_inner().unwrap().finish().unwrap();
    let mut trailing = archive("libz.a");
    trailing.extend_from_slice(&wrong);
    for archive in [wrong, trailing] {
        let manifest = manifest(&archive, &[], "2.39");
        let bottle = bottle(&archive);
        assert!(
            bottle
                .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
                .is_err()
        );
        let remaining: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(remaining, [".mise-pkg-brew.lock"]);
    }
}

#[test]
fn rejects_ambiguous_discovery_paths_before_publication() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    let bottle = bottle(&archive);
    for name in ["one:two", "one;two"] {
        let path = prefix.with_file_name(name);
        assert!(
            bottle
                .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &path)
                .is_err()
        );
        assert!(!path.exists());
    }
}

#[test]
fn case_distinct_directories_are_preserved_or_rejected() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    fs::create_dir(dir.path().join("probe")).unwrap();
    let insensitive = dir.path().join("PROBE").exists();
    let archive = archive_with_extra("zlib", "libz.a", Some("zlib/1.4/Include/other.h"));
    let manifest = manifest(&archive, &[], "2.39");
    let result = bottle(&archive).install_linux_x86_64(
        &sha256(&manifest),
        &manifest,
        &archive,
        (2, 39),
        &prefix,
    );
    if insensitive {
        assert!(result.is_err());
        assert!(!prefix.exists());
    } else {
        result.unwrap();
        assert!(prefix.join("opt/zlib/Include/other.h").is_file());
        assert!(!prefix.join("opt/zlib/include/other.h").exists());
    }
}

#[test]
fn retry_reclaims_empty_and_marked_stages() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let empty = dir.path().join(".mise-pkg-brew-stage-1111111111111111");
    fs::create_dir(&empty).unwrap();
    let interrupted = dir.path().join(".mise-pkg-brew-stage-0123456789abcdef");
    fs::create_dir_all(interrupted.join("payload/Cellar")).unwrap();
    fs::create_dir(interrupted.join(".mise-pkg-brew-owner-0123456789abcdef")).unwrap();
    let marked = dir.path().join(".mise-pkg-brew-stage-2222222222222222");
    fs::create_dir_all(marked.join(".mise-pkg-brew-owner-2222222222222222")).unwrap();
    let unrelated = dir.path().join(".mise-pkg-brew-stage-ffffffffffffffff");
    fs::create_dir(&unrelated).unwrap();
    fs::create_dir(unrelated.join(".mise-pkg-brew-owner-0123456789abcdef")).unwrap();
    fs::create_dir(unrelated.join("payload")).unwrap();
    fs::write(unrelated.join("keep"), "data").unwrap();
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    bottle(&archive)
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap();
    assert!(!empty.exists());
    assert!(!interrupted.exists());
    assert!(!marked.exists());
    assert!(unrelated.join("payload").exists());
    assert!(unrelated.join("keep").is_file());
}

#[test]
fn refuses_a_symlink_in_place_of_the_lock() {
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let other = dir.path().join("other");
    fs::write(&other, b"preserve").unwrap();
    std::os::unix::fs::symlink(&other, dir.path().join(".mise-pkg-brew.lock")).unwrap();
    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    assert!(
        bottle(&archive)
            .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
            .is_err()
    );
    assert!(!prefix.exists());
    assert_eq!(fs::read(&other).unwrap(), b"preserve");
}

#[test]
fn planner_identity_and_ghcr_path_survive_private_install() {
    use mise_pkg_brew::Index;
    use mise_pkg_core::{Availability, PackageRequest};
    let formula = "example+@1";
    let archive = archive_with_extra(formula, "libz.a", None);
    let digest = sha256(&archive);
    let mut oci: serde_json::Value =
        serde_json::from_slice(&manifest(&archive, &[], "2.39")).unwrap();
    oci["annotations"]["org.opencontainers.image.title"] = formula.into();
    let manifest = serde_json::to_vec(&oci).unwrap();
    let entry = serde_json::json!({
        "name": formula,
        "versions": {"stable": "1.4"},
        "revision": 0,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": [],
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {
            "rebuild": 0,
            "files": {(TAG): {
                "cellar": ":any",
                "url": format!("https://ghcr.io/v2/homebrew/core/examplex/1/blobs/sha256:{digest}"),
                "sha256": digest
            }}
        }}
    });
    let index = Index::from_reader(serde_json::to_vec(&[entry]).unwrap().as_slice()).unwrap();
    let request = PackageRequest {
        name: formula.into(),
        version: "latest".into(),
        outputs: vec![],
    };
    let Availability::Available(plan) = index.plan(TAG, &[request]).unwrap() else {
        panic!("expected a bottle plan")
    };
    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    plan[0]
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap();
    assert_eq!(
        fs::read_link(prefix.join("opt/example+@1")).unwrap(),
        Path::new("../Cellar/example+@1/1.4")
    );
    assert!(prefix.join("opt/example+@1/include/zlib.h").is_file());
}

#[test]
fn retry_recovers_unreadable_payload_directories_without_following_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempdir().unwrap();
    let prefix = secure_prefix(dir.path());
    let stage = dir.path().join(".mise-pkg-brew-stage-0123456789abcdef");
    fs::create_dir_all(stage.join(".mise-pkg-brew-owner-0123456789abcdef")).unwrap();
    let payload = stage.join("payload");
    let nested = payload.join("Cellar");
    fs::create_dir_all(&nested).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
    symlink(&outside, nested.join("link")).unwrap();
    for path in [&nested, &payload] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }

    let archive = archive("libz.a");
    let manifest = manifest(&archive, &[], "2.39");
    bottle(&archive)
        .install_linux_x86_64(&sha256(&manifest), &manifest, &archive, (2, 39), &prefix)
        .unwrap();
    assert!(!stage.exists());
    assert_eq!(
        fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o500
    );
}

#[path = "install/pair.rs"]
mod pair;

fn formula(bottle: &Bottle) -> serde_json::Value {
    serde_json::json!({
        "name": bottle.name,
        "versions": {"stable": bottle.version},
        "revision": bottle.revision,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": bottle.dependencies,
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {
            "rebuild": bottle.rebuild,
            "files": {(TAG): {
                "cellar": match bottle.cellar {
                    Cellar::Any => ":any",
                    Cellar::AnySkipRelocation => ":any_skip_relocation",
                },
                "url": bottle.url,
                "sha256": bottle.sha256
            }}
        }}
    })
}

fn request(name: &str) -> mise_pkg_core::PackageRequest {
    mise_pkg_core::PackageRequest {
        name: name.into(),
        version: "*".into(),
        outputs: vec![],
    }
}

#[test]
fn replays_metadata_before_install_and_rejects_drift() {
    use mise_pkg_brew::{GroupLock, Index, PinnedManifest};
    use mise_pkg_core::Availability;

    let archive = archive("libz.a");
    let expected = bottle(&archive);
    let bytes = manifest(&archive, &[], "2.39");
    let digest = sha256(&bytes);
    let pinned = |_: &Bottle| {
        Ok(PinnedManifest {
            sha256: &digest,
            bytes: &bytes,
        })
    };
    let requests = [request("zlib")];
    let index = Index::from_reader(
        serde_json::to_vec(&[formula(&expected)])
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let Availability::Available(lock) =
        index.lock_linux_x86_64(&requests, (2, 39), pinned).unwrap()
    else {
        panic!("expected a metadata lock")
    };
    let json = serde_json::to_string(&lock).unwrap();
    assert!(!json.contains("https://"));
    let lock: GroupLock = serde_json::from_str(&json).unwrap();
    let verify = |lock: &GroupLock| lock.verify_linux_x86_64(&index, &requests, (2, 39), pinned);
    let plan = verify(&lock).unwrap();
    assert_eq!(plan, [expected]);
    let dir = tempdir().unwrap();
    plan[0]
        .install_linux_x86_64(
            &lock.bottles[0].manifest_sha256,
            &bytes,
            &archive,
            (2, 39),
            &secure_prefix(dir.path()),
        )
        .unwrap();

    for key in ["name", "version", "sha256", "manifest_sha256"] {
        let mut changed = serde_json::to_value(&lock).unwrap();
        changed["bottles"][0][key] = "b".repeat(64).into();
        assert!(
            verify(&serde_json::from_value(changed).unwrap()).is_err(),
            "{key}"
        );
    }
    // An older target makes a fresh lock unsupported, but a pinned group fails.
    let Availability::Unsupported(reason) =
        index.lock_linux_x86_64(&requests, (2, 38), pinned).unwrap()
    else {
        panic!("expected an unsupported target")
    };
    assert_eq!(reason, "bottle requires glibc 2.39");
    assert!(
        lock.verify_linux_x86_64(&index, &requests, (2, 38), pinned)
            .is_err()
    );
    let mut changed = requests.clone();
    changed[0].version = "1.5".into();
    assert!(
        lock.verify_linux_x86_64(&index, &changed, (2, 39), pinned)
            .is_err()
    );
    assert!(
        lock.verify_linux_x86_64(&index, &requests, (2, 39), |_| Err(io::Error::other(
            "unavailable"
        )))
        .is_err()
    );
}

#[test]
fn metadata_lock_requires_a_trusted_manifest_and_bounded_archive() {
    use mise_pkg_brew::{Index, PinnedManifest};
    let payload = b"no archive required";
    let bottle = bottle(payload);
    let bytes = manifest(payload, &[], "2.39");
    let index =
        Index::from_reader(serde_json::to_vec(&[formula(&bottle)]).unwrap().as_slice()).unwrap();
    let lock = |sha256: &str, bytes: &[u8]| {
        index.lock_linux_x86_64(&[request("zlib")], (2, 39), |_| {
            Ok(PinnedManifest { sha256, bytes })
        })
    };
    assert!(lock(&"0".repeat(64), &bytes).is_err());
    assert!(lock(&sha256(&bytes), &bytes).is_ok());
    // Invalid metadata is an error even when the bottle needs a newer glibc.
    let mismatched = manifest(payload, &["other"], "2.40");
    assert!(lock(&sha256(&mismatched), &mismatched).is_err());
    let newer = manifest(payload, &[], "2.40");
    assert!(matches!(
        lock(&sha256(&newer), &newer).unwrap(),
        mise_pkg_core::Availability::Unsupported(_)
    ));
    // An unauthenticated glibc requirement is an error, never unsupported.
    let newer = manifest(payload, &[], "2.40");
    assert!(lock(&"0".repeat(64), &newer).is_err());
    // Errors from the caller's lookup never become unsupported.
    assert!(
        index
            .lock_linux_x86_64(&[request("zlib")], (2, 39), |_| Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bottle requires glibc 2.40"
            )))
            .is_err()
    );
    let mut invalid = formula(&bottle);
    invalid["versions"]["stable"] = "../other".into();
    let invalid = Index::from_reader(serde_json::to_vec(&[invalid]).unwrap().as_slice()).unwrap();
    assert!(
        invalid
            .lock_linux_x86_64(&[request("zlib")], (2, 39), |_| panic!(
                "unsafe version in lookup"
            ))
            .is_err()
    );
    for size in ["0", "67108865"] {
        let mut bad: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        bad["manifests"][0]["annotations"]["sh.brew.bottle.size"] = size.into();
        let bad = serde_json::to_vec(&bad).unwrap();
        assert!(lock(&sha256(&bad), &bad).is_err());
    }
}

#[test]
fn receipt_checks_the_locked_tree_offline_after_interrupted_publication() {
    use mise_pkg_brew::{Index, PinnedManifest};
    use mise_pkg_core::Availability;
    let archive = archive("libz.a");
    let bytes = manifest(&archive, &[], "2.39");
    let digest = sha256(&bytes);
    let pin = |_: &Bottle| {
        Ok(PinnedManifest {
            sha256: &digest,
            bytes: &bytes,
        })
    };
    let requests = [request("zlib")];
    let index = Index::from_reader(
        serde_json::to_vec(&[formula(&bottle(&archive))])
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let glibc = (2, 39);
    let Availability::Available(lock) = index.lock_linux_x86_64(&requests, glibc, pin).unwrap()
    else {
        panic!()
    };
    let dir = tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let prefix = secure_prefix(&parent);
    let install = |prefix: &Path| {
        lock.install_linux_x86_64(&index, &requests, glibc, pin, |_| Ok(&archive), prefix)
    };
    for bad in [
        "./alias",
        "private/",
        "$ORIGIN",
        "list:path",
        ".mise-pkg-brew.lock",
    ] {
        assert!(install(&parent.join(bad)).is_err());
    }
    let stage = parent.join(".mise-pkg-brew-stage-0123456789abcdef");
    fs::create_dir_all(stage.join("payload")).unwrap();
    fs::create_dir(stage.join(".mise-pkg-brew-owner-0123456789abcdef")).unwrap();
    let receipt = ".mise-pkg-brew-receipt.json";
    fs::write(stage.join("payload").join(receipt), b"{").unwrap();
    let digest = install(&prefix).unwrap();
    assert!(!stage.exists());
    assert!(install(&prefix).is_err());
    let validate = || lock.validate_linux_x86_64(glibc, &prefix, &digest);
    validate().unwrap();
    assert!(
        lock.validate_linux_x86_64((2, 38), &prefix, &digest)
            .is_err()
    );
    assert!(lock.validate_linux_x86_64(glibc, &prefix, "wrong").is_err());
    let mut wrong = lock.clone();
    wrong.bottles[0].version = "2".into();
    assert!(
        wrong
            .validate_linux_x86_64(glibc, &prefix, &digest)
            .is_err()
    );
    let library = prefix.join("Cellar/zlib/1.4/lib/libz.a");
    let original = fs::read(&library).unwrap();
    fs::write(&library, vec![0; original.len()]).unwrap();
    assert!(validate().is_err());
    fs::write(&library, original).unwrap();
    let extra = prefix.join("extra");
    std::os::unix::fs::symlink(&parent, &extra).unwrap();
    assert!(validate().is_err());
    fs::remove_file(extra).unwrap();
    validate().unwrap();
    let path = prefix.join(receipt);
    let saved = fs::read(&path).unwrap();
    assert_eq!(sha256(&saved), digest);
    fs::write(&path, b"{").unwrap();
    assert!(validate().is_err());
    fs::remove_file(&path).unwrap();
    let outside = parent.join("outside");
    fs::write(&outside, saved).unwrap();
    std::os::unix::fs::symlink(outside, path).unwrap();
    assert!(validate().is_err());
}
