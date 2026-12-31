//! CPython 3.8 and 3.9 caches. The files are written here, byte by byte, in the
//! layout that Python itself was seen to write and read.

use super::*;
use crate::binary::{python::source_hash, rewrite_file};
use crate::tree::with_input_limit;

const MAGICS: [u16; 2] = [3413, 3425];

/// A cache of `source` with a constant: a header, then a code object of six
/// ints, eight objects, firstlineno and lnotab.
fn cache(magic: u16, flags: u8, source: &[u8], constant: &str) -> Vec<u8> {
    let key = u32::from(magic) | 0x0a0d << 16;
    let mut data = key.to_le_bytes().to_vec();
    data.extend([flags, 0, 0, 0]);
    data.extend(source_hash(key, source));
    data.push(0xe3);
    data.extend([0; 24]);
    data.extend(b"s\0\0\0\0)\x02z");
    data.push(constant.len() as u8);
    data.extend(constant.as_bytes());
    data.extend(b"N)\0)\0)\0)\0z\x04x.pyz\x01x\x01\0\0\0s\0\0\0\0");
    data
}

/// Relocate an object with `x.py`, or a link of that name to its store path,
/// and the cache. Returns the source and the cache as they are after it.
fn relocated(source: &str, cache: &[u8], link: bool) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let objects = jq();
    let input_root = private();
    for object in &objects {
        fs::create_dir(input(input_root.path(), object)).unwrap();
    }
    let lib = input(input_root.path(), &objects[5]).join("lib");
    fs::create_dir_all(lib.join("__pycache__")).unwrap();
    if link {
        fs::write(lib.join("y.py"), source).unwrap();
        symlink(
            format!("{}/lib/y.py", objects[5].store_path),
            lib.join("x.py"),
        )
        .unwrap();
    } else {
        fs::write(lib.join("x.py"), source).unwrap();
    }
    fs::write(lib.join("__pycache__/x.cpython-38.pyc"), cache).unwrap();
    let output = private();
    let report = relocate(input_root.path(), output.path(), private().path(), &objects)?;
    let lib = output
        .path()
        .join(report.objects[5].path.file_name().unwrap())
        .join("lib");
    let py = lib.join(if link { "y.py" } else { "x.py" });
    Ok((
        fs::read(py).unwrap(),
        fs::read(lib.join("__pycache__/x.cpython-38.pyc")).unwrap(),
    ))
}

#[test]
fn a_cache_with_a_store_path_records_the_relocated_source() {
    let path = &jq()[0].store_path;
    let source = format!("P = \"{path}\"\n");
    for magic in MAGICS {
        // A stale one stays stale, and an unchecked one keeps its hash.
        for (flags, of) in [(3, source.as_str()), (3, "other"), (1, &source)] {
            let before = cache(magic, flags, of.as_bytes(), path);
            let (py, pyc) = relocated(&source, &before, false).unwrap();
            assert_ne!(py, source.as_bytes());
            let local = std::str::from_utf8(&py[5..py.len() - 2]).unwrap();
            let fresh = flags == 3 && of == source;
            let of = if fresh { &py } else { of.as_bytes() };
            assert_eq!(pyc, cache(magic, flags, of, local));
        }
        // As in later versions, the source must be a file of the object.
        let error =
            relocated(&source, &cache(magic, 3, source.as_bytes(), path), true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }
}

// The transformation accepted these before it knew the two versions, so their
// results must stay as they were while its version does.
#[test]
fn a_cache_without_a_store_path_stays_as_it_was() {
    let path = &jq()[0].store_path;
    let source = format!("P = \"{path}\"[1]\n");
    for magic in MAGICS {
        for flags in [0, 1, 2, 3] {
            let mut truncated = cache(magic, flags, source.as_bytes(), "n");
            truncated.pop();
            for before in [cache(magic, flags, source.as_bytes(), "n"), truncated] {
                for link in [false, true] {
                    let (py, pyc) = relocated(&source, &before, link).unwrap();
                    assert_ne!(py, source.as_bytes());
                    assert_eq!(pyc, before);
                }
            }
        }
        with_input_limit(4096, || {
            let mut large = cache(magic, 3, source.as_bytes(), "n");
            large.resize(5000, 0);
            assert_eq!(relocated(&source, &large, false).unwrap().1, large);
        });
    }
}

#[test]
fn renaming_the_store_only_replaces_its_directory() {
    let objects = jq();
    let path = &objects[0].store_path;
    let paths = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let source = format!("P = \"{path}\"\n");
    let renamed = path.replace("/nix/store", "/tmp/abcde");
    for magic in MAGICS {
        for flags in [0, 1, 2, 3] {
            let mut data = cache(magic, flags, source.as_bytes(), path);
            let read = || Ok(Some(source.clone().into_bytes()));
            let done = rewrite_file(&mut data, &paths, &mut Report::default(), read).unwrap();
            assert!(done.changed);
            assert_eq!(data, cache(magic, flags, source.as_bytes(), &renamed));
        }
    }
}
