use super::{Paths, Report, StoreObject, binary, private, relocate};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const MAGIC: u32 = 0xCAFE_DADA;
const HEADER_LEN: usize = 28;

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn put_u32(self, out: &mut Vec<u8>, value: u32) {
        match self {
            Self::Little => out.extend_from_slice(&value.to_le_bytes()),
            Self::Big => out.extend_from_slice(&value.to_be_bytes()),
        }
    }

    fn write_u32(self, slice: &mut [u8], value: u32) {
        match self {
            Self::Little => slice.copy_from_slice(&value.to_le_bytes()),
            Self::Big => slice.copy_from_slice(&value.to_be_bytes()),
        }
    }
}

struct ResourceSpec<'a> {
    bytes: &'a [u8],
    compressed: u64,
    extra_attr: Option<(u8, u64)>,
}

fn push_attr(out: &mut Vec<u8>, kind: u8, value: u64) {
    let be = value.to_be_bytes();
    let first_nonzero = be.iter().position(|&b| b != 0).unwrap_or(7);
    let len = 8 - first_nonzero;
    out.push((kind << 3) | ((len as u8) - 1));
    out.extend_from_slice(&be[first_nonzero..]);
}

/// Build a synthetic OpenJDK `jimage` archive from scratch using the JEP 220
/// header, index tables, locations pool, strings pool, and resource payloads.
/// Returns `(bytes, index_end)`.
fn build_jimage(
    endian: Endian,
    resources: &[ResourceSpec<'_>],
    strings: &[u8],
    gap_after_first: &[u8],
) -> (Vec<u8>, usize) {
    let mut locations = vec![0u8]; // sentinel at offset 0
    let mut offsets = Vec::with_capacity(resources.len());
    let mut payload = Vec::new();

    for (idx, res) in resources.iter().enumerate() {
        let loc_off = locations.len() as u32;
        offsets.push(loc_off);

        let res_off = payload.len() as u64;
        payload.extend_from_slice(res.bytes);
        if idx == 0 {
            payload.extend_from_slice(gap_after_first);
        }

        // Point MODULE at offset 0 in strings if non-empty.
        if !strings.is_empty() {
            push_attr(&mut locations, 1, 0);
        }
        push_attr(&mut locations, 5, res_off);
        if res.compressed != 0 {
            push_attr(&mut locations, 6, res.compressed);
        }
        push_attr(&mut locations, 7, res.bytes.len() as u64);
        if let Some((kind, val)) = res.extra_attr {
            push_attr(&mut locations, kind, val);
        }
        locations.push(0); // END
    }

    let table_length = resources.len() as u32;
    let mut out = Vec::new();
    endian.put_u32(&mut out, MAGIC);
    endian.put_u32(&mut out, 1 << 16); // version 1.0
    endian.put_u32(&mut out, 0); // flags
    endian.put_u32(&mut out, table_length); // resource_count
    endian.put_u32(&mut out, table_length); // table_length
    endian.put_u32(&mut out, locations.len() as u32);
    endian.put_u32(&mut out, strings.len() as u32);
    // redirect table (zeros)
    for _ in 0..resources.len() {
        endian.put_u32(&mut out, 0);
    }
    // offsets table
    for off in offsets {
        endian.put_u32(&mut out, off);
    }
    out.extend_from_slice(&locations);
    out.extend_from_slice(strings);
    let index_end = out.len();
    out.extend_from_slice(&payload);
    (out, index_end)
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
fn relocates_store_reference_in_le_jimage_preserving_index_and_length() {
    let (object, paths) = fixture_paths();
    let prop = format!("tool={}/bin/tool\n", object.store_path);
    let mut class_like = b"\xca\xfe\xba\xbe\x00\x00\x00\x41".to_vec();
    class_like.extend_from_slice(format!("{}/lib/libdemo.so\0", object.store_path).as_bytes());

    let (original, index_end) = build_jimage(
        Endian::Little,
        &[
            ResourceSpec {
                bytes: prop.as_bytes(),
                compressed: 0,
                extra_attr: None,
            },
            ResourceSpec {
                bytes: &class_like,
                compressed: 0,
                extra_attr: Some((8, 0)), // PREVIEW_FLAGS
            },
        ],
        b"\0demo.mod\0",
        b"",
    );
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.jimage_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
    assert_eq!(&bytes[..index_end], &original[..index_end]);

    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let expected_prop = format!("tool={relocated}/bin/tool\n");
    assert_eq!(
        &bytes[index_end..index_end + expected_prop.len()],
        expected_prop.as_bytes()
    );
    let expected_lib = format!("{relocated}/lib/libdemo.so\0");
    assert!(bytes[index_end + expected_prop.len()..].ends_with(expected_lib.as_bytes()));
}

#[test]
fn relocates_store_reference_in_be_jimage_preserving_index_and_length() {
    let (object, paths) = fixture_paths();
    let prop = format!("tool={}/bin/tool\n", object.store_path);
    let (original, index_end) = build_jimage(
        Endian::Big,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: None,
        }],
        b"\0demo.mod\0",
        b"",
    );
    let mut bytes = original.clone();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.jimage_files_changed, 1);
    assert_eq!(bytes.len(), original.len());
    assert_eq!(&bytes[..index_end], &original[..index_end]);

    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let expected = format!("tool={relocated}/bin/tool\n");
    assert_eq!(&bytes[index_end..], expected.as_bytes());
}

#[test]
fn relocates_store_reference_in_v1_1_jimage() {
    let (object, paths) = fixture_paths();
    let prop = format!("tool={}/bin/tool\n", object.store_path);
    let (mut bytes, index_end) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: Some((8, 1)), // PREVIEW_FLAGS
        }],
        b"\0demo.mod\0",
        b"",
    );
    Endian::Little.write_u32(&mut bytes[4..8], (1 << 16) | 1); // version 1.1
    let original_index = bytes[..index_end].to_vec();
    let mut report = Report::default();

    let sign = binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(!sign);
    assert_eq!(report.jimage_files_changed, 1);
    assert_eq!(&bytes[..index_end], original_index.as_slice());

    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    let expected = format!("tool={relocated}/bin/tool\n");
    assert_eq!(&bytes[index_end..], expected.as_bytes());
}

#[test]
fn leaves_jimage_without_store_reference_unchanged() {
    let (_, paths) = fixture_paths();
    let (original, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: b"tool=/usr/bin/tool\n",
            compressed: 19,
            extra_attr: None,
        }],
        b"\0demo.mod\0",
        b"",
    );
    let mut bytes = original.clone();
    let mut report = Report::default();

    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.jimage_files_changed, 0);
    assert_eq!(bytes, original);
}

#[test]
fn rejects_store_reference_in_jimage_index_section() {
    let (object, paths) = fixture_paths();
    let strings = format!("\0{}/lib/libdemo.so\0", object.store_path);
    let (mut bytes, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: b"clean resource",
            compressed: 0,
            extra_attr: None,
        }],
        strings.as_bytes(),
        b"",
    );

    let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
}

#[test]
fn rejects_compressed_resource_in_jimage() {
    let (object, paths) = fixture_paths();
    let prop = format!("tool={}/bin/tool\n", object.store_path);
    let (mut bytes, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: prop.len() as u64,
            extra_attr: None,
        }],
        b"\0demo.mod\0",
        b"",
    );

    let err = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
}

#[test]
fn rejects_store_reference_outside_or_spanning_resource_payload() {
    let (object, paths) = fixture_paths();
    let ref_bytes = format!("{}/bin/tool", object.store_path);

    // Reference in gap between resources.
    let (mut in_gap, _) = build_jimage(
        Endian::Little,
        &[
            ResourceSpec {
                bytes: b"res1",
                compressed: 0,
                extra_attr: None,
            },
            ResourceSpec {
                bytes: b"res2",
                compressed: 0,
                extra_attr: None,
            },
        ],
        b"\0",
        ref_bytes.as_bytes(),
    );
    let err = binary::rewrite(&mut in_gap, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Reference spanning across two adjacent resources.
    let split = 20;
    let (mut spanning, _) = build_jimage(
        Endian::Little,
        &[
            ResourceSpec {
                bytes: &ref_bytes.as_bytes()[..split],
                compressed: 0,
                extra_attr: None,
            },
            ResourceSpec {
                bytes: &ref_bytes.as_bytes()[split..],
                compressed: 0,
                extra_attr: None,
            },
        ],
        b"\0",
        b"",
    );
    let err = binary::rewrite(&mut spanning, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn rejects_malformed_or_unsupported_jimage_header_and_locations() {
    let (object, paths) = fixture_paths();
    let prop = format!("tool={}/bin/tool\n", object.store_path);

    // Unsupported versions (1.2 and 2.0).
    for bad_version in [(1 << 16) | 2, 2 << 16] {
        let (mut bad_ver, _) = build_jimage(
            Endian::Little,
            &[ResourceSpec {
                bytes: prop.as_bytes(),
                compressed: 0,
                extra_attr: None,
            }],
            b"\0",
            b"",
        );
        Endian::Little.write_u32(&mut bad_ver[4..8], bad_version);
        let err = binary::rewrite(&mut bad_ver, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    // Non-zero flags.
    let (mut bad_flags, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: None,
        }],
        b"\0",
        b"",
    );
    Endian::Little.write_u32(&mut bad_flags[8..12], 1);
    let err = binary::rewrite(&mut bad_flags, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    // Truncated index section (strings_size past EOF).
    let (mut bad_index, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: None,
        }],
        b"\0",
        b"",
    );
    let bad_index_len = bad_index.len() as u32;
    Endian::Little.write_u32(&mut bad_index[24..28], bad_index_len);
    let err = binary::rewrite(&mut bad_index, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Out-of-bounds location offset in offsets table.
    let (mut bad_loc_off, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: None,
        }],
        b"\0",
        b"",
    );
    // table_length == 1, so offsets table is at HEADER_LEN + 4..HEADER_LEN + 8.
    Endian::Little.write_u32(&mut bad_loc_off[HEADER_LEN + 4..HEADER_LEN + 8], 9999);
    let err = binary::rewrite(&mut bad_loc_off, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);

    // Unknown location attribute kind (9).
    let (mut bad_attr, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: Some((9, 1)),
        }],
        b"\0",
        b"",
    );
    let err = binary::rewrite(&mut bad_attr, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    // Nested ZIP archive inside an uncompressed resource.
    let mut fake_zip = b"PK\x03\x04".to_vec();
    fake_zip.extend_from_slice(prop.as_bytes());
    let (mut with_zip, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: &fake_zip,
            compressed: 0,
            extra_attr: None,
        }],
        b"\0",
        b"",
    );
    let err = binary::rewrite(&mut with_zip, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
}

#[test]
fn relocates_jimage_in_tree_and_verifies_report() {
    let extracted = private();
    let prefix = private();
    let name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-openjdk-21";
    let object = StoreObject {
        store_path: format!("/nix/store/{name}"),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let lib_dir = extracted.path().join(name).join("lib");
    fs::create_dir_all(&lib_dir).unwrap();
    let prop = format!("home={}/lib\n", object.store_path);
    let (modules, _) = build_jimage(
        Endian::Little,
        &[ResourceSpec {
            bytes: prop.as_bytes(),
            compressed: 0,
            extra_attr: None,
        }],
        b"\0java.base\0",
        b"",
    );
    fs::write(lib_dir.join("modules"), &modules).unwrap();

    let report = relocate(
        extracted.path(),
        prefix.path(),
        prefix.path(),
        std::slice::from_ref(&object),
    )
    .unwrap();
    assert_eq!(report.jimage_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
}
