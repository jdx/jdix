#![cfg(unix)]

mod support;
use mise_pkg_conda::{GroupLock, InstalledGroup, MaterializeError, solve_group};
use mise_pkg_core::{Availability, PackageRequest};
use rattler_conda_types::{RepoDataRecord, Subdir};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use support::{archive, archive_with_links, custom_archive};

const TARGET: Subdir = Subdir::Linux64;

fn requests() -> [PackageRequest; 1] {
    [PackageRequest {
        name: "app".into(),
        version: "*".into(),
        outputs: vec![],
    }]
}

fn record(name: &str, bytes: &[u8], depends: &[&str]) -> RepoDataRecord {
    let ext = if bytes.starts_with(b"BZ") {
        "tar.bz2"
    } else {
        "conda"
    };
    let filename = format!("{name}-1-0.{ext}");
    serde_json::from_value(json!({
        "name": name, "version": "1", "build": "0", "build_number": 0,
        "depends": depends, "subdir": "linux-64", "fn": filename,
        "url": format!("https://example.org/linux-64/{filename}"),
        "sha256": hex::encode(Sha256::digest(bytes))
    }))
    .unwrap()
}

fn solve(records: &[RepoDataRecord]) -> GroupLock {
    let Availability::Available(lock) = solve_group(&requests(), TARGET, &[], records).unwrap()
    else {
        panic!("fixture is unsolvable")
    };
    lock
}

fn single(parent: &Path, bytes: Vec<u8>) -> Result<InstalledGroup, MaterializeError> {
    let records = [record("app", &bytes, &[])];
    solve(&records).materialize(&requests(), TARGET, &[], &records, parent, |_| {
        Ok(bytes.clone())
    })
}

fn app() -> Vec<u8> {
    custom_archive(
        "app",
        &[
            ("bin/app", b"synthetic"),
            ("lib/pkgconfig/app.pc", b"prefix=/build/prefix\n"),
            (
                "info/has_prefix",
                b"/build/prefix text lib/pkgconfig/app.pc\n",
            ),
        ],
        true,
        |index, manifest| {
            index["depends"] = json!(["dep >=1"]);
            manifest["paths"][1]["prefix_placeholder"] = json!("/build/prefix");
            manifest["paths"][1]["file_mode"] = json!("text");
        },
    )
}

#[test]
fn materializes_the_full_group_and_relocates_after_verification() {
    let parent = tempfile::tempdir().unwrap();
    let app = app();
    let dep = archive("dep", &[("include/dep.h", b"header")], false);
    let records = [record("dep", &dep, &[]), record("app", &app, &["dep >=1"])];
    let lock = solve(&records);
    let installed = lock
        .materialize(&requests(), TARGET, &[], &records, parent.path(), |pkg| {
            Ok(if pkg.name == "app" {
                app.clone()
            } else {
                dep.clone()
            })
        })
        .unwrap();
    let prefix = installed.prefix;
    assert_eq!(
        fs::metadata(&prefix).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read(prefix.join("include/dep.h")).unwrap(), b"header");
    assert_eq!(fs::read(prefix.join("bin/app")).unwrap(), b"synthetic");
    assert_eq!(
        fs::metadata(prefix.join("bin/app"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_to_string(prefix.join("lib/pkgconfig/app.pc")).unwrap(),
        format!("prefix={}\n", prefix.display())
    );
    assert!(!prefix.join("info").exists());
    assert_eq!(installed.environment.runtime_dirs, [prefix.join("bin")]);
    assert_eq!(
        installed.environment.pkg_config_dirs,
        [prefix.join("lib/pkgconfig")]
    );
    assert_eq!(installed.environment.include_dirs, [prefix.join("include")]);
    assert_eq!(installed.environment.library_dirs, [prefix.join("lib")]);
    assert_eq!(installed.environment.cmake_prefixes, [prefix]);
    assert_eq!(lock, solve(&records));
}

#[test]
fn rejects_bad_lock_before_requesting_any_archive() {
    let parent = tempfile::tempdir().unwrap();
    let records = [record("app", &archive("app", &[], true), &[])];
    let mut lock = solve(&records);
    lock.packages[0].filename = "../private".into();
    assert!(matches!(
        lock.materialize(
            &requests(),
            TARGET,
            &[],
            &records,
            parent.path(),
            |_| panic!("invalid lock used")
        ),
        Err(MaterializeError::Lock(_))
    ));
    assert_eq!(parent.path().read_dir().unwrap().count(), 0);
}

#[test]
fn bad_second_archive_or_collision_rolls_back_the_entire_group() {
    let parent = tempfile::tempdir().unwrap();
    let app = app();
    let dep = archive("dep", &[("bin/app", b"conflicting")], false);
    let records = [record("dep", &dep, &[]), record("app", &app, &["dep >=1"])];
    let lock = solve(&records);
    for corrupt in [true, false] {
        let result = lock.materialize(&requests(), TARGET, &[], &records, parent.path(), |pkg| {
            if pkg.name == "app" {
                return Ok(app.clone());
            }
            Ok(if corrupt { vec![] } else { dep.clone() })
        });
        if corrupt {
            assert!(matches!(result, Err(MaterializeError::Checksum(_))));
        } else {
            assert!(
                matches!(result, Err(MaterializeError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
            );
        }
        assert_eq!(parent.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn rejects_hooks_and_python_metadata() {
    let parent = tempfile::tempdir().unwrap();
    for path in [
        "bin/.app-post-link.sh",
        "Scripts/.app-pre-unlink.bat",
        "etc/conda/activate.d/hook.sh",
        "info/link.json",
    ] {
        let bytes = archive("app", &[(path, b"inert")], true);
        assert!(
            matches!(
                single(parent.path(), bytes),
                Err(MaterializeError::Unsupported(_))
            ),
            "{path}"
        );
    }
    let bytes = custom_archive("app", &[], false, |index, _| {
        index["noarch"] = json!("python")
    });
    assert!(matches!(
        single(parent.path(), bytes),
        Err(MaterializeError::Unsupported(_))
    ));
    assert_eq!(parent.path().read_dir().unwrap().count(), 0);
}

#[test]
fn rejects_mismatched_index_manifest_and_unsupported_relocation() {
    let parent = tempfile::tempdir().unwrap();
    for case in 0..8 {
        let bytes = custom_archive("app", &[("bin/app", b"data")], false, |index, manifest| {
            let entry = &mut manifest["paths"][0];
            match case {
                0 => index["name"] = json!("wrong"),
                1 => entry["sha256"] = json!("00".repeat(32)),
                2 => entry["_path"] = json!("../outside"),
                3 => entry["size_in_bytes"] = json!(0),
                4 => entry["path_type"] = json!("softlink"),
                5 => manifest["paths"] = json!([]),
                6 => index["depends"] = json!(["undeclared"]),
                _ => {
                    entry["file_mode"] = json!("binary");
                    entry["prefix_placeholder"] = json!("data");
                }
            }
        });
        assert!(single(parent.path(), bytes).is_err(), "case {case}");
        assert_eq!(parent.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn materializes_links_listed_before_targets_in_the_archive() {
    let parent = tempfile::tempdir().unwrap();
    for modern in [true, false] {
        let bytes = archive_with_links(
            "app",
            &[("lib/libapp.so.1", b"library")],
            &[("lib/libapp.so", "libapp.so.1", b"library")],
            modern,
            |_, _| {},
        );
        let prefix = single(parent.path(), bytes).unwrap().prefix;
        let link = prefix.join("lib/libapp.so");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("libapp.so.1"));
        assert_eq!(fs::read(link).unwrap(), b"library");
    }
}

#[test]
fn rejects_unsupported_link_targets_and_rolls_back() {
    let parent = tempfile::tempdir().unwrap();
    for target in [
        "missing.so",
        "../lib/libapp.so.1",
        "/lib/libapp.so.1",
        "./libapp.so.1",
        "alias.so",
    ] {
        let bytes = archive_with_links(
            "app",
            &[("lib/libapp.so.1", b"library")],
            &[
                ("lib/libapp.so", target, b"library"),
                ("lib/alias.so", "libapp.so.1", b"library"),
            ],
            true,
            |_, _| {},
        );
        assert!(single(parent.path(), bytes).is_err(), "{target}");
        assert_eq!(parent.path().read_dir().unwrap().count(), 0, "{target}");
    }
}

#[test]
fn rejects_links_to_another_package_even_if_the_target_is_installed() {
    let parent = tempfile::tempdir().unwrap();
    let app = app();
    let dep = archive_with_links(
        "dep",
        &[],
        &[("bin/alias", "app", b"synthetic")],
        true,
        |_, _| {},
    );
    let records = [record("dep", &dep, &[]), record("app", &app, &["dep >=1"])];
    let result =
        solve(&records).materialize(&requests(), TARGET, &[], &records, parent.path(), |pkg| {
            Ok(if pkg.name == "app" {
                app.clone()
            } else {
                dep.clone()
            })
        });
    assert!(matches!(result, Err(MaterializeError::Format)));
    assert_eq!(parent.path().read_dir().unwrap().count(), 0);
}

#[test]
fn rejects_mismatched_link_metadata_and_rolls_back() {
    let parent = tempfile::tempdir().unwrap();
    for field in ["sha256", "size_in_bytes", "prefix_placeholder", "path_type"] {
        let bytes = archive_with_links(
            "app",
            &[("lib/libapp.so.1", b"library")],
            &[("lib/libapp.so", "libapp.so.1", b"library")],
            true,
            |_, manifest| {
                let link = &mut manifest["paths"][1];
                match field {
                    "sha256" => link[field] = json!("00".repeat(32)),
                    "size_in_bytes" => link[field] = json!("libapp.so.1".len()),
                    "prefix_placeholder" => {
                        link[field] = json!("/build/prefix");
                        link["file_mode"] = json!("text");
                    }
                    "path_type" => link[field] = json!("hardlink"),
                    _ => unreachable!(),
                }
            },
        );
        assert!(single(parent.path(), bytes).is_err(), "{field}");
        assert_eq!(parent.path().read_dir().unwrap().count(), 0, "{field}");
    }
}

#[test]
fn rejects_corrupt_containers_and_duplicate_paths() {
    let parent = tempfile::tempdir().unwrap();
    for modern in [true, false] {
        let mut bytes = archive("app", &[("bin/app", b"data")], modern);
        bytes.truncate(bytes.len() / 2);
        assert!(single(parent.path(), bytes).is_err());
        let bytes = archive("app", &[("bin/app", b"1"), ("bin/app", b"2")], modern);
        assert!(single(parent.path(), bytes).is_err());
        assert_eq!(parent.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn accepts_legacy_index_and_manifest_defaults_with_long_names() {
    let parent = tempfile::tempdir().unwrap();
    let long = format!("include/{}.h", "x".repeat(150));
    let bytes = custom_archive(
        "app",
        &[
            (&long, b"header"),
            ("lib/app.pc", b"/build/lib"),
            ("share/doc", b"unchanged"),
            ("info/has_prefix", b"/old text share/doc\n"),
        ],
        false,
        |index, manifest| {
            index.as_object_mut().unwrap().remove("subdir");
            for entry in manifest["paths"].as_array_mut().unwrap() {
                entry.as_object_mut().unwrap().remove("path_type");
            }
            manifest["paths"][1]["prefix_placeholder"] = json!("/build");
            manifest["paths"][2]["file_mode"] = json!("text");
            manifest["paths"][2]["prefix_placeholder"] = json!("");
        },
    );
    let prefix = single(parent.path(), bytes).unwrap().prefix;
    assert_eq!(fs::read(prefix.join(long)).unwrap(), b"header");
    assert_eq!(
        fs::read_to_string(prefix.join("lib/app.pc")).unwrap(),
        format!("{}/lib", prefix.display())
    );
    assert_eq!(fs::read(prefix.join("share/doc")).unwrap(), b"unchanged");
}

#[test]
fn rejects_conflicting_or_missing_required_subdir() {
    let parent = tempfile::tempdir().unwrap();
    for version in [1, 2] {
        let bytes = custom_archive("app", &[], true, |index, _| {
            index["schema_version"] = json!(version);
            if version == 1 {
                index["subdir"] = json!("osx-64");
            } else {
                index.as_object_mut().unwrap().remove("subdir");
            }
        });
        assert!(matches!(
            single(parent.path(), bytes),
            Err(MaterializeError::Format)
        ));
    }
}
