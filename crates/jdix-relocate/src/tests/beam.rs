//! Erlang modules built from their layout, with no compiler output.

use super::{Paths, Report, StoreObject, binary, input, private, relocate};
use proptest::prelude::*;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

fn number(len: usize) -> [u8; 4] {
    (len as u32).to_be_bytes()
}

/// Data after its length in 32 bits.
fn sized(data: &[u8]) -> Vec<u8> {
    [&number(data.len()), data].concat()
}

fn module(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = b"BEAM".to_vec();
    for (name, data) in chunks {
        body.extend(*name);
        body.extend(sized(data));
        body.resize(body.len().next_multiple_of(4), 0);
    }
    [b"FOR1".to_vec(), sized(&body)].concat()
}

fn binary(data: &[u8]) -> Vec<u8> {
    [vec![109], sized(data)].concat()
}

fn string(text: &str) -> Vec<u8> {
    let len = (text.len() as u16).to_be_bytes();
    [&[107], len.as_slice(), text.as_bytes()].concat()
}

/// A tuple of every kind of term, around strings that hold `path`.
fn term(path: &str) -> Vec<u8> {
    let long = format!("{}{path}/include", "-I ".repeat(200));
    let terms: &[&[u8]] = &[
        // The next byte is the letter `a`, which could continue the name.
        &string(path),
        &[97, 1],
        &[98, 0, 0, 0, 1],
        &[70, 0x3f, 0xf0, 0, 0, 0, 0, 0, 0],
        &[100, 0, 2, b'o', b'k'],
        &[118, 0, 2, b'o', b'k'],
        &[115, 2, b'o', b'k'],
        &[119, 2, b'o', b'k'],
        &binary(path.as_bytes()),
        &[110, 2, 1, 1, 2],
        &[111, 0, 0, 0, 2, 0, 1, 2],
        &[77, 0, 0, 0, 2, 3, 0xff, 0xe0],
        // `fun ok:ok/1`.
        &[113, 119, 2, b'o', b'k', 119, 2, b'o', b'k', 97, 1],
        // `[<<Long>>, "path/lib" | nil]`.
        &[108, 0, 0, 0, 2],
        &binary(long.as_bytes()),
        &string(&format!("{path}/lib")),
        &[106],
        // `#{<<"path">> => {"path"}}`.
        &[116, 0, 0, 0, 1],
        &binary(path.as_bytes()),
        &[105, 0, 0, 0, 1],
        &string(path),
        &binary(b""),
    ];
    [&[104, 16], terms.concat().as_slice()].concat()
}

fn versioned(term: &[u8]) -> Vec<u8> {
    [&[131], term].concat()
}

/// Three items and switches between files, with each length of number.
const ITEMS: &[u8] = &[
    0x12, 0x11, 0x09, 0x20, 0x0a, 0x01, 0x1a, 0, 1, 0x39, 1, 2, 3,
];

fn lines(items: usize, encoded: &[u8], names: &[&str]) -> Vec<u8> {
    let mut data = [0, 0, 7, items, names.len()].map(number).concat();
    data.extend(encoded);
    for name in names {
        data.extend((name.len() as u16).to_be_bytes());
        data.extend(name.as_bytes());
    }
    data
}

fn literals(terms: &[Vec<u8>]) -> Vec<u8> {
    let mut data = [0, terms.len()].map(number).concat();
    terms.iter().for_each(|term| data.extend(sized(term)));
    data
}

fn atoms() -> (&'static [u8; 4], Vec<u8>) {
    (b"AtU8", b"\0\0\0\x01\x06karuta".to_vec())
}

/// A module with `path` wherever compilers put one.
fn full(path: &str) -> Vec<u8> {
    let include = format!("{path}/lib/parsetools/include/yeccpre.hrl");
    module(&[
        atoms(),
        (b"Code", vec![0, 0, 0, 16, 0, 0, 0, 0, 3]),
        (b"StrT", vec![]),
        (
            b"LitT",
            literals(&[versioned(&term(path)), versioned(&[106])]),
        ),
        (b"Meta", versioned(&term(path))),
        (b"Attr", versioned(&term(path))),
        (b"CInf", versioned(&term(path))),
        (b"Dbgi", versioned(&term(path))),
        (b"Docs", versioned(&term(path))),
        (b"ExCk", versioned(&term(path))),
        // A name follows the one before without a separator but its length.
        (
            b"Line",
            lines(3, ITEMS, &["src/karuta.erl", &include, path]),
        ),
        (b"Type", vec![0, 0, 0, 3]),
    ])
}

fn fixture() -> (StoreObject, Paths) {
    let store = StoreObject {
        store_path: format!("/nix/store/{}-erlang-27.0", "a".repeat(32)),
        ..super::jq().remove(0)
    };
    let paths = Paths::new(Path::new("/tmp/p"), std::slice::from_ref(&store)).unwrap();
    (store, paths)
}

/// The error for a file that must be refused unchanged.
fn refused(original: &[u8]) -> ErrorKind {
    let (_, paths) = fixture();
    let mut bytes = original.to_vec();
    let mut report = Report::default();
    let error = binary::rewrite(&mut bytes, &paths, &mut report).unwrap_err();
    assert!(bytes == original);
    assert_eq!(report, Report::default());
    error.kind()
}

#[test]
fn relocates_the_strings_of_an_erlang_module() {
    let (store, paths) = fixture();
    let mut bytes = full(&store.store_path);
    let mut report = Report::default();
    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    let mut alias = store.store_path.clone().into_bytes();
    paths.rewrite(&mut alias).unwrap();
    assert!(bytes == full(std::str::from_utf8(&alias).unwrap()));
    assert_eq!(
        report,
        Report {
            beam_files_changed: 1,
            ..Report::default()
        }
    );
}

#[test]
fn leaves_erlang_modules_without_references_unchanged() {
    let (_, paths) = fixture();
    let odd = module(&[(b"Line", vec![1]), (b"LitT", vec![0, 0, 0, 9, 0x78])]);
    for original in [full("/usr/lib/erlang"), odd, b"FOR1\0\0\0\x01BEAM".to_vec()] {
        let mut bytes = original.clone();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
        assert!(bytes == original);
        assert_eq!(report, Report::default());
    }
}

// The rest of the module is sound, and its other references are accepted.
fn beside(chunk: (&[u8; 4], Vec<u8>)) -> Vec<u8> {
    let (store, _) = fixture();
    module(&[
        atoms(),
        (b"Attr", versioned(&term(&store.store_path))),
        (chunk.0, chunk.1),
    ])
}

#[test]
fn refuses_references_outside_erlang_strings() {
    let (store, _) = fixture();
    let path = store.store_path.as_bytes();
    let len = path.len() as u8;
    let atom = |tag: &[u8]| versioned(&[tag, path].concat());
    for (name, chunk) in [
        ("atom table", (b"AtU8", [&[0, 0, 0, 1, len], path].concat())),
        ("binaries", (b"StrT", path.to_vec())),
        ("code", (b"Code", path.to_vec())),
        (
            "unknown chunk",
            (b"Abst", versioned(&string(&store.store_path))),
        ),
        ("long atom", (b"Attr", atom(&[100, 0, len]))),
        ("long UTF-8 atom", (b"Attr", atom(&[118, 0, len]))),
        ("short atom", (b"Attr", atom(&[115, len]))),
        (
            "short UTF-8 atom",
            (b"LitT", literals(&[atom(&[119, len])])),
        ),
        ("bits", (b"Attr", atom(&[77, 0, 0, 0, len, 8]))),
        ("number", (b"Attr", atom(&[110, len, 0]))),
        ("large number", (b"Attr", atom(&[111, 0, 0, 0, len, 0]))),
    ] {
        // Also right before a string that is accepted.
        let strings = (b"Attr", versioned(&string(&store.store_path)));
        let before = module(&[chunk.clone(), strings]);
        for original in [beside(chunk), before] {
            assert_eq!(refused(&original), ErrorKind::InvalidData, "{name}");
        }
    }
}

#[test]
fn refuses_chunks_of_another_layout() {
    let (store, paths) = fixture();
    let path = store.store_path.as_str();
    let good = || versioned(&term(path));
    let with = |data: &[u8]| [&good(), data].concat();
    let tagged = |tag: &[u8]| versioned(&[&[104, 2], tag, string(path).as_slice()].concat());
    let words = |at: usize, value: usize| {
        let mut data = lines(3, ITEMS, &[path]);
        data[4 * at..][..4].copy_from_slice(&number(value));
        data
    };
    for (name, chunk) in [
        ("term without a version", (b"Attr", term(path))),
        (
            "term of another version",
            (b"Attr", [&[130], term(path).as_slice()].concat()),
        ),
        ("data after a term", (b"Attr", with(&[0]))),
        ("two terms", (b"Attr", with(&good()))),
        ("compressed term", (b"Dbgi", tagged(&[80, 0, 0, 0, 1]))),
        ("reference tag", (b"Attr", tagged(&[90, 0, 0]))),
        (
            "term past the end",
            (b"Attr", {
                let mut data = good();
                data[2] += 1;
                data
            }),
        ),
        (
            "list past the end",
            (b"Attr", tagged(&[108, 0xff, 0xff, 0xff, 0xff])),
        ),
        (
            "map past the end",
            (b"Attr", tagged(&[116, 0xff, 0xff, 0xff, 0xff])),
        ),
        (
            "tuple past the end",
            (b"Attr", tagged(&[105, 0xff, 0xff, 0xff, 0xff])),
        ),
        ("line version", (b"Line", words(0, 1))),
        ("line flags", (b"Line", words(1, 1))),
        ("more line items", (b"Line", words(3, 4))),
        ("fewer line items", (b"Line", words(3, 2))),
        ("more names", (b"Line", words(4, 2))),
        ("fewer names", (b"Line", words(4, 0))),
        (
            "line item of another kind",
            (b"Line", lines(1, &[0x10], &[path])),
        ),
        (
            "long line number",
            (
                b"Line",
                lines(1, &[0xf9, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[path]),
            ),
        ),
        (
            "line items past the end",
            (b"Line", lines(usize::MAX, &[], &[path])),
        ),
        (
            "compressed literals",
            (b"LitT", {
                let mut data = literals(&[good()]);
                data[3] = 1;
                data
            }),
        ),
        ("data after a literal", (b"LitT", literals(&[with(&[0])]))),
        (
            "data after the literals",
            (b"LitT", [literals(&[good()]), vec![0]].concat()),
        ),
        (
            "more literals",
            (b"LitT", {
                let mut data = literals(&[good()]);
                data[7] += 1;
                data
            }),
        ),
    ] {
        let kind = refused(&beside(chunk));
        assert_eq!(kind, ErrorKind::Unsupported, "{name}");
    }
    for chunk in [
        (b"Line", lines(3, ITEMS, &[path])),
        (b"LitT", literals(&[good()])),
    ] {
        let mut bytes = beside(chunk);
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(memchr::memmem::find(&bytes, path.as_bytes()).is_none());
    }
}

#[test]
fn refuses_binary_data_inside_an_erlang_string() {
    let (store, _) = fixture();
    let data = [b"\x7fELF\0", store.store_path.as_bytes()].concat();
    let chunk = (b"LitT", literals(&[versioned(&binary(&data))]));
    assert_eq!(refused(&beside(chunk)), ErrorKind::Unsupported);
}

/// A list holds characters, and the bytes of an alias are UTF-8.
#[test]
fn refuses_an_alias_beyond_ascii_in_an_erlang_character_list() {
    let (store, _) = fixture();
    let paths = Paths::new(Path::new("/tmp/é"), std::slice::from_ref(&store)).unwrap();
    let path = store.store_path.as_str();
    let mut alias = path.as_bytes().to_vec();
    paths.rewrite(&mut alias).unwrap();
    let alias = std::str::from_utf8(&alias).unwrap();
    let binaries = |path: &str| {
        let terms = binary(path.as_bytes());
        module(&[
            (b"Attr", versioned(&terms)),
            (b"LitT", literals(&[versioned(&terms)])),
            // File names are UTF-8 too.
            (b"Line", lines(3, ITEMS, &[path])),
        ])
    };
    let mut bytes = binaries(path);
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes == binaries(alias));

    // Characters that were there before do not matter.
    let (_, ascii) = fixture();
    let mut bytes = module(&[(b"Attr", versioned(&string(&format!("é:{path}"))))]);
    binary::rewrite(&mut bytes, &ascii, &mut Report::default()).unwrap();
    assert!(memchr::memmem::find(&bytes, path.as_bytes()).is_none());

    let list = versioned(&string(path));
    for (name, chunk) in [
        ("literal", (b"LitT", literals(std::slice::from_ref(&list)))),
        ("attribute", (b"Attr", list)),
    ] {
        // The binary before it is restored.
        let original = module(&[(b"Meta", versioned(&binary(path.as_bytes()))), chunk]);
        let mut bytes = original.clone();
        let mut report = Report::default();
        let error = binary::rewrite(&mut bytes, &paths, &mut report).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}");
        assert!(bytes == original, "{name}");
        assert_eq!(report, Report::default());
    }
}

#[test]
fn refuses_erlang_modules_whose_chunks_do_not_add_up() {
    let (store, _) = fixture();
    let good = full(&store.store_path);
    let with_len = |change: fn(u32) -> u32| {
        let mut bytes = good.clone();
        let len = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        bytes[4..8].copy_from_slice(&change(len).to_be_bytes());
        bytes
    };
    let mut padding = beside((b"Type", vec![1]));
    *padding.last_mut().unwrap() = 1;
    for (name, bytes) in [
        ("short", with_len(|len| len - 4)),
        ("long", with_len(|len| len + 4)),
        ("trailing data", [good.as_slice(), &[0; 4]].concat()),
        ("padding", padding),
    ] {
        assert_eq!(refused(&bytes), ErrorKind::Unsupported, "{name}");
    }
    // Cut short, with the length of the file corrected.
    let first = memchr::memmem::find(&good, store.store_path.as_bytes()).unwrap();
    let mut bounds = vec![];
    let mut at = 12;
    while at < good.len() {
        bounds.push(at);
        let len = u32::from_be_bytes(good[at + 4..at + 8].try_into().unwrap()) as usize;
        at = (at + 8 + len).next_multiple_of(4);
    }
    for len in first + store.store_path.len()..good.len() {
        refused(&good[..len]);
        if !bounds.contains(&len) {
            let mut bytes = good[..len].to_vec();
            bytes[4..8].copy_from_slice(&number(len - 8));
            refused(&bytes);
        }
    }
}

#[test]
fn restores_an_erlang_module_when_a_rewrite_fails() {
    let (store, _) = fixture();
    // No alias of the second path fits after this prefix.
    let prefix = format!("/tmp/{}", "p".repeat(41));
    let paths = Paths::new(Path::new(&prefix), std::slice::from_ref(&store)).unwrap();
    let dangling = format!("/nix/store/{}-x", "b".repeat(32));
    let original = beside((b"CInf", versioned(&string(&dangling))));
    let mut bytes = original.clone();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(bytes, original);
}

#[test]
fn relocates_erlang_modules_in_a_tree_and_verifies_the_report() {
    let (store, _) = fixture();
    let objects = std::slice::from_ref(&store);
    let source = private();
    let root = input(source.path(), &store);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("karuta.beam"), full(&store.store_path)).unwrap();

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.beam_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );
    let dest = &report.objects[0].path;
    assert!(fs::read(dest.join("karuta.beam")).unwrap() == full(dest.to_str().unwrap()));
}

#[test]
fn renaming_the_store_changes_erlang_modules() {
    let (store, _) = fixture();
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&store)).unwrap();
    let mut bytes = full(&store.store_path);
    let mut report = Report::default();
    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(bytes == full(&store.store_path.replace("/nix/store", "/tmp/store")));
    assert_eq!(report.beam_files_changed, 1);
}

proptest! {
    #[test]
    fn fuzz_damaged_erlang_modules_never_panic_or_resize(
        damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let (store, paths) = fixture();
        let mut bytes = full(&store.store_path);
        for (at, byte) in damage {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        let len = bytes.len();
        let _ = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), len);
    }
}
