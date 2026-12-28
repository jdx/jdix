pub(super) mod sparse;
mod storage;

use super::*;
use crate::source::LimitExceeded;
use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::io::Write;
use tar::EntryType;

pub(super) const ANY_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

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

pub(super) fn sri(bytes: &[u8]) -> String {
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
pub(super) fn nar(tokens: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

pub(super) fn expected_nar() -> Vec<u8> {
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
    assert_eq!(result.archive.nar().unwrap(), expected);
    // root, README, bin, bin/run, copy, empty, link
    assert_eq!(result.archive.entries(), 7);
    assert_eq!(result.top_level, 1);
    let source = result.archive.index().unwrap();
    assert_eq!(source.nar_hash(), sri(&expected));
    assert_eq!(source.file("README").unwrap(), b"hello\n");
    assert_eq!(source.file("copy").unwrap(), b"hello\n");
    let entries: BTreeMap<_, _> = source.entries().collect();
    assert_eq!(
        entries[b"bin/run".as_slice()],
        super::super::Entry::Regular {
            contents: b"#!/bin/sh\n".as_slice().into(),
            executable: true
        }
    );
    assert!(matches!(
        entries[b"link".as_slice()],
        super::super::Entry::Symlink { target } if target == b"README"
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
        assert_eq!(result.archive.nar().unwrap(), expected);
        assert_eq!(result.archive.entries(), 2);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn zstd_is_unsupported_without_the_decoder() {
    assert!(matches!(
        decompress(&[0x28, 0xb5, 0x2f, 0xfd]),
        Err(err) if err.kind() == io::ErrorKind::Unsupported
    ));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn zstd_skips_metadata_frames_before_the_tar() {
    let mut tar = tar::Builder::new(Vec::new());
    raw(&mut tar, "top/a", EntryType::Regular, 0o644, b"x");
    let compressed = zstd::encode_all(&tar.into_inner().unwrap()[..], 1).unwrap();
    let expected = nar_from_files([("a", b"x".as_slice(), false)]).unwrap();
    let hash = sri(&expected);
    for tag in 0x50..=0x5f {
        let mut frames = vec![tag, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
        assert!(nar_from_tarball(&frames, &hash, TarballLimits::default()).is_err());
        frames.extend_from_slice(&compressed);
        let result = nar_from_tarball(&frames, &hash, TarballLimits::default()).unwrap();
        assert_eq!(result.archive.nar().unwrap(), expected);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn zstd_limits_the_window_before_decoding_entries() {
    let mut tar = tar::Builder::new(Vec::new());
    raw(&mut tar, "top/a", EntryType::Regular, 0o644, b"x");
    let tar = tar.into_inner().unwrap();
    let expected = nar_from_files([("a", b"x".as_slice(), false)]).unwrap();
    let hash = sri(&expected);
    let mut encoder = zstd::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_contentsize(false).unwrap();
    encoder.write_all(&tar).unwrap();
    let mut zst = encoder.finish().unwrap();
    let limits = TarballLimits::default();
    let result = nar_from_tarball(&zst, &hash, limits).unwrap();
    assert_eq!(result.archive.nar().unwrap(), expected);
    assert!(nar_from_tarball(&zst, ANY_HASH, limits).is_err());
    assert!(
        nar_from_tarball(
            &zst,
            &hash,
            TarballLimits {
                entries: 1,
                ..limits
            }
        )
        .is_err()
    );
    // The streaming encoder emits a window descriptor after the frame
    // header descriptor. Change only its exponent to request 128 MiB.
    assert_eq!(zst[4] & 0x20, 0);
    zst[5] = (26 - 10) << 3;
    assert!(nar_from_tarball(&zst, &hash, limits).is_ok());
    zst[5] = (27 - 10) << 3;
    assert!(nar_from_tarball(&zst, &hash, limits).is_err());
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
fn keeps_the_root_without_a_single_top_level_directory() {
    // Current Nix only dereferences a lone top-level directory.
    let two = nar(&[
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
        b"entry",
        b"(",
        b"name",
        b"b",
        b"node",
        b"(",
        b"type",
        b"directory",
        b")",
        b")",
        b")",
    ]);
    let archive = gzip(|t| {
        raw(t, "b/", EntryType::Directory, 0o755, b"");
        raw(t, "a", EntryType::Regular, 0o644, b"x");
    });
    let result = nar_from_tarball(&archive, &sri(&two), TarballLimits::default()).unwrap();
    assert_eq!(result.archive.nar().unwrap(), two);
    assert_eq!(result.top_level, 2);
    assert_eq!(result.archive.entries(), 3);
    // The extra root node counts against the entry limit.
    let limits = TarballLimits {
        nar_bytes: 1 << 20,
        entries: 2,
    };
    let err = nar_from_tarball(&archive, &sri(&two), limits).unwrap_err();
    assert!(err.to_string().contains("entry limit"), "{err}");

    let lone_file = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"file",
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
    let archive = gzip(|t| raw(t, "file", EntryType::Regular, 0o644, b"x"));
    let result = nar_from_tarball(&archive, &sri(&lone_file), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), lone_file);

    let empty = nar(&[b"nix-archive-1", b"(", b"type", b"directory", b")"]);
    let result = nar_from_tarball(&gzip(|_| {}), &sri(&empty), TarballLimits::default());
    assert_eq!(result.unwrap().archive.entries(), 1);
}

fn xz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    use lzma_rust2::{XzOptions, XzWriter};
    let mut tar = tar::Builder::new(Vec::new());
    build(&mut tar);
    let mut writer = XzWriter::new(Vec::new(), XzOptions::with_preset(0)).unwrap();
    writer.write_all(&tar.into_inner().unwrap()).unwrap();
    writer.finish().unwrap()
}

fn bzip2(data: &[u8]) -> Vec<u8> {
    let mut writer = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

#[test]
fn bzip2_archives_match_and_are_bounded() {
    let mut tar = Vec::new();
    decompress(&github_style())
        .unwrap()
        .read_to_end(&mut tar)
        .unwrap();
    let expected = expected_nar();
    let hash = sri(&expected);
    let unpack = |archive: &[u8]| nar_from_tarball(archive, &hash, TarballLimits::default());
    let whole = bzip2(&tar);
    assert_eq!(unpack(&whole).unwrap().archive.nar().unwrap(), expected);

    // Parallel compressors write concatenated streams, some of them empty.
    let (head, tail) = tar.split_at(700);
    let streams = [bzip2(head), bzip2(b""), bzip2(tail)].concat();
    assert_eq!(unpack(&streams).unwrap().archive.nar().unwrap(), expected);

    // A missing stream, a cut stream, a wrong block checksum, other data.
    let mut damaged = whole.clone();
    damaged[10] ^= 1;
    for archive in [
        &bzip2(head)[..],
        &whole[..whole.len() / 2],
        &whole[..whole.len() - 1],
        &damaged,
        &[&whole[..], b"junk"].concat(),
    ] {
        unpack(archive).unwrap_err();
    }
    // Only levels 1 to 9 exist.
    let mut level = whole;
    level[3] = b'0';
    assert_eq!(
        unpack(&level).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );

    // Padding does not count against the contents, but has its own limit.
    let limits = TarballLimits {
        nar_bytes: expected.len(),
        entries: 20,
    };
    let mut padded = tar.clone();
    padded.resize(tar.len() + (1 << 20), 0);
    let archive = nar_from_tarball(&bzip2(&padded), &hash, limits).unwrap();
    assert_eq!(archive.archive.nar().unwrap(), expected);
    padded.resize(tar.len() + (5 << 20), 0);
    for limits in [limits, TarballLimits::default()] {
        let err = nar_from_tarball(&bzip2(&padded), &hash, limits).unwrap_err();
        assert!(err.to_string().contains("exceeds limit"), "{err}");
    }

    // A plain tar whose first name looks similar keeps its own rules.
    for name in ["BZh-1.0/a", "BZh1.0/a", "BZh9/a"] {
        let mut plain = tar::Builder::new(Vec::new());
        raw(&mut plain, name, EntryType::Regular, 0o644, b"a");
        let mut plain = plain.into_inner().unwrap();
        let (nar, ..) = super::unpack(&plain, TarballLimits::default()).unwrap();
        plain.resize(plain.len() + (5 << 20), 0);
        let small = TarballLimits {
            nar_bytes: 1024,
            entries: 20,
        };
        let archive = nar_from_tarball(&plain, &sri(&nar), small).unwrap();
        assert_eq!(archive.archive.nar().unwrap(), nar);
    }

    // Highly compressed contents still count in full.
    let mut tar = tar::Builder::new(Vec::new());
    raw(&mut tar, "top/a", EntryType::Regular, 0o644, &[0; 1 << 20]);
    let bomb = bzip2(&tar.into_inner().unwrap());
    assert!(bomb.len() < 1 << 10);
    let limits = TarballLimits {
        nar_bytes: 1 << 19,
        entries: 10,
    };
    let err = nar_from_tarball(&bomb, ANY_HASH, limits).unwrap_err();
    assert!(err.to_string().contains("size limit"), "{err}");
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[test]
fn xz_archives_match_and_bound_the_dictionary() {
    let expected = expected_nar();
    let build = |tar: &mut tar::Builder<Vec<u8>>| {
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
    };
    let mut archive = xz(build);
    let result = nar_from_tarball(&archive, &sri(&expected), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), expected);

    // Claim a 4 GiB LZMA2 dictionary in the first block header (the filter
    // ID 0x21 with one property byte) and fix the header's CRC32.
    let header = 12;
    let size = (usize::from(archive[header]) + 1) * 4;
    let filter = archive[header + 2..header + size - 4]
        .windows(2)
        .position(|w| w == [0x21, 0x01])
        .unwrap();
    archive[header + 2 + filter + 2] = 40;
    let crc = crc32(&archive[header..header + size - 4]);
    archive[header + size - 4..header + size].copy_from_slice(&crc.to_le_bytes());
    let err = nar_from_tarball(&archive, &sri(&expected), TarballLimits::default()).unwrap_err();
    assert!(err.to_string().contains("memory"), "{err}");
}

#[test]
fn enforces_limits() {
    let big = gzip(|t| raw(t, "top/a", EntryType::Regular, 0o644, &[0; 4096]));
    let limits = TarballLimits {
        nar_bytes: 4000,
        entries: 10,
    };
    let err = nar_from_tarball(&big, ANY_HASH, limits).unwrap_err();
    assert!(LimitExceeded::is_in(&err), "{err}");
    assert!(
        err.to_string()
            .contains("archive content exceeds size limit"),
        "{err}"
    );
    // Content fits, but the encoded archive does not.
    let limits = TarballLimits {
        nar_bytes: 4100,
        entries: 10,
    };
    let err = nar_from_tarball(&big, ANY_HASH, limits).unwrap_err();
    assert!(LimitExceeded::is_in(&err), "{err}");
    assert!(
        err.to_string().contains("source NAR exceeds size limit"),
        "{err}"
    );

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
    assert!(LimitExceeded::is_in(&err), "{err}");
    assert!(err.to_string().contains("entry limit"), "{err}");

    let err = nar_from_tarball(b"PK\x03\x04", ANY_HASH, TarballLimits::default()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

fn pax(records: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in records {
        let body = format!(" {key}={value}\n");
        // The length counts its own digits.
        let mut len = body.len() + 1;
        while len.to_string().len() + body.len() != len {
            len += 1;
        }
        out.extend_from_slice(format!("{len}{body}").as_bytes());
    }
    out
}

#[test]
fn reads_gnu_and_pax_long_names() {
    let long_name = "a".repeat(120);
    let long_target = "t".repeat(120);
    let archive = gzip(|t| {
        raw(t, "top/", EntryType::Directory, 0o755, b"");
        let name = format!("top/{long_name}\0");
        raw(
            t,
            "././@LongLink",
            EntryType::GNULongName,
            0o644,
            name.as_bytes(),
        );
        raw(t, "top/truncated", EntryType::Regular, 0o644, b"1");
        raw(
            t,
            "PaxHeader",
            EntryType::XHeader,
            0o644,
            &pax(&[("path", "top/p")]),
        );
        raw(t, "top/bogus", EntryType::Regular, 0o644, b"2");
        let target = format!("{long_target}\0");
        raw(
            t,
            "././@LongLink",
            EntryType::GNULongLink,
            0o644,
            target.as_bytes(),
        );
        raw_link(t, "top/s", EntryType::Symlink, 0o777, b"", "short");
        let records = pax(&[("linkpath", "v"), ("size", "0")]);
        raw(t, "PaxHeader", EntryType::XHeader, 0o644, &records);
        raw_link(t, "top/u", EntryType::Symlink, 0o777, b"", "w");
    });
    let expected = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        long_name.as_bytes(),
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"1",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"p",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"2",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"s",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        long_target.as_bytes(),
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"u",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        b"v",
        b")",
        b")",
        b")",
    ]);
    let result = nar_from_tarball(&archive, &sri(&expected), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), expected);
}

#[test]
fn bounds_extension_records() {
    let huge = vec![b'a'; 70 << 10];
    rejects(
        |t| raw(t, "././@LongLink", EntryType::GNULongName, 0o644, &huge),
        "oversized source archive extension",
    );
    rejects(
        |t| raw(t, "PaxHeader", EntryType::XHeader, 0o644, &huge),
        "oversized source archive extension",
    );
    rejects(
        |t| {
            raw(
                t,
                "././@LongLink",
                EntryType::GNULongName,
                0o644,
                b"top/a\0",
            );
            raw(
                t,
                "././@LongLink",
                EntryType::GNULongName,
                0o644,
                b"top/b\0",
            );
            raw(t, "top/x", EntryType::Regular, 0o644, b"x");
        },
        "repeated",
    );
    rejects(
        |t| {
            raw(
                t,
                "././@LongLink",
                EntryType::GNULongName,
                0o644,
                b"top/a\0",
            )
        },
        "ends after an extension",
    );
    rejects(
        |t| {
            raw(
                t,
                "PaxHeader",
                EntryType::XHeader,
                0o644,
                &pax(&[("size", "5")]),
            );
            raw(t, "top/a", EntryType::Regular, 0o644, b"x");
        },
        "PAX size",
    );
    rejects(
        |t| {
            raw(
                t,
                "PaxHeader",
                EntryType::XHeader,
                0o644,
                &pax(&[("path", "top/../../x")]),
            );
            raw(t, "top/a", EntryType::Regular, 0o644, b"x");
        },
        "traversal",
    );
}

#[test]
fn charges_link_targets_and_names() {
    let target = "t".repeat(90);
    let archive = gzip(|t| {
        for name in ["top/a", "top/b", "top/c"] {
            raw_link(t, name, EntryType::Symlink, 0o777, b"", &target);
        }
    });
    let limits = TarballLimits {
        nar_bytes: 250,
        entries: 10,
    };
    let err = nar_from_tarball(&archive, ANY_HASH, limits).unwrap_err();
    assert!(
        err.to_string()
            .contains("archive content exceeds size limit"),
        "{err}"
    );
}

#[test]
fn accepts_plain_v7_and_empty_tar() {
    let empty = nar(&[b"nix-archive-1", b"(", b"type", b"directory", b")"]);
    let result = nar_from_tarball(&[0; 1024], &sri(&empty), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), empty);

    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_old();
    header.as_old_mut().name[..9].copy_from_slice(b"top/hello");
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(2);
    header.set_cksum();
    tar.append(&header, b"hi".as_slice()).unwrap();
    let v7 = tar.into_inner().unwrap();
    assert_ne!(&v7[257..262], b"ustar");
    let expected = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"hello",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hi",
        b")",
        b")",
        b")",
    ]);
    let result = nar_from_tarball(&v7, &sri(&expected), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), expected);

    // A corrupt checksum is not recognized as tar.
    let mut corrupt = v7.clone();
    corrupt[0] = b'X';
    let err = nar_from_tarball(&corrupt, ANY_HASH, TarballLimits::default()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

#[test]
fn charges_top_level_names_only_when_kept() {
    // The stripped directory's name never reaches the NAR.
    let top = format!("{}/", "d".repeat(255));
    let archive = gzip(|t| {
        raw(
            t,
            "././@LongLink",
            EntryType::GNULongName,
            0o644,
            format!("{top}\0").as_bytes(),
        );
        raw(t, "ignored/", EntryType::Directory, 0o755, b"");
    });
    let empty = nar(&[b"nix-archive-1", b"(", b"type", b"directory", b")"]);
    let limits = TarballLimits {
        nar_bytes: empty.len(),
        entries: 1,
    };
    let result = nar_from_tarball(&archive, &sri(&empty), limits).unwrap();
    assert_eq!(result.archive.nar().unwrap(), empty);

    // Once a second top-level entry keeps the root, both names count.
    let two = gzip(|t| {
        raw(t, &"a".repeat(90), EntryType::Regular, 0o644, b"");
        raw(t, &"b".repeat(90), EntryType::Regular, 0o644, b"");
    });
    let limits = TarballLimits {
        nar_bytes: 150,
        entries: 10,
    };
    let err = nar_from_tarball(&two, ANY_HASH, limits).unwrap_err();
    assert!(
        err.to_string()
            .contains("archive content exceeds size limit"),
        "{err}"
    );
}

#[test]
fn parses_pax_records_by_length() {
    // A record's value may contain a newline.
    let archive = gzip(|t| {
        raw(
            t,
            "PaxHeader",
            EntryType::XHeader,
            0o644,
            &pax(&[("path", "top/a\nb")]),
        );
        raw(t, "top/bogus", EntryType::Regular, 0o644, b"x");
    });
    let expected = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"a\nb",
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
    let result = nar_from_tarball(&archive, &sri(&expected), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), expected);

    for record in [
        b"99 path=top/a\n".as_slice(),
        b"13 path=top/a\n",
        b"14 path=top/a!",
        b"x path=top/a\n",
        b"10 pathtop\n",
    ] {
        rejects(
            |t| {
                raw(t, "PaxHeader", EntryType::XHeader, 0o644, record);
                raw(t, "top/a", EntryType::Regular, 0o644, b"x");
            },
            "invalid source archive PAX record",
        );
    }
}

#[test]
fn reads_legacy_v7_directories() {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in [("top/", b"".as_slice()), ("top/d/", b""), ("top/d/a", b"x")] {
        let mut header = tar::Header::new_old();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        // A NUL type flag, as in the original V7 format.
        header.as_old_mut().linkflag = [0];
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append(&header, data).unwrap();
    }
    let v7 = tar.into_inner().unwrap();
    let expected = nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"d",
        b"node",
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
        b")",
        b")",
    ]);
    let result = nar_from_tarball(&v7, &sri(&expected), TarballLimits::default());
    assert_eq!(result.unwrap().archive.nar().unwrap(), expected);

    rejects(
        |t| raw(t, "top/d/", EntryType::Regular, 0o644, b"x"),
        "directory has contents",
    );
}

#[test]
fn charges_hard_link_copies() {
    let archive = gzip(|t| {
        raw(t, "top/a", EntryType::Regular, 0o644, &[0; 3000]);
        raw_link(t, "top/b", EntryType::Link, 0o644, b"", "top/a");
    });
    let limits = TarballLimits {
        nar_bytes: 5000,
        entries: 10,
    };
    let err = nar_from_tarball(&archive, ANY_HASH, limits).unwrap_err();
    assert!(
        err.to_string()
            .contains("archive content exceeds size limit"),
        "{err}"
    );
}

#[test]
fn last_modified_is_the_newest_entry_and_unpinned_archives_report_their_hash() {
    let entry = |tar: &mut tar::Builder<Vec<u8>>, path: &str, kind, mtime: u64| {
        let mut header = tar::Header::new_ustar();
        header.set_path(path).unwrap();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(0);
        header.set_mtime(mtime);
        header.set_cksum();
        tar.append(&header, &[][..]).unwrap();
    };
    let archive = gzip(|tar| {
        // Like libarchive, ignore the global header's own time.
        raw(
            tar,
            "pax_global_header",
            EntryType::XGlobalHeader,
            0o666,
            b"",
        );
        entry(tar, "repo/", EntryType::Directory, 1_700_000_000);
        entry(tar, "repo/a", EntryType::Regular, 1_600_000_000);
        // A PAX mtime overrides the header and keeps whole seconds.
        raw(
            tar,
            "PaxHeader",
            EntryType::XHeader,
            0o644,
            b"29 mtime=1800000000.75000000\n",
        );
        entry(tar, "repo/b", EntryType::Regular, 1);
    });
    let (unpinned, hash) = nar_from_unpinned_tarball(&archive, TarballLimits::default()).unwrap();
    assert_eq!(unpinned.last_modified, 1_800_000_000);
    assert_eq!(hash, sri(&unpinned.archive.nar().unwrap()));
    let pinned = nar_from_tarball(&archive, &hash, TarballLimits::default()).unwrap();
    assert_eq!(
        pinned.archive.nar().unwrap(),
        unpinned.archive.nar().unwrap()
    );
    assert_eq!(
        (pinned.top_level, pinned.last_modified),
        (unpinned.top_level, unpinned.last_modified)
    );
    let plain = gzip(|tar| entry(tar, "repo/a", EntryType::Regular, 5));
    assert_eq!(
        nar_from_unpinned_tarball(&plain, TarballLimits::default())
            .unwrap()
            .0
            .last_modified,
        5
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn file_data_spools_to_tempfile_past_threshold_and_preserves_nar_encoding() {
    let mut data = Data::new();
    let first = b"hello";
    let second = vec![0xab; (70 << 10) + 3];
    let r1 = data
        .read_entry_with_threshold(&mut first.as_slice(), first.len(), 1 << 20, None, 16)
        .unwrap();
    assert!(matches!(data, Data::Memory(_)));
    let r2 = data
        .read_entry_with_threshold(&mut second.as_slice(), second.len(), 1 << 20, None, 16)
        .unwrap();
    assert!(matches!(data, Data::File { .. }));
    assert_eq!(r1, 0..first.len());
    assert_eq!(r2, first.len()..first.len() + second.len());

    // Re-reading an earlier range (as hard links do) and reading a >64 KiB
    // unaligned range must match in-memory write_string output byte for byte.
    let mut expected = Limited {
        bytes: Vec::new(),
        max: 1 << 20,
    };
    let mut actual = Limited {
        bytes: Vec::new(),
        max: 1 << 20,
    };
    for (range, bytes) in [
        (r1.clone(), first.as_slice()),
        (r2, second.as_slice()),
        (r1, first.as_slice()),
    ] {
        write_string(&mut expected, bytes).unwrap();
        data.write_nar_string(&mut actual, range).unwrap();
    }
    assert_eq!(actual.bytes, expected.bytes);

    // Truncated reads fail closed in file-backed mode too.
    let err = data
        .read_entry_with_threshold(&mut b"short".as_slice(), 10, 1 << 20, None, 16)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Overflowing the limit fails before spilling.
    let mut mem = Data::new();
    let err = mem
        .read_entry_with_threshold(&mut [0u8; 32].as_slice(), 32, 20, None, 16)
        .unwrap_err();
    assert!(LimitExceeded::is_in(&err), "{err}");
    assert!(matches!(mem, Data::Memory(_)));
}

#[test]
fn fetchzip_counts_and_keeps_only_the_entries_it_lists() {
    let archive = gzip(|t| {
        raw(t, ".hidden", EntryType::Regular, 0o644, b"x");
        raw(t, "root/a", EntryType::Regular, 0o644, b"x");
    });
    let root = gzip(|t| raw(t, "root/a", EntryType::Regular, 0o644, b"x"));
    let (_, hash) = nar_from_unpinned_tarball(&root, TarballLimits::default()).unwrap();
    let run = |archive: &[u8], skip_hidden| {
        let zip = false;
        Fetchzip { zip, skip_hidden }.unpack(archive, &hash, TarballLimits::default())
    };
    assert_eq!(run(&root, false).unwrap().top_level, 1);
    assert_eq!(run(&archive, true).unwrap().archive.entries(), 2);
    let hidden = gzip(|t| raw(t, ".root/a", EntryType::Regular, 0o644, b"x"));
    run(&hidden, false).unwrap();
    for (archive, skip_hidden) in [(&archive, false), (&hidden, true)] {
        let error = run(archive, skip_hidden).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exactly one top-level entry"));
    }
}

#[test]
fn old_fetchzip_scripts_refuse_names_that_echo_takes_as_options() {
    for (name, option) in [
        ("-n", true),
        ("-neE", true),
        ("-", false),
        ("-nx", false),
        ("n", false),
    ] {
        let archive = gzip(|t| raw(t, &format!("{name}/f"), EntryType::Regular, 0o644, b"x"));
        let (_, hash) = nar_from_unpinned_tarball(&archive, TarballLimits::default()).unwrap();
        for skip_hidden in [false, true] {
            let zip = false;
            let result =
                Fetchzip { zip, skip_hidden }.unpack(&archive, &hash, TarballLimits::default());
            if option && skip_hidden {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Unsupported);
            } else {
                result.unwrap();
            }
        }
    }
}

/// `builtin:unpack-channel`: the lone top-level entry gets another name.
#[test]
fn renames_the_one_top_level_entry() {
    let limits = TarballLimits::default();
    let archive = gzip(|tar| {
        raw(tar, "top/", EntryType::Directory, 0o755, b"");
        raw(tar, "top/a", EntryType::Regular, 0o644, b"a");
    });
    let renamed = limits.unpack_renamed(&archive, "go").unwrap();
    let same = gzip(|tar| raw(tar, "root/go/a", EntryType::Regular, 0o644, b"a"));
    assert_eq!(renamed.nar().unwrap(), nar_of(&same).as_slice());
    // The new root is an entry too.
    let exact = |entries| TarballLimits { entries, ..limits };
    assert!(exact(3).unpack_renamed(&archive, "go").is_ok());
    let error = exact(2).unpack_renamed(&archive, "go").unwrap_err();
    assert!(error.to_string().contains("entry limit"), "{error}");
    let small = TarballLimits {
        nar_bytes: renamed.nar_size() - 1,
        ..limits
    };
    assert!(small.unpack_renamed(&archive, "go").is_err());
    for name in ["", ".", "..", "a/b", "/a", "a/", "a\0b"] {
        assert!(limits.unpack_renamed(&archive, name).is_err(), "{name:?}");
    }

    let none = gzip(|_| {});
    let two = gzip(|tar| {
        raw(tar, "a", EntryType::Regular, 0o644, b"a");
        raw(tar, ".b", EntryType::Regular, 0o644, b"b");
    });
    for archive in [none, two] {
        assert!(limits.unpack_renamed(&archive, "go").is_err());
    }
}

fn nar_of(archive: &[u8]) -> Vec<u8> {
    let limits = TarballLimits::default();
    read(archive, limits).unwrap().finish().unwrap().0
}

#[test]
fn reads_a_downloaded_nar_within_the_limits() {
    let limits = TarballLimits::default();
    let nar = nar_of(&github_style());
    let mut writer =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
    writer.write_all(&nar).unwrap();
    let packed = writer.finish().unwrap();
    let small = TarballLimits {
        nar_bytes: nar.len() - 1,
        ..limits
    };
    for (download, xz) in [(&nar, false), (&packed, true)] {
        let read = limits.unpack_nar(download.clone(), xz).unwrap();
        assert_eq!(read.nar().unwrap(), nar);
        assert!(small.unpack_nar(download.clone(), xz).is_err());
        assert!(limits.unpack_nar(download.clone(), !xz).is_err());
        let cut = download[..download.len() - 8].to_vec();
        assert!(limits.unpack_nar(cut, xz).is_err());
    }
    // Trailing bytes are not part of a NAR.
    let long = [&nar[..], b"\0\0\0\0\0\0\0\0"].concat();
    assert!(limits.unpack_nar(long, false).is_err());
}
