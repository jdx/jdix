#[path = "source/copied_directory.rs"]
mod copied_directory;
#[path = "source/filtered.rs"]
mod filtered;
#[path = "source/inspection.rs"]
mod inspection;

use base64::prelude::*;
use jdix_store::source::{Entry, LargeSource, TarballLimits, VerifiedSource};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

// Independent pins from Nix 2.36.0 `nix hash path` on synthetic trees.
// The regular-file fixture has a symlink alias -> lib, data (00 80 ff),
// lib/flake.nix and run. The second pin changes only run from 0644 to 0755.
const REGULAR: &str = "sha256-skc1bOiQd6cQKw5d9yWO7dHiqLAN7HoOvO2hb+GBRb8=";
const EXEC: &str = "sha256-SuwuZw3Vc41aGhy0TN2hlZLLyHHTljlTmXd+VOrqDZc=";
const FLAKE: &[u8] = b"{ outputs = { self }: {}; }\n";

fn pack(tokens: &[&[u8]]) -> Vec<u8> {
    let mut nar = vec![];
    for token in tokens {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(*token);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

fn entry(name: &[u8], kind: &[u8]) -> Vec<u8> {
    pack(&[b"entry", b"(", b"name", name, b"node", b"(", b"type", kind])
}

fn tree(executable: bool, contents: &[u8], target: &[u8]) -> Vec<u8> {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"alias", b"symlink"));
    nar.extend(pack(&[b"target", target, b")", b")"]));
    nar.extend(entry(b"data", b"regular"));
    nar.extend(pack(&[b"contents", b"\0\x80\xff", b")", b")"]));
    nar.extend(entry(b"lib", b"directory"));
    nar.extend(entry(b"flake.nix", b"regular"));
    nar.extend(pack(&[b"contents", FLAKE, b")", b")", b")", b")"]));
    nar.extend(entry(b"run", b"regular"));
    if executable {
        nar.extend(pack(&[b"executable", b""]));
    }
    nar.extend(pack(&[b"contents", contents, b")", b")", b")"]));
    nar
}

fn pin(bytes: &[u8]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

#[test]
fn full_nar_identity_includes_unselected_files_and_modes() {
    let regular = tree(false, b"payload", b"lib");
    let executable = tree(true, b"payload", b"lib");
    let changed = tree(true, b"changed", b"lib");
    for (nar, hash, mode) in [(&regular, REGULAR, false), (&executable, EXEC, true)] {
        let source = VerifiedSource::verify(nar, hash).unwrap();
        assert_eq!(source.file("lib/flake.nix").unwrap(), FLAKE);
        let data = source.file("data").unwrap();
        assert_eq!(data, b"\0\x80\xff");
        assert!(nar.as_ptr_range().contains(&data.as_ptr()));
        let entries: Vec<_> = source.entries().collect();
        assert_eq!(entries.len(), 6);
        let limits = TarballLimits {
            entries: 6,
            nar_bytes: nar.len(),
        };
        let pinned = limits.verify_nar(nar.clone(), hash).unwrap();
        assert_eq!(pinned.entries(), entries.len());
        assert_eq!(
            pinned.index().unwrap().entries().collect::<Vec<_>>(),
            entries
        );
        assert!(
            TarballLimits {
                entries: 5,
                ..limits
            }
            .verify_nar(nar.clone(), hash)
            .is_err()
        );
        assert_eq!(entries[0], (b"".as_slice(), Entry::Directory));
        assert_eq!(
            entries[5],
            (
                b"run".as_slice(),
                Entry::Regular {
                    contents: b"payload".as_slice().into(),
                    executable: mode
                }
            )
        );
    }
    assert!(
        VerifiedSource::verify(
            &changed,
            "sha256-cr7hEmpVs+3PoyeNYeodbfPvPuksU4x1h+g/qhQF+u8="
        )
        .is_ok()
    );
    assert!(VerifiedSource::verify(&changed, EXEC).is_err());
    assert!(VerifiedSource::verify(&regular, EXEC).is_err());
    for hash in [
        REGULAR.to_owned(),
        EXEC.trim_end_matches('=').to_owned(),
        EXEC.replace("sha256-", "sha512-"),
        format!("{EXEC} "),
    ] {
        assert!(VerifiedSource::verify(&executable, &hash).is_err());
    }
}

#[test]
fn links_are_data_even_when_the_target_exists() {
    let nar = tree(true, b"payload", b"lib");
    let source = VerifiedSource::verify(&nar, EXEC).unwrap();
    for path in ["alias", "alias/flake.nix", "lib", "run/child"] {
        assert_eq!(
            source.file(path).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    for path in [
        "",
        "..",
        "./run",
        "/run",
        "lib/../run",
        "lib//flake.nix",
        "run/",
        "lib/./flake.nix",
        "C:/run",
        "lib\\flake.nix",
        "run\0",
    ] {
        assert_eq!(
            source.file(path).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        source.file("absent").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let escape = tree(true, b"payload", b"../outside");
    assert!(VerifiedSource::verify(&escape, EXEC).is_err());
    let source = VerifiedSource::verify(
        &escape,
        "sha256-01A/Y4kNkiemEK6GnEhM8mHNSg5bv1JAKER+plme1Zw=",
    )
    .unwrap();
    assert!(source.file("alias").is_err());
    assert!(
        matches!(source.entries().nth(1), Some((b"alias",Entry::Symlink{target})) if target==b"../outside")
    );
}

#[test]
fn retained_non_utf8_names_and_absolute_links() {
    let mut nar = tree(true, b"payload", b"/does-not-exist");
    nar.truncate(nar.len() - pack(&[b")"]).len());
    nar.extend(entry(b"\xff", b"regular"));
    nar.extend(pack(&[b"contents", b"", b")", b")", b")"]));
    let source =
        VerifiedSource::verify(&nar, "sha256-KnrW6nWYEGwVILVrc6y0T/Cokp4upEoAtDu7jCwJMuI=")
            .unwrap();
    assert_eq!(source.entries().last().unwrap().0, b"\xff");
    assert!(source.file("alias").is_err());
}

fn invalid(nar: &[u8]) {
    let hash = pin(nar);
    assert!(VerifiedSource::verify(nar, &hash).is_err());
    assert!(
        TarballLimits::default()
            .verify_nar(nar.to_vec(), &hash)
            .is_err()
    );
}

#[test]
fn valid_digest_does_not_override_the_format_or_limits() {
    for token in [b"directory\0".as_slice(), &[b'x'; 17], b""] {
        invalid(&pack(&[b"nix-archive-1", b"(", b"type", token, b")"]));
    }
    invalid(&pack(&[
        b"nix-archive-1",
        b"(\0",
        b"type",
        b"directory",
        b")",
    ]));
    let empty = pack(&[b"nix-archive-1", b"(", b"type", b"directory", b")"]);
    assert!(
        VerifiedSource::verify(
            &empty,
            "sha256-pQpattmS9VmO3ZIQUFn66az8GSmB4IvYhTTCFn6SUmo="
        )
        .is_ok()
    );
    let mut bad = empty.clone();
    bad.push(0);
    invalid(&bad);
    bad.pop();
    bad[23] = 1;
    invalid(&bad);
    invalid(&pack(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"x",
        b")",
    ]));
    for target in [b"".as_slice(), b"a\0b"] {
        invalid(&tree(true, b"payload", target));
    }
    let mut huge = tree(true, b"payload", b"lib");
    invalid(&huge[..huge.len() - 56]);
    let offset = huge.windows(7).position(|s| s == b"payload").unwrap();
    huge[offset - 8..offset].copy_from_slice(&u64::MAX.to_le_bytes());
    invalid(&huge);
}

fn directories(names: &[&[u8]], nested: bool) -> Vec<u8> {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    for name in names {
        nar.extend(entry(name, b"directory"));
        if !nested {
            nar.extend(pack(&[b")", b")"]));
        }
    }
    if nested {
        for _ in names {
            nar.extend(pack(&[b")", b")"]));
        }
    }
    nar.extend(pack(&[b")"]));
    nar
}

#[test]
fn malformed_entries_and_overlong_paths_fail_closed() {
    for name in [
        b"".as_slice(),
        b".",
        b"..",
        b"/root",
        b"a/b",
        b"nul\0",
        &[b'a'; 256],
    ] {
        invalid(&directories(&[name], false));
    }
    invalid(&directories(&[b"b", b"a"], false));
    invalid(&directories(&[b"a", b"a"], false));
    invalid(&directories(&[b"x".as_slice(); 65], true));
    invalid(&directories(&[[b'x'; 255].as_slice(); 17], true));
    let at_limit = directories(&[b"x".as_slice(); 64], true);
    assert!(VerifiedSource::verify(&at_limit, &pin(&at_limit)).is_ok());
}

#[test]
fn repeated_prefixes_are_charged_for_every_entry() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    for _ in 0..15 {
        nar.extend(entry(&[b'a'; 255], b"directory"));
    }
    // Less than 2 MiB on the wire, but over 32 MiB of full path names.
    for i in 0..8800 {
        nar.extend(entry(format!("{i:04}").as_bytes(), b"directory"));
        nar.extend(pack(&[b")", b")"]));
    }
    for _ in 0..15 {
        nar.extend(pack(&[b")", b")"]));
    }
    nar.extend(pack(&[b")"]));
    assert!(nar.len() < 2 * 1024 * 1024);
    let err = VerifiedSource::verify(&nar, &pin(&nar)).err().unwrap();
    assert_eq!(err.to_string(), "source NAR paths exceed limits");
    let hash = pin(&nar);
    let scan_error = TarballLimits::default().verify_nar(nar, &hash).unwrap_err();
    assert_eq!(scan_error.to_string(), err.to_string());
}

#[test]
fn large_source_verifies_the_whole_tree_and_borrows_selected_files() {
    let nar = tree(true, b"payload", b"lib");
    let source = LargeSource::verify(&nar, EXEC).unwrap();
    assert_eq!(source.nar_hash(), EXEC);
    assert_eq!(source.nar_size(), nar.len());
    assert_eq!(
        source.resolve("alias/flake.nix").unwrap().0,
        "lib/flake.nix"
    );
    let file = source.file("alias/flake.nix").unwrap();
    assert_eq!(file, FLAKE);
    assert!(nar.as_ptr_range().contains(&file.as_ptr()));
    assert_eq!(source.file("data").unwrap(), b"\0\x80\xff");
    let root = source.read_dir("").unwrap().collect::<Vec<_>>();
    assert_eq!(root.len(), 4);
    assert!(matches!(root[0], (b"alias", Entry::Symlink { .. })));
    assert_eq!(root[2], (b"lib".as_slice(), Entry::Directory));
    {
        let mut children = source.read_dir("alias").unwrap();
        assert!(matches!(
            children.next(),
            Some((b"flake.nix", Entry::Regular { .. }))
        ));
        assert!(children.next().is_none());
    }
    assert!(source.read_dir("run").is_err());
    assert!(source.file("alias").is_err());
    assert_eq!(
        source.file("alias/absent").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(LargeSource::verify(&tree(true, b"changed", b"lib"), EXEC).is_err());
    let mut trailing = nar;
    trailing.push(0);
    assert!(LargeSource::verify(&trailing, &pin(&trailing)).is_err());
}

#[test]
fn links_resolve_component_by_component_inside_the_archive() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b".version", b"symlink"));
    nar.extend(pack(&[b"target", b"lib/.version", b")", b")"]));
    nar.extend(entry(b"lib", b"directory"));
    nar.extend(entry(b".version", b"regular"));
    nar.extend(pack(&[b"contents", b"1", b")", b")"]));
    nar.extend(entry(b"link", b"symlink"));
    nar.extend(pack(&[
        b"target",
        b"../.version",
        b")",
        b")",
        b")",
        b")",
        b")",
    ]));
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    assert_eq!(source.file(".version").unwrap(), b"1");
    assert_eq!(source.resolve("lib/link").unwrap().0, "lib/.version");
    assert!(source.file("lib/link/child").is_err());

    for target in [
        b"/run".as_slice(),
        b"../run",
        b"lib/../../run",
        b"missing/../run",
        b"run/../run",
        b"C:/run",
        b"lib\\flake.nix",
        b"\xff",
        b"alias",
        b"alias/../run",
        &[b'x'; 256],
    ] {
        let nar = tree(true, b"payload", target);
        let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
        assert!(source.resolve("alias").is_err(), "{target:?}");
        assert_eq!(source.file("run").unwrap(), b"payload");
    }
}

#[test]
fn link_traversal_and_expanded_paths_are_bounded() {
    let nar = tree(true, b"payload", b".");
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let path = format!("{}run", "alias/".repeat(40));
    assert_eq!(source.file(&path).unwrap(), b"payload");
    assert!(source.file(&format!("alias/{path}")).is_err());
    for path in [
        "./run",
        "/run",
        "../run",
        "alias//run",
        "lib/../run",
        "C:/run",
        "lib\\run",
        "run\0",
    ] {
        assert_eq!(
            source.resolve(path).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    let target = format!("{}lib", "./".repeat(2046));
    let nar = tree(true, b"payload", target.as_bytes());
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    assert_eq!(source.resolve("alias").unwrap().0, "lib");
    assert!(source.file("alias/flake.nix").is_err());
}

#[test]
fn large_source_bounds_copied_link_targets_separately() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    for i in 0..=2048 {
        nar.extend(entry(format!("{i:04}").as_bytes(), b"symlink"));
        nar.extend(pack(&[b"target", &[b'x'; 4096], b")", b")"]));
    }
    nar.extend(pack(&[b")"]));
    let hash = pin(&nar);
    assert!(VerifiedSource::verify(&nar, &hash).is_ok());
    let err = LargeSource::verify(&nar, &hash).err().unwrap();
    assert_eq!(err.to_string(), "source NAR link targets exceed limit");
}

#[test]
fn directory_iteration_skips_only_the_nested_prefix() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"foo", b"directory"));
    nar.extend(entry(b"sub", b"directory"));
    nar.extend(pack(&[b")", b")", b")", b")"]));
    for name in [b"foo-file".as_slice(), b"foo.z", b"foo0", b"foo@", b"\xff"] {
        nar.extend(entry(name, b"directory"));
        nar.extend(pack(&[b")", b")"]));
    }
    nar.extend(pack(&[b")"]));
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let list = |path| {
        source
            .read_dir(path)
            .unwrap()
            .map(|(n, _)| n)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        list(""),
        [
            b"foo".as_slice(),
            b"foo-file",
            b"foo.z",
            b"foo0",
            b"foo@",
            b"\xff"
        ]
    );
    assert_eq!(list("foo"), [b"sub".as_slice()]);

    // Decoder order visits foo/sub before foo-file. Raw path order puts
    // it after foo.z, and every path must retain its own canonical bytes.
    assert_eq!(
        source.entries().map(|(key, _)| key).collect::<Vec<_>>(),
        [
            b"".as_slice(),
            b"foo",
            b"foo-file",
            b"foo.z",
            b"foo/sub",
            b"foo0",
            b"foo@",
            b"\xff"
        ]
    );
    let empty = pack(&[b"nix-archive-1", b"(", b"type", b"directory", b")"]);
    let mut subtree = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    subtree.extend(entry(b"sub", b"directory"));
    subtree.extend(pack(&[b")", b")", b")"]));
    for (path, expected) in [("foo", &subtree), ("foo/sub", &empty), ("foo.z", &empty)] {
        assert_eq!(
            source
                .copied_nar_metered(path, |_| Ok(()))
                .unwrap()
                .as_ref(),
            Some(expected)
        );
    }
}

#[test]
fn metered_lookup_can_leave_the_last_link_untouched() {
    for target in [
        b"missing".as_slice(),
        b"alias",
        b"../host",
        b"/host",
        b"\xff",
    ] {
        let nar = tree(true, b"payload", target);
        let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
        let (_, entry) = source.resolve_metered("alias", false, |_| Ok(())).unwrap();
        assert!(matches!(entry, Entry::Symlink { .. }));
        let err = source
            .resolve_metered("alias/child", false, |_| Ok(()))
            .unwrap_err();
        assert_eq!(err.kind() == ErrorKind::NotFound, target == b"missing");
    }
    let nar = tree(true, b"payload", b"lib");
    let source = LargeSource::verify(&nar, EXEC).unwrap();
    let mut costs = vec![];
    let (name, _) = source
        .resolve_metered("alias/flake.nix", false, |cost| {
            costs.push(cost);
            Ok(())
        })
        .unwrap();
    assert_eq!(name, "lib/flake.nix");
    assert!(costs.contains(&"alias".len()));
    assert!(costs.contains(&name.len()));
    let err = source
        .resolve_metered("alias/flake.nix/child", false, |_| Ok(()))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotADirectory);
    let err = source
        .resolve_metered("alias", true, |_| Err(ErrorKind::Interrupted.into()))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
}

#[test]
fn copied_paths_preserve_node_kind_mode_and_basename() {
    // Nix 2.36.0 interpolation of these synthetic paths from a pinned tree.
    let bytes = tree(true, b"payload", b"lib");
    let archive = LargeSource::verify(&bytes, EXEC).unwrap();
    for (path, expected) in [
        ("alias", "/nix/store/mmzhhw9rbvybpakz38li9db1qi2wrdiw-alias"),
        ("lib", "/nix/store/a2jc1h79r20jqqgdfxymk94adc5d1awq-lib"),
        ("run", "/nix/store/93mvczpr66l31iw7vd5zf3gq3yniz524-run"),
        (
            "alias/flake.nix",
            "/nix/store/g252skngc5kcmbpid7l4pmiy3n96f79v-flake.nix",
        ),
    ] {
        assert_eq!(archive.copied_path(path).unwrap(), expected);
    }
    assert_eq!(
        archive.copied_path("").unwrap(),
        archive.source_path().unwrap()
    );
    let other = tree(false, b"payload", b"lib");
    let regular = LargeSource::verify(&other, REGULAR).unwrap();
    assert_ne!(
        archive.copied_path("run").unwrap(),
        regular.copied_path("run").unwrap()
    );
    assert_eq!(
        archive.copied_path("lib").unwrap(),
        regular.copied_path("lib").unwrap()
    );
}

#[test]
fn copied_paths_charge_only_selected_bytes_and_reject_escaping_parents() {
    let bytes = tree(false, b"payload", b"../outside");
    let archive = LargeSource::verify(&bytes, &pin(&bytes)).unwrap();
    let standalone = pack(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"payload",
        b")",
    ]);
    let mut charges = vec![];
    let err = archive
        .copied_path_metered("run", |n| {
            charges.push(n);
            if n >= standalone.len() {
                return Err(ErrorKind::QuotaExceeded.into());
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::QuotaExceeded);
    assert_eq!(charges.last(), Some(&standalone.len()));
    assert!(
        archive
            .named_path_metered("alias", "copy", |_| Ok(()))
            .is_err()
    );
    assert!(archive.copied_path("alias/flake.nix").is_err());
    assert!(archive.copied_path("../run").is_err());
    assert!(archive.copied_path("missing").is_err());
}

#[test]
fn named_copies_share_the_nar_digest_but_include_the_requested_name() {
    let bytes = tree(true, b"payload", b"lib");
    let archive = LargeSource::verify(&bytes, EXEC).unwrap();
    let copy = |path: &str, name: &str| archive.named_path_metered(path, name, |_| Ok(()));
    assert_eq!(
        copy("lib", "lib").unwrap(),
        archive.copied_path("lib").unwrap()
    );
    assert_eq!(copy("", "source").unwrap(), archive.source_path().unwrap());
    assert_eq!(
        copy("alias/flake.nix", "test").unwrap(),
        copy("lib/flake.nix", "test").unwrap()
    );
    assert_eq!(copy("alias", "test").unwrap(), copy("lib", "test").unwrap());
    for name in ["", "../evil", "bad name", ".."] {
        assert!(copy("lib", name).is_err());
    }
    let err = archive
        .named_path_metered("", "renamed", |_| Err(ErrorKind::Interrupted.into()))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
}

#[test]
fn named_copy_of_a_link_to_the_root_uses_the_complete_archive_digest() {
    for target in [b".".as_slice(), b"lib/.."] {
        let nar = tree(true, b"payload", target);
        let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
        let named = |path: &str| {
            source
                .named_path_metered(path, "alias", |_| Ok(()))
                .unwrap()
        };
        assert_eq!(named("alias"), named(""));
        assert_ne!(named("alias"), source.copied_path("alias").unwrap());
    }
}

#[test]
fn relative_symlinks_allow_trailing_and_repeated_slashes() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"doc", b"directory"));
    nar.extend(entry(b"manual", b"directory"));
    nar.extend(entry(b"index.md", b"regular"));
    nar.extend(pack(&[
        b"contents",
        b"manual",
        b")",
        b")",
        b")",
        b")",
        b")",
        b")",
    ]));
    nar.extend(entry(b"file", b"regular"));
    nar.extend(pack(&[b"contents", b"leaf", b")", b")"]));
    nar.extend(entry(b"link-dir", b"symlink"));
    nar.extend(pack(&[b"target", b"doc/", b")", b")"]));
    nar.extend(entry(b"link-dir-chain", b"symlink"));
    nar.extend(pack(&[b"target", b"to-dir/", b")", b")"]));
    nar.extend(entry(b"link-file-chain-first", b"symlink"));
    nar.extend(pack(&[b"target", b"to-file/", b")", b")"]));
    nar.extend(entry(b"link-file-chain-second", b"symlink"));
    nar.extend(pack(&[b"target", b"to-file-slash", b")", b")"]));
    nar.extend(entry(b"link-file-slash", b"symlink"));
    nar.extend(pack(&[b"target", b"file/", b")", b")"]));
    nar.extend(entry(b"link-nested-double", b"symlink"));
    nar.extend(pack(&[b"target", b"doc//manual/", b")", b")"]));
    nar.extend(entry(b"link-nested-file", b"symlink"));
    nar.extend(pack(&[b"target", b"doc//manual//index.md", b")", b")"]));
    nar.extend(entry(b"src", b"directory"));
    nar.extend(entry(b"nix-manual", b"symlink"));
    nar.extend(pack(&[
        b"target",
        b"../doc/manual/",
        b")",
        b")",
        b")",
        b")",
    ]));
    nar.extend(entry(b"to-dir", b"symlink"));
    nar.extend(pack(&[b"target", b"doc/manual", b")", b")"]));
    nar.extend(entry(b"to-file", b"symlink"));
    nar.extend(pack(&[b"target", b"file", b")", b")"]));
    nar.extend(entry(b"to-file-slash", b"symlink"));
    nar.extend(pack(&[b"target", b"file/", b")", b")", b")"]));

    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    assert_eq!(source.resolve("link-dir").unwrap().0, "doc");
    assert_eq!(source.file("link-dir/manual/index.md").unwrap(), b"manual");
    assert_eq!(source.resolve("src/nix-manual").unwrap().0, "doc/manual");
    assert_eq!(source.file("src/nix-manual/index.md").unwrap(), b"manual");
    assert_eq!(
        source.resolve("link-nested-double").unwrap().0,
        "doc/manual"
    );
    assert_eq!(
        source.file("link-nested-double/index.md").unwrap(),
        b"manual"
    );
    assert_eq!(
        source.resolve("link-nested-file").unwrap().0,
        "doc/manual/index.md"
    );
    assert_eq!(source.file("link-nested-file").unwrap(), b"manual");
    assert_eq!(source.resolve("link-dir-chain").unwrap().0, "doc/manual");
    assert_eq!(source.file("link-dir-chain/index.md").unwrap(), b"manual");

    for path in [
        "link-file-slash",
        "link-file-chain-first",
        "link-file-chain-second",
    ] {
        assert_eq!(
            source.resolve(path).unwrap_err().kind(),
            ErrorKind::NotADirectory,
            "{path}"
        );
    }

    let empty_target = tree(true, b"payload", b"");
    assert!(LargeSource::verify(&empty_target, &pin(&empty_target)).is_err());

    for target in [b"/".as_slice(), b"///", b"/host", b"../host", &[b'x'; 256]] {
        let nar = tree(true, b"payload", target);
        let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
        assert_eq!(
            source.resolve("alias").unwrap_err().kind(),
            ErrorKind::InvalidData,
            "{target:?}"
        );
    }
}
