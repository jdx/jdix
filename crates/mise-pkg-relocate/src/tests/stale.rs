//! A ZIP's checksums cover the bytes a rewrite changes. A file that is also
//! one, whatever its leading bytes make of it, is refused if a rewrite
//! changed anything, when relocating or renaming the store.

use super::{input, jq, private, relocate, store::pyc, support, then_zip};
use crate::{Report, binary, paths::Paths};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

fn refused(data: &mut [u8], paths: &Paths) {
    let error = binary::rewrite(data, paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("ZIP archive"), "{error}");
}

/// A ZIP central directory record and the end record that finds it, all
/// ASCII, so a CPython string constant can hold them: a cache whose marshal
/// stream parses and that is also a ZIP.
fn zip_records() -> String {
    let mut records = b"PK\x01\x02".to_vec();
    records.extend([0; 42]);
    records.extend(b"PK\x05\x06");
    records.extend([0; 8]);
    records.extend(46u32.to_le_bytes());
    records.extend([0; 6]);
    String::from_utf8(records).unwrap()
}

#[test]
fn rewrites_refuse_formats_that_are_also_zips() {
    let objects = jq();
    let path = &objects[0].store_path;
    let relocating = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let renaming = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let records = zip_records();
    let macho = support::macho(&format!("{path}/lib/libjq.dylib"), &format!("{path}/lib"));
    // Each file and, without the ZIP, how the same format is written.
    let formats = [
        // A marshal stream must end with the code object, so the records
        // sit in its last string constant.
        (
            "CPython bytecode",
            pyc(1, &[path, &records]),
            pyc(1, &[path]),
        ),
        (
            "ELF",
            then_zip(support::elf(path, path)),
            support::elf(path, path),
        ),
        ("Mach-O", then_zip(macho.clone()), macho),
    ];
    for (format, zip, file) in formats {
        assert!(binary::archive_in(&zip).unwrap() == Some("ZIP"), "{format}");
        for paths in [&relocating, &renaming] {
            // The format alone rewrites.
            let mut data = file.clone();
            binary::rewrite(&mut data, paths, &mut Report::default()).unwrap();
            assert_ne!(data, file, "{format}");
            refused(&mut zip.clone(), paths);
        }
    }
    // Without a reference such a file copies unchanged.
    let plain = pyc(1, &["no store path", &records]);
    for paths in [&relocating, &renaming] {
        let mut data = plain.clone();
        assert!(!binary::rewrite(&mut data, paths, &mut Report::default()).unwrap());
        assert_eq!(data, plain);
    }
}

/// A checked cache records its relocated source's hash, which changes
/// bytes a ZIP's checksums cover even when no string in it changes.
#[test]
fn checked_python_caches_that_are_also_zips_keep_their_checksums() {
    let objects = jq();
    let jq = &objects[5];
    // The cache holds no store path; only its source does.
    let text = format!("CHAR = \"{}\"[1]\n", objects[0].store_path);
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let lib = input(source.path(), jq).join("lib");
    fs::create_dir_all(lib.join("__pycache__")).unwrap();
    fs::write(lib.join("x.py"), &text).unwrap();
    let cache = lib.join("__pycache__/x.cpython-312.pyc");
    fs::write(&cache, super::checked_pyc(text.as_bytes())).unwrap();
    relocate(source.path(), private().path(), private().path(), &objects).unwrap();

    fs::write(&cache, then_zip(super::checked_pyc(text.as_bytes()))).unwrap();
    let error = relocate(source.path(), private().path(), private().path(), &objects).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("ZIP archive"), "{error}");
}
