use super::{Paths, Report, StoreObject, binary, input, private, relocate};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const MAGIC: &[u8; 8] = b"\0ghcpkg\0";

/// Build a synthetic GHC binary package database (`package.cache`) byte sequence:
/// 8-byte magic, big-endian `major`, `minor`, `header_extra_len`, `header_extra`,
/// big-endian `ghc_part_len`, `ghc_part`, and `ghc_pkg_part`.
fn build_ghc_pkg_db(
    major: u32,
    minor: u32,
    header_extra: &[u8],
    ghc_part: &[u8],
    ghc_pkg_part: &[u8],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&major.to_be_bytes());
    bytes.extend_from_slice(&minor.to_be_bytes());
    bytes.extend_from_slice(&u32::try_from(header_extra.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(header_extra);
    bytes.extend_from_slice(&u32::try_from(ghc_part.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(ghc_part);
    bytes.extend_from_slice(ghc_pkg_part);
    bytes
}

fn fixture_paths() -> (StoreObject, Paths) {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ghc-9.8.4".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::new(Path::new("/tmp/p"), std::slice::from_ref(&object)).unwrap();
    (object, paths)
}

#[test]
fn relocates_ghc_pkg_db_v1_and_v2_with_and_without_header_extra() {
    let (object, paths) = fixture_paths();
    let relocated = paths.by_source[&object.store_path].to_str().unwrap();

    let ghc_part = format!("\0\x01{}/lib/ghc-9.8.4/lib\0", object.store_path);
    let ghc_pkg_part = format!("\0\x02{}/share/doc/ghc\0", object.store_path);
    let expected_payload =
        format!("\0\x01{relocated}/lib/ghc-9.8.4/lib\0\0\x02{relocated}/share/doc/ghc\0");

    for (major, minor, extra) in [
        (1, 0, b"".as_slice()),
        (2, 0, b"".as_slice()),
        (1, 3, b"\x00\x01extra-hdr".as_slice()),
        (2, 1, b"extra-v2-metadata".as_slice()),
    ] {
        let original = build_ghc_pkg_db(
            major,
            minor,
            extra,
            ghc_part.as_bytes(),
            ghc_pkg_part.as_bytes(),
        );
        let payload_start = 24 + extra.len();
        let mut bytes = original.clone();
        let mut report = Report::default();

        let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
        assert!(!sign);
        assert_eq!(report.ghc_pkg_db_files_changed, 1);
        assert_eq!(bytes.len(), original.len());
        assert_eq!(&bytes[..payload_start], &original[..payload_start]);
        assert_eq!(&bytes[payload_start..], expected_payload.as_bytes());
    }
}

#[test]
fn leaves_ghc_pkg_db_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let original = build_ghc_pkg_db(2, 0, b"", b"\0ghc-part\0", b"\0ghc-pkg-part\0");
    let mut bytes = original.clone();
    let mut report = Report::default();

    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(report.ghc_pkg_db_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_store_reference_in_ghc_pkg_db_header() {
    let (object, paths) = fixture_paths();
    let extra_with_ref = format!("\0{}/header\0", object.store_path);
    let mut bytes = build_ghc_pkg_db(
        2,
        0,
        extra_with_ref.as_bytes(),
        b"\0ghc-part\0",
        b"\0ghc-pkg-part\0",
    );
    let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn rejects_unknown_major_version_truncated_and_overflowing_ghc_pkg_db() {
    let (object, paths) = fixture_paths();
    let ghc_part = format!("\0{}/lib\0", object.store_path);

    // Unknown major versions (0 and 3).
    for bad_major in [0, 3, 99] {
        let mut bytes = build_ghc_pkg_db(bad_major, 0, b"", ghc_part.as_bytes(), b"");
        let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    // header_extra_len extends past EOF (or overflows with +4).
    for bad_extra_len in [200u32, u32::MAX] {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&bad_extra_len.to_be_bytes());
        bytes.extend_from_slice(ghc_part.as_bytes());
        let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    // ghc_part_len extends past EOF (or overflows).
    for bad_ghc_len in [u32::try_from(ghc_part.len() + 1).unwrap(), u32::MAX] {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&bad_ghc_len.to_be_bytes());
        bytes.extend_from_slice(ghc_part.as_bytes());
        let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn relocates_ghc_pkg_db_in_tree_and_verifies_report() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ghc-9.8.4".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let objects = std::slice::from_ref(&object);
    let source = private();
    let root = input(source.path(), &object);
    let dir = root.join("lib/ghc-9.8.4/lib/package.conf.d");
    fs::create_dir_all(&dir).unwrap();

    let ghc_part = format!("\0\x00\x01{}/lib/ghc-9.8.4/lib\0", object.store_path);
    let ghc_pkg_part = format!("\0{}/share/doc\0", object.store_path);
    let cache = build_ghc_pkg_db(2, 0, b"", ghc_part.as_bytes(), ghc_pkg_part.as_bytes());
    let empty_cache = build_ghc_pkg_db(2, 0, b"", b"\0no-store-ref\0", b"");
    fs::write(dir.join("package.cache"), &cache).unwrap();
    fs::write(dir.join("empty.cache"), &empty_cache).unwrap();

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.ghc_pkg_db_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );

    let dest = &report.objects[0].path;
    let rewritten = fs::read(dest.join("lib/ghc-9.8.4/lib/package.conf.d/package.cache")).unwrap();
    assert_eq!(rewritten.len(), cache.len());
    let expected = format!("{}/lib/ghc-9.8.4/lib", dest.display());
    assert!(
        rewritten
            .windows(expected.len())
            .any(|w| w == expected.as_bytes())
    );
    assert_eq!(
        fs::read(dest.join("lib/ghc-9.8.4/lib/package.conf.d/empty.cache")).unwrap(),
        empty_cache
    );
}

#[test]
fn counts_ghc_pkg_db_in_store_rename_mode() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ghc-9.8.4".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&object)).unwrap();
    let ghc_part = format!("\0{}/lib\0", object.store_path);
    let mut bytes = build_ghc_pkg_db(2, 0, b"", ghc_part.as_bytes(), b"");
    let mut report = Report::default();

    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(report.ghc_pkg_db_files_changed, 1);
    assert!(
        bytes
            .windows(b"/tmp/store/".len())
            .any(|w| w == b"/tmp/store/")
    );
}
