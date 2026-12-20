use super::{Paths, Report, StoreObject, binary, input, private, relocate};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const MAGIC_32: u32 = 0x0001_face;
const MAGIC_64: u32 = 0x01fa_ce64;

fn push_uleb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Build a synthetic GHC 9.x binary interface byte sequence:
/// 4-byte big-endian magic, ULEB128-prefixed `hiVersion`, ULEB128-prefixed
/// `way_descr`, and raw payload bytes.
fn build_ghc_iface(magic: u32, version: &[u8], way: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&magic.to_be_bytes());
    push_uleb128(&mut bytes, version.len());
    bytes.extend_from_slice(version);
    push_uleb128(&mut bytes, way.len());
    bytes.extend_from_slice(way);
    bytes.extend_from_slice(payload);
    bytes
}

fn fixture_paths() -> (StoreObject, Paths) {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::new(Path::new("/tmp/p"), std::slice::from_ref(&object)).unwrap();
    (object, paths)
}

#[test]
fn relocates_store_reference_in_64bit_dyn_hi_preserving_header_and_length() {
    let (object, paths) = fixture_paths();
    let payload = format!("\0\x01\x02{}/share/demo\0\x03", object.store_path);
    let original = build_ghc_iface(MAGIC_64, b"9124", b"dyn", payload.as_bytes());
    let header_len = original.len() - payload.len();
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.ghc_iface_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
    assert_eq!(&bytes[..header_len], &original[..header_len]);

    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let expected = format!("\0\x01\x02{relocated}/share/demo\0\x03");
    assert_eq!(&bytes[header_len..], expected.as_bytes());
}

#[test]
fn relocates_32bit_and_empty_way_and_multiple_references() {
    let (object, paths) = fixture_paths();
    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let payload = format!(
        "\0{p}/bin/tool\0{p}/lib/libdemo.so\0",
        p = object.store_path
    );
    let expected_payload = format!("\0{relocated}/bin/tool\0{relocated}/lib/libdemo.so\0");

    for (magic, version, way) in [
        (MAGIC_32, b"912420261102".as_slice(), b"p_dyn".as_slice()),
        (MAGIC_64, b"9124".as_slice(), b"".as_slice()),
        (MAGIC_32, b"9066".as_slice(), b"debug-p".as_slice()),
    ] {
        let original = build_ghc_iface(magic, version, way, payload.as_bytes());
        let header_len = original.len() - payload.len();
        let mut bytes = original.clone();
        let mut report = Report::default();

        assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
        assert_eq!(report.ghc_iface_files_changed, 1);
        assert_eq!(bytes.len(), original.len());
        assert_eq!(&bytes[..header_len], &original[..header_len]);
        assert_eq!(&bytes[header_len..], expected_payload.as_bytes());
    }
}

#[test]
fn leaves_ghc_iface_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let original = build_ghc_iface(MAGIC_64, b"9124", b"", b"\0\x01plain-payload\0");
    let mut bytes = original.clone();
    let mut report = Report::default();

    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.ghc_iface_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_malformed_or_truncated_ghc_iface_headers_with_store_reference() {
    let (object, paths) = fixture_paths();
    let payload = format!("\0{}/lib\0", object.store_path);

    // Empty hiVersion.
    let mut empty_version = build_ghc_iface(MAGIC_64, b"", b"dyn", payload.as_bytes());
    let err = binary::rewrite(&mut empty_version, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Non-digit hiVersion.
    let mut bad_version = build_ghc_iface(MAGIC_64, b"9.12", b"dyn", payload.as_bytes());
    let err = binary::rewrite(&mut bad_version, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Invalid way_descr containing a slash or NUL.
    for bad_way in [
        b"dyn/bad".as_slice(),
        b"dyn\0".as_slice(),
        b"\xff".as_slice(),
    ] {
        let mut bytes = build_ghc_iface(MAGIC_64, b"9124", bad_way, payload.as_bytes());
        let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    // Truncated hiVersion (declared length larger than file).
    let mut trunc_version = Vec::new();
    trunc_version.extend_from_slice(&MAGIC_64.to_be_bytes());
    push_uleb128(&mut trunc_version, 200);
    trunc_version.extend_from_slice(b"9124");
    trunc_version.extend_from_slice(payload.as_bytes());
    let err = binary::rewrite(&mut trunc_version, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Truncated way_descr (declared length larger than file).
    let mut trunc_way = Vec::new();
    trunc_way.extend_from_slice(&MAGIC_64.to_be_bytes());
    push_uleb128(&mut trunc_way, 4);
    trunc_way.extend_from_slice(b"9124");
    push_uleb128(&mut trunc_way, 200);
    trunc_way.extend_from_slice(b"dyn");
    trunc_way.extend_from_slice(payload.as_bytes());
    let err = binary::rewrite(&mut trunc_way, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Non-canonical ULEB128 encoding for version length (0x84, 0x00 instead of 0x04).
    let mut non_canonical = Vec::new();
    non_canonical.extend_from_slice(&MAGIC_64.to_be_bytes());
    non_canonical.extend_from_slice(&[0x84, 0x00]);
    non_canonical.extend_from_slice(b"9124");
    push_uleb128(&mut non_canonical, 3);
    non_canonical.extend_from_slice(b"dyn");
    non_canonical.extend_from_slice(payload.as_bytes());
    let err = binary::rewrite(&mut non_canonical, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn relocates_ghc_iface_in_tree_and_verifies_report() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-niv-0.3.0".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let objects = std::slice::from_ref(&object);
    let source = private();
    let root = input(source.path(), &object);
    let dir = root.join("lib/ghc-9.12.4/Niv");
    fs::create_dir_all(&dir).unwrap();

    let payload = format!("\0\x00\x01{}/share/niv\0", object.store_path);
    let dyn_hi = build_ghc_iface(MAGIC_64, b"912420261102", b"dyn", payload.as_bytes());
    let hi = build_ghc_iface(MAGIC_64, b"912420261102", b"", b"\0no-store-ref\0");
    fs::write(dir.join("Cli.dyn_hi"), &dyn_hi).unwrap();
    fs::write(dir.join("Empty.hi"), &hi).unwrap();

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.ghc_iface_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );

    let dest = &report.objects[0].path;
    let rewritten = fs::read(dest.join("lib/ghc-9.12.4/Niv/Cli.dyn_hi")).unwrap();
    assert_eq!(rewritten.len(), dyn_hi.len());
    let expected = format!("{}/share/niv", dest.display());
    assert!(
        rewritten
            .windows(expected.len())
            .any(|w| w == expected.as_bytes())
    );
    assert_eq!(
        fs::read(dest.join("lib/ghc-9.12.4/Niv/Empty.hi")).unwrap(),
        hi
    );
}

#[test]
fn counts_ghc_iface_in_store_rename_mode() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&object)).unwrap();
    let payload = format!("\0{}/lib\0", object.store_path);
    let mut bytes = build_ghc_iface(MAGIC_64, b"9124", b"dyn", payload.as_bytes());
    let mut report = Report::default();

    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(report.ghc_iface_files_changed, 1);
    assert!(
        bytes
            .windows(b"/tmp/store/".len())
            .any(|w| w == b"/tmp/store/")
    );
}
