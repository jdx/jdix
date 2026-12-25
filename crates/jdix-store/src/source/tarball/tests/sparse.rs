//! Files with holes.
use super::*;

const KIB: usize = 1024;

/// A file as it is, and its parts with data.
fn middle() -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut file = vec![0; 300 * KIB];
    file[..6000].copy_from_slice(&b"start\n".repeat(1000));
    file[256 * KIB..][..8000].copy_from_slice(&b"end\n".repeat(2000));
    let parts = vec![(0, 8 * KIB), (256 * KIB, 8 * KIB), (300 * KIB, 0)];
    (file, parts)
}

fn stored(file: &[u8], parts: &[(usize, usize)]) -> Vec<u8> {
    let mut out = format!("{}\n", parts.len()).into_bytes();
    for (start, len) in parts {
        out.extend_from_slice(format!("{start}\n{len}\n").as_bytes());
    }
    out.resize(out.len().next_multiple_of(512), 0);
    for (start, len) in parts {
        out.extend_from_slice(&file[*start..][..*len]);
    }
    out
}

fn records(size: &str) -> Vec<u8> {
    pax(&[
        ("GNU.sparse.major", "1"),
        ("GNU.sparse.minor", "0"),
        ("GNU.sparse.name", "top/s"),
        ("GNU.sparse.realsize", size),
    ])
}

fn sparse(t: &mut tar::Builder<Vec<u8>>, mode: u32, records: &[u8], data: &[u8]) {
    raw(t, "top/PaxHeaders/s", EntryType::XHeader, 0o644, records);
    raw(t, "top/GNUSparseFile.1/s", EntryType::Regular, mode, data);
}

fn unpacked(archive: &[u8]) -> (String, TarballWork) {
    let mut work = TarballWork::default();
    let limits = TarballLimits::default();
    read_counted(archive, limits, &mut work).unwrap();
    let (_, hash) = nar_from_unpinned_tarball(archive, limits).unwrap();
    (hash, work)
}

#[test]
fn a_sparse_file_has_its_holes() {
    let (file, parts) = middle();
    let data = stored(&file, &parts);
    let with = |sparse_file: bool| {
        gzip(|t| {
            raw(t, "top/", EntryType::Directory, 0o755, b"");
            let flake = b"{ outputs = _: { }; }\n";
            raw(t, "top/flake.nix", EntryType::Regular, 0o644, flake);
            match sparse_file {
                true => sparse(t, 0o644, &records("307200"), &data),
                false => raw(t, "top/s", EntryType::Regular, 0o644, &file),
            }
            // The next entry is where it should be.
            raw(t, "top/z", EntryType::Regular, 0o644, b"after\n");
        })
    };
    let (hash, plain) = unpacked(&with(false));
    // From Nix 2.36.1, for this tree as GNU tar 1.35 archives it.
    assert_eq!(hash, "sha256-6yoZ9QDSevQmtylUitDdrOvN6pBGaqyIPMAmaiVOLXc=");
    let (found, work) = unpacked(&with(true));
    assert_eq!(found, hash);
    // What a small archive makes of its holes counts too.
    assert!(work.bytes >= file.len(), "{work:?} {plain:?}");
}

#[test]
fn holes_can_be_anywhere() {
    let mut file = vec![0; 40 * KIB + 7];
    for start in [4, 12, 40] {
        let end = file.len().min((start + 4) * KIB);
        file[start * KIB..end].fill(b'x');
    }
    for parts in [
        vec![(4 * KIB, 4 * KIB), (12 * KIB, 4 * KIB), (40 * KIB, 7)],
        // Next to each other, and with empty ones.
        vec![
            (0, 0),
            (0, 16 * KIB),
            (16 * KIB, 0),
            (16 * KIB, 24 * KIB + 7),
        ],
    ] {
        let size = file.len().to_string();
        let data = stored(&file, &parts);
        let archive = gzip(|t| {
            sparse(t, 0o755, &records(&size), &data);
            raw_link(t, "top/hard", EntryType::Link, 0o644, b"", "top/s");
        });
        let plain = gzip(|t| {
            raw(t, "top/s", EntryType::Regular, 0o755, &file);
            raw_link(t, "top/hard", EntryType::Link, 0o644, b"", "top/s");
        });
        assert_eq!(unpacked(&archive).0, unpacked(&plain).0);
    }
    // One that is a single hole.
    let archive = gzip(|t| sparse(t, 0o644, &records("70000"), &stored(&[], &[])));
    let plain = gzip(|t| raw(t, "top/s", EntryType::Regular, 0o644, &[0; 70000]));
    assert_eq!(unpacked(&archive).0, unpacked(&plain).0);
}

#[test]
fn rejects_a_sparse_file_with_a_wrong_map() {
    let block = |text: &str, more: usize| {
        let mut data = text.as_bytes().to_vec();
        data.resize(512 + more, 0);
        data
    };
    for (text, more) in [
        ("", 0),
        ("\n", 0),
        ("x\n", 0),
        ("-1\n", 0),
        ("99999999999999999999999\n", 0),
        // Not the size of the data.
        ("1\n0\n5\n", 4),
        ("1\n0\n5\n", 6),
        // Beyond the end, backwards and overlapping.
        ("1\n96\n5\n", 5),
        ("1\n18446744073709551615\n5\n", 5),
        ("2\n50\n5\n0\n5\n", 10),
        ("2\n0\n5\n4\n5\n", 10),
    ] {
        let data = block(text, more);
        rejects(|t| sparse(t, 0o644, &records("100"), &data), "invalid map");
    }
    let many = block("1048577\n", 0);
    rejects(
        |t| sparse(t, 0o644, &records("100"), &many),
        "too many parts",
    );
    for size in ["", "-1", "x"] {
        rejects(
            |t| sparse(t, 0o644, &records(size), &block("0\n", 0)),
            "invalid size",
        );
    }
    // Before anything is written.
    let archive = gzip(|t| sparse(t, 0o644, &records("99999999999"), &block("0\n", 0)));
    let err = nar_from_tarball(&archive, ANY_HASH, TarballLimits::default()).unwrap_err();
    assert!(LimitExceeded::is_in(&err), "{err}");
}

/// Their contents would be wrong without the map.
#[test]
fn rejects_other_sparse_formats() {
    let reason = "unsupported sparse file";
    for records in [
        // 0.0 and 0.1
        &[("GNU.sparse.size", "9"), ("GNU.sparse.numblocks", "0")][..],
        &[("GNU.sparse.size", "9"), ("GNU.sparse.map", "0,1")],
        &[("GNU.sparse.major", "1"), ("GNU.sparse.minor", "1")],
        &[("GNU.sparse.major", "2"), ("GNU.sparse.minor", "0")],
    ] {
        rejects(|t| sparse(t, 0o644, &pax(records), b"x"), reason);
    }
    rejects(
        |t| {
            raw(t, "x", EntryType::XHeader, 0o644, &records("9"));
            raw(t, "top/d/", EntryType::Directory, 0o755, b"");
        },
        reason,
    );
}
