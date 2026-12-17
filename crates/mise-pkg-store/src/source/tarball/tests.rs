use super::*;
use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use tar::EntryType;

const ANY_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

// Write raw header fields so tests can describe entries a well-behaved
// builder would refuse, such as traversal and absolute paths.
fn raw(tar: &mut tar::Builder<Vec<u8>>, path: &str, kind: EntryType, mode: u32, data: &[u8]) {
    raw_link(tar, path, kind, mode, data, "");
}

fn raw_link(
    tar: &mut tar::Builder<Vec<u8>>,
    path: &str,
    kind: EntryType,
    mode: u32,
    data: &[u8],
    link: &str,
) {
    let mut header = tar::Header::new_gnu();
    let gnu = header.as_gnu_mut().unwrap();
    gnu.name[..path.len()].copy_from_slice(path.as_bytes());
    gnu.linkname[..link.len()].copy_from_slice(link.as_bytes());
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(data.len() as u64);
    header.set_cksum();
    tar.append(&header, data).unwrap();
}

fn gzip(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    build(&mut tar);
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

fn sri(bytes: &[u8]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

// A GitHub-style archive: a PAX global header carrying the commit, one
// top-level directory, an executable, a symlink, a hard link, an empty
// directory and a file whose parent has no directory entry.
fn github_style() -> Vec<u8> {
    gzip(|tar| {
        raw(
            tar,
            "pax_global_header",
            EntryType::XGlobalHeader,
            0o666,
            b"52 comment=0123456789abcdef0123456789abcdef01234567\n",
        );
        raw(tar, "repo-0123/", EntryType::Directory, 0o775, b"");
        raw(
            tar,
            "repo-0123/README",
            EntryType::Regular,
            0o664,
            b"hello\n",
        );
        raw(
            tar,
            "repo-0123/bin/run",
            EntryType::Regular,
            0o775,
            b"#!/bin/sh\n",
        );
        raw_link(
            tar,
            "repo-0123/link",
            EntryType::Symlink,
            0o777,
            b"",
            "README",
        );
        raw_link(
            tar,
            "repo-0123/copy",
            EntryType::Link,
            0o664,
            b"",
            "repo-0123/README",
        );
        raw(tar, "repo-0123/empty/", EntryType::Directory, 0o775, b"");
    })
}

// Assembled token by token from the published NAR grammar, independently of
// the encoder under test.
fn nar(tokens: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

fn expected_nar() -> Vec<u8> {
    nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"README",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hello\n",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"bin",
        b"node",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"run",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"executable",
        b"",
        b"contents",
        b"#!/bin/sh\n",
        b")",
        b")",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"copy",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hello\n",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"empty",
        b"node",
        b"(",
        b"type",
        b"directory",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"link",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        b"README",
        b")",
        b")",
        b")",
    ])
}

#[test]
fn strips_top_level_and_keeps_modes_and_links() {
    let expected = expected_nar();
    let result =
        nar_from_tarball(&github_style(), &sri(&expected), TarballLimits::default()).unwrap();
    assert_eq!(result.nar, expected);
    // root, README, bin, bin/run, copy, empty, link
    assert_eq!(result.entries, 7);
    let source = VerifiedSource::verify(&result.nar, &sri(&expected)).unwrap();
    assert_eq!(source.file("README").unwrap(), b"hello\n");
    assert_eq!(source.file("copy").unwrap(), b"hello\n");
    let entries: BTreeMap<_, _> = source.entries().collect();
    assert_eq!(
        entries[b"bin/run".as_slice()],
        &super::super::Entry::Regular {
            contents: b"#!/bin/sh\n",
            executable: true
        }
    );
    assert!(matches!(
        entries[b"link".as_slice()],
        super::super::Entry::Symlink { target } if &**target == b"README"
    ));
}

#[test]
fn uncompressed_and_implicit_roots_match() {
    let expected = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"a",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"x",
        b")",
        b")",
        b")",
    ]);
    let hash = sri(&expected);
    let mut tar = tar::Builder::new(Vec::new());
    raw(&mut tar, "./", EntryType::Directory, 0o755, b"");
    raw(&mut tar, "./top/", EntryType::Directory, 0o755, b"");
    raw(&mut tar, "./top//a", EntryType::Regular, 0o644, b"x");
    let tar = tar.into_inner().unwrap();
    let gz = gzip(|t| raw(t, "top/a", EntryType::Regular, 0o644, b"x"));
    for archive in [tar, gz] {
        let result = nar_from_tarball(&archive, &hash, TarballLimits::default()).unwrap();
        assert_eq!(result.nar, expected);
        assert_eq!(result.entries, 2);
    }
}

#[test]
fn tampered_archive_fails_on_nar_hash() {
    let hash = sri(&expected_nar());
    let tampered = gzip(|tar| {
        raw(tar, "repo-0123/", EntryType::Directory, 0o775, b"");
        raw(
            tar,
            "repo-0123/README",
            EntryType::Regular,
            0o664,
            b"hellO\n",
        );
        raw(
            tar,
            "repo-0123/bin/run",
            EntryType::Regular,
            0o775,
            b"#!/bin/sh\n",
        );
        raw_link(
            tar,
            "repo-0123/link",
            EntryType::Symlink,
            0o777,
            b"",
            "README",
        );
        raw_link(
            tar,
            "repo-0123/copy",
            EntryType::Link,
            0o664,
            b"",
            "repo-0123/README",
        );
        raw(tar, "repo-0123/empty/", EntryType::Directory, 0o775, b"");
    });
    let err = nar_from_tarball(&tampered, &hash, TarballLimits::default()).unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    // A dropped executable bit is also a different tree.
    let chmod = gzip(|tar| {
        raw(
            tar,
            "repo-0123/README",
            EntryType::Regular,
            0o664,
            b"hello\n",
        );
        raw(
            tar,
            "repo-0123/bin/run",
            EntryType::Regular,
            0o644,
            b"#!/bin/sh\n",
        );
        raw_link(
            tar,
            "repo-0123/link",
            EntryType::Symlink,
            0o777,
            b"",
            "README",
        );
        raw_link(
            tar,
            "repo-0123/copy",
            EntryType::Link,
            0o664,
            b"",
            "repo-0123/README",
        );
        raw(tar, "repo-0123/empty/", EntryType::Directory, 0o775, b"");
    });
    assert!(nar_from_tarball(&chmod, &hash, TarballLimits::default()).is_err());
}

fn rejects(build: impl FnOnce(&mut tar::Builder<Vec<u8>>), reason: &str) {
    let err = nar_from_tarball(&gzip(build), ANY_HASH, TarballLimits::default()).unwrap_err();
    assert!(
        err.to_string().contains(reason),
        "expected {reason:?}, got {err}"
    );
}

#[test]
fn rejects_unsafe_paths() {
    rejects(
        |t| raw(t, "top/../../etc/passwd", EntryType::Regular, 0o644, b"x"),
        "traversal",
    );
    rejects(
        |t| raw(t, "/top/a", EntryType::Regular, 0o644, b"x"),
        "invalid source archive path",
    );
    rejects(
        |t| {
            raw(t, "top/a", EntryType::Regular, 0o644, b"x");
            raw(t, "top/a/b", EntryType::Regular, 0o644, b"x");
        },
        "below a non-directory",
    );
    rejects(
        |t| {
            raw_link(t, "top/l", EntryType::Symlink, 0o777, b"", "/etc");
            raw(t, "top/l/passwd", EntryType::Regular, 0o644, b"x");
        },
        "below a non-directory",
    );
    rejects(
        |t| {
            raw(t, "top/a", EntryType::Regular, 0o644, b"x");
            raw(t, "top/a", EntryType::Regular, 0o644, b"y");
        },
        "duplicate",
    );
}

#[test]
fn rejects_unsupported_entries() {
    rejects(
        |t| raw(t, "top/tty", EntryType::Char, 0o644, b""),
        "entry type",
    );
    rejects(
        |t| raw(t, "top/sda", EntryType::Block, 0o644, b""),
        "entry type",
    );
    rejects(
        |t| raw(t, "top/pipe", EntryType::Fifo, 0o644, b""),
        "entry type",
    );
    rejects(
        |t| raw_link(t, "top/h", EntryType::Link, 0o644, b"", "/etc/passwd"),
        "invalid source archive path",
    );
    rejects(
        |t| raw_link(t, "top/h", EntryType::Link, 0o644, b"", "other/file"),
        "hard link outside",
    );
    rejects(
        |t| {
            raw(t, "top/d/", EntryType::Directory, 0o755, b"");
            raw_link(t, "top/h", EntryType::Link, 0o644, b"", "top/d");
        },
        "hard link outside",
    );
}

#[test]
fn rejects_unexpected_roots() {
    rejects(
        |t| {
            raw(t, "a/x", EntryType::Regular, 0o644, b"x");
            raw(t, "b/x", EntryType::Regular, 0o644, b"x");
        },
        "one top-level",
    );
    rejects(
        |t| raw(t, "file", EntryType::Regular, 0o644, b"x"),
        "one top-level",
    );
    rejects(|_| {}, "one top-level");
}

#[test]
fn enforces_limits() {
    let big = gzip(|t| raw(t, "top/a", EntryType::Regular, 0o644, &[0; 4096]));
    let limits = TarballLimits {
        nar_bytes: 4000,
        entries: 10,
    };
    let err = nar_from_tarball(&big, ANY_HASH, limits).unwrap_err();
    assert!(err.to_string().contains("size limit"), "{err}");
    // Content fits, but the encoded archive does not.
    let limits = TarballLimits {
        nar_bytes: 4100,
        entries: 10,
    };
    let err = nar_from_tarball(&big, ANY_HASH, limits).unwrap_err();
    assert!(err.to_string().contains("size limit"), "{err}");

    let many = gzip(|t| {
        for i in 0..4 {
            raw(t, &format!("top/{i}"), EntryType::Regular, 0o644, b"");
        }
    });
    let limits = TarballLimits {
        nar_bytes: 1 << 20,
        entries: 4,
    };
    let err = nar_from_tarball(&many, ANY_HASH, limits).unwrap_err();
    assert!(err.to_string().contains("entry limit"), "{err}");

    let err = nar_from_tarball(b"PK\x03\x04", ANY_HASH, TarballLimits::default()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}
