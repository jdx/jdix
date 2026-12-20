use super::{Paths, Report, StoreObject, binary};
use std::io::ErrorKind;
use std::path::Path;

const HEADER_LEN: usize = 112;
const MAGIC: &[u8; 16] = b"GOBJ\nMETADATA\r\n\x1a";

/// Build a synthetic GObject Introspection typelib v4.0 byte vector from
/// scratch using only the published header layout.
fn build_typelib(shared_library: &[u8]) -> Vec<u8> {
    let namespace = b"Demo\0";
    let nsversion = b"1.0\0";
    let mut bytes = vec![0u8; HEADER_LEN];
    bytes[..16].copy_from_slice(MAGIC);
    bytes[0x10] = 4; // major_version
    bytes[0x11] = 0; // minor_version

    let ns_off = bytes.len() as u32;
    bytes.extend_from_slice(namespace);
    let ver_off = bytes.len() as u32;
    bytes.extend_from_slice(nsversion);
    let lib_off = bytes.len() as u32;
    bytes.extend_from_slice(shared_library);

    let total = bytes.len() as u32;
    bytes[0x28..0x2c].copy_from_slice(&total.to_le_bytes());
    bytes[0x2c..0x30].copy_from_slice(&ns_off.to_le_bytes());
    bytes[0x30..0x34].copy_from_slice(&ver_off.to_le_bytes());
    bytes[0x34..0x38].copy_from_slice(&lib_off.to_le_bytes());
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
fn relocates_store_reference_in_typelib_preserving_header_and_length() {
    let (object, paths) = fixture_paths();
    let lib = format!("{}/lib/libdemo-1.so.0\0", object.store_path);
    let original = build_typelib(lib.as_bytes());
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.typelib_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
    assert_eq!(&bytes[..HEADER_LEN], &original[..HEADER_LEN]);
    let relocated_prefix = paths.by_source[&object.store_path].to_str().unwrap();
    let expected = format!("{relocated_prefix}/lib/libdemo-1.so.0\0");
    assert_eq!(&bytes[bytes.len() - expected.len()..], expected.as_bytes());
}

#[test]
fn leaves_typelib_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let original = build_typelib(b"libdemo-1.so.0\0");
    let mut bytes = original.clone();
    let mut report = Report::default();

    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.typelib_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_malformed_or_unsupported_typelib_with_store_reference() {
    let (object, paths) = fixture_paths();
    let lib = format!("{}/lib/libdemo-1.so.0\0", object.store_path);

    // Unsupported major version.
    let mut wrong_major = build_typelib(lib.as_bytes());
    wrong_major[0x10] = 5;
    let err = binary::rewrite(&mut wrong_major, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    // Size mismatch (truncated or big-endian).
    let mut wrong_size = build_typelib(lib.as_bytes());
    let bad_size = (wrong_size.len() as u32) + 4;
    wrong_size[0x28..0x2c].copy_from_slice(&bad_size.to_le_bytes());
    let err = binary::rewrite(&mut wrong_size, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    // Unterminated shared_library string.
    let mut unterminated =
        build_typelib(format!("{}/lib/libdemo-1.so.0", object.store_path).as_bytes());
    let err = binary::rewrite(&mut unterminated, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Out-of-bounds shared_library offset.
    let mut oob = build_typelib(lib.as_bytes());
    let len = oob.len() as u32;
    oob[0x34..0x38].copy_from_slice(&len.to_le_bytes());
    let err = binary::rewrite(&mut oob, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}
