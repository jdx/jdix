use super::{Paths, Report, StoreObject, binary, input, private, relocate};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

/// Build a synthetic GHC `.hie` byte sequence:
/// `b"HIE"`, `<hieVersion>\n`, `<ghcVersion>\n`, and raw `BinMem` payload bytes.
fn build_ghc_hie(hie_version: &[u8], ghc_version: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"HIE");
    bytes.extend_from_slice(hie_version);
    bytes.push(b'\n');
    bytes.extend_from_slice(ghc_version);
    bytes.push(b'\n');
    bytes.extend_from_slice(payload);
    bytes
}

fn fixture_paths() -> (StoreObject, Paths) {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-niv-0.2.2".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::new(Path::new("/tmp/p"), std::slice::from_ref(&object)).unwrap();
    (object, paths)
}

#[test]
fn relocates_store_references_across_ghc_9_hie_headers() {
    let (object, paths) = fixture_paths();
    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let payload = format!(
        "\0\x00\x00\x20\0\x00\x00\x40{p}/share/niv\0{p}/lib/libniv.so\0",
        p = object.store_path
    );
    let expected_payload =
        format!("\0\x00\x00\x20\0\x00\x00\x40{relocated}/share/niv\0{relocated}/lib/libniv.so\0");

    for (hie_version, ghc_version) in [
        (b"9066".as_slice(), b"9.6.6".as_slice()),
        (b"9084".as_slice(), b"9.8.4".as_slice()),
        (b"9101".as_slice(), b"9.10.1-alpha1".as_slice()),
        (b"9124".as_slice(), b"9.12.4_rc1".as_slice()),
    ] {
        let original = build_ghc_hie(hie_version, ghc_version, payload.as_bytes());
        let header_len = original.len() - payload.len();
        let mut bytes = original.clone();
        let mut report = Report::default();

        let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
        assert!(!sign);
        assert_eq!(report.ghc_iface_files_changed, 1);
        assert_eq!(bytes.len(), original.len());
        assert_eq!(&bytes[..header_len], &original[..header_len]);
        assert_eq!(&bytes[header_len..], expected_payload.as_bytes());
    }
}

#[test]
fn leaves_ghc_hie_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let original = build_ghc_hie(b"9084", b"9.8.4", b"\0\x00\x00\x10\0\x00\x00\x20plain\0");
    let mut bytes = original.clone();
    let mut report = Report::default();

    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.ghc_iface_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_store_reference_in_ghc_hie_header() {
    let (object, paths) = fixture_paths();
    let payload = b"\0\x00\x00\x10\0\x00\x00\x20payload\0";

    // Store reference in hieVersion line (starts with a digit so is_ghc_hie matches).
    let hie_ver_with_ref = format!("9{}", object.store_path);
    let mut in_hie_ver = build_ghc_hie(hie_ver_with_ref.as_bytes(), b"9.8.4", payload);
    let err = binary::rewrite(&mut in_hie_ver, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Store reference in ghcVersion line.
    let mut in_ghc_ver = build_ghc_hie(b"9084", object.store_path.as_bytes(), payload);
    let err = binary::rewrite(&mut in_ghc_ver, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn rejects_malformed_or_truncated_ghc_hie_headers_with_store_reference() {
    let (object, paths) = fixture_paths();
    let payload = format!("\0\x00\x00\x10\0\x00\x00\x20{}/share\0", object.store_path);

    // Non-digit hieVersion.
    let mut bad_hie_ver = build_ghc_hie(b"908a", b"9.8.4", payload.as_bytes());
    assert_eq!(
        binary::rewrite(&mut bad_hie_ver, &paths, &mut Report::default())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );

    // Overlong hieVersion (> 16 bytes).
    let mut long_hie_ver = build_ghc_hie(b"12345678901234567", b"9.8.4", payload.as_bytes());
    assert_eq!(
        binary::rewrite(&mut long_hie_ver, &paths, &mut Report::default())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );

    // Malformed ghcVersion: empty, missing dot, non-digit start, invalid char, overlong (> 64 bytes).
    let long_ghc_ver = format!("9.{}", "0".repeat(63));
    for bad_ghc_ver in [
        b"".as_slice(),
        b"984".as_slice(),
        b"v9.8.4".as_slice(),
        b"9.8/4".as_slice(),
        b"9.8 4".as_slice(),
        long_ghc_ver.as_bytes(),
    ] {
        let mut bytes = build_ghc_hie(b"9084", bad_ghc_ver, payload.as_bytes());
        assert_eq!(
            binary::rewrite(&mut bytes, &paths, &mut Report::default())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    // Missing first newline (binary payload).
    let mut no_nl1 = format!("HIE9084\0{}/share\0", object.store_path).into_bytes();
    assert_eq!(
        binary::rewrite(&mut no_nl1, &paths, &mut Report::default())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );

    // Missing second newline (binary payload).
    let mut no_nl2 = format!("HIE9084\n9.8.4\0{}/share\0", object.store_path).into_bytes();
    assert_eq!(
        binary::rewrite(&mut no_nl2, &paths, &mut Report::default())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn relocates_plain_text_starting_with_hie_prefix_as_text() {
    let (object, paths) = fixture_paths();
    let relocated = paths.by_source[&object.store_path].to_str().unwrap();

    for prefix in ["HIERARCHY=", "HIE1=", "HIE9084 "] {
        let mut bytes = format!("{prefix}{}/share/niv\n", object.store_path).into_bytes();
        let mut report = Report::default();

        assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
        assert_eq!(report.text_files_changed, 1);
        assert_eq!(report.ghc_iface_files_changed, 0);
        assert_eq!(bytes, format!("{prefix}{relocated}/share/niv\n").as_bytes());
    }

    // Store-rename mode also counts NUL-free UTF-8 text starting with HIE<digit> as text.
    let store_paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&object)).unwrap();
    let mut bytes = format!("HIE1={}/share/niv\n", object.store_path).into_bytes();
    let mut report = Report::default();
    assert!(!binary::rewrite(&mut bytes, &store_paths, &mut report).unwrap());
    assert_eq!(report.text_files_changed, 1);
    assert_eq!(report.ghc_iface_files_changed, 0);
}

#[test]
fn relocates_ghc_hie_in_tree_and_verifies_report() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-niv-0.2.2".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let objects = std::slice::from_ref(&object);
    let source = private();
    let root = input(source.path(), &object);
    let dir = root.join("extra-compilation-artifacts/hie");
    fs::create_dir_all(&dir).unwrap();

    let payload = format!(
        "\0\x00\x00\x10\0\x00\x00\x20{}/share/niv\0",
        object.store_path
    );
    let with_ref = build_ghc_hie(b"9084", b"9.8.4", payload.as_bytes());
    let without_ref = build_ghc_hie(b"9084", b"9.8.4", b"\0\x00\x00\x10\0\x00\x00\x20no-ref\0");
    fs::write(dir.join("Paths_niv.hie"), &with_ref).unwrap();
    fs::write(dir.join("Empty.hie"), &without_ref).unwrap();

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.ghc_iface_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );

    let dest = &report.objects[0].path;
    let rewritten = fs::read(dest.join("extra-compilation-artifacts/hie/Paths_niv.hie")).unwrap();
    assert_eq!(rewritten.len(), with_ref.len());
    let expected = format!("{}/share/niv", dest.display());
    assert!(
        rewritten
            .windows(expected.len())
            .any(|w| w == expected.as_bytes())
    );
    assert_eq!(
        fs::read(dest.join("extra-compilation-artifacts/hie/Empty.hie")).unwrap(),
        without_ref
    );
}

#[test]
fn counts_ghc_hie_in_store_rename_mode() {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-niv-0.2.2".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&object)).unwrap();
    let payload = format!("\0\x00\x00\x10\0\x00\x00\x20{}/share\0", object.store_path);
    let mut bytes = build_ghc_hie(b"9084", b"9.8.4", payload.as_bytes());
    let mut report = Report::default();

    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(report.ghc_iface_files_changed, 1);
    assert!(
        bytes
            .windows(b"/tmp/store/".len())
            .any(|w| w == b"/tmp/store/")
    );
}
