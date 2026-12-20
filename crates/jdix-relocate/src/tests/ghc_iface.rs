use super::{Paths, Report, StoreObject, binary};
use std::io::ErrorKind;
use std::path::Path;

const MAGIC_32: u32 = 0x0001_face;
const MAGIC_64: u32 = 0x01fa_ce64;

/// Build a synthetic GHC 9.x binary interface (`.hi` / `.dyn_hi`) byte vector
/// from scratch using the published header layout.
fn build_ghc_iface(magic: u32, version: &[u8], way: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&magic.to_be_bytes());
    bytes.push(version.len() as u8);
    bytes.extend_from_slice(version);
    bytes.push(way.len() as u8);
    bytes.extend_from_slice(way);
    // 16-byte source fingerprint + dummy binary payload containing NULs.
    bytes.extend_from_slice(&[0u8; 16]);
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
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
fn relocates_store_reference_in_ghc_dyn_hi_preserving_header_and_length() {
    let (object, paths) = fixture_paths();
    let payload = format!("{}/share/niv/sources.nix", object.store_path);
    let original = build_ghc_iface(MAGIC_64, b"912420261102", b"dyn", payload.as_bytes());
    let header_len = 4 + 1 + 12 + 1 + 3;
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.ghc_iface_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
    assert_eq!(&bytes[..header_len], &original[..header_len]);
    let relocated_prefix = paths.by_source[&object.store_path].to_str().unwrap();
    let expected = format!("{relocated_prefix}/share/niv/sources.nix");
    assert_eq!(&bytes[bytes.len() - expected.len()..], expected.as_bytes());
}

#[test]
fn relocates_store_reference_in_32bit_ghc_hi_with_empty_way() {
    let (object, paths) = fixture_paths();
    let payload = format!("{}/bin/helper", object.store_path);
    let original = build_ghc_iface(MAGIC_32, b"9101", b"", payload.as_bytes());
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.ghc_iface_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
}

#[test]
fn leaves_ghc_iface_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let original = build_ghc_iface(MAGIC_64, b"9124", b"dyn", b"plain-faststring");
    let mut bytes = original.clone();
    let mut report = Report::default();

    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.ghc_iface_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_malformed_or_unsupported_ghc_iface_with_store_reference() {
    let (object, paths) = fixture_paths();
    let payload = format!("{}/share/niv/sources.nix", object.store_path);

    // Non-digit version string.
    let mut bad_ver = build_ghc_iface(MAGIC_64, b"912x", b"dyn", payload.as_bytes());
    let err = binary::rewrite(&mut bad_ver, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Unsupported version length (< 3).
    let mut short_ver = build_ghc_iface(MAGIC_64, b"91", b"dyn", payload.as_bytes());
    let err = binary::rewrite(&mut short_ver, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    // Invalid way descriptor containing NUL.
    let mut bad_way = build_ghc_iface(MAGIC_64, b"9124", b"d\0n", payload.as_bytes());
    let err = binary::rewrite(&mut bad_way, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Way descriptor length > 63 (not a single-byte SLEB128 length).
    let mut long_way = Vec::new();
    long_way.extend_from_slice(&MAGIC_64.to_be_bytes());
    long_way.push(4);
    long_way.extend_from_slice(b"9124");
    long_way.push(64);
    long_way.extend_from_slice(&[b'a'; 64]);
    long_way.extend_from_slice(payload.as_bytes());
    let err = binary::rewrite(&mut long_way, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
}
