//! Compiled OCaml files built from their layout, with no compiler output.

use super::{Paths, Report, StoreObject, binary, input, private, relocate, support};
use proptest::prelude::*;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

const UNMAPPED: &str = "/nix/store/00000000000000000000000000000000-gone";

/// A value as the marshal format spells it.
enum Value {
    /// `0x40` to `0x7f`, bytes that also occur in store names.
    Int(u8),
    Str(String),
    Block(Vec<Value>),
    /// A block whose size needs the longer header.
    Wide(Vec<Value>),
    /// Data copied as it is, which spells one value.
    Raw(&'static [u8]),
}
use Value::{Block, Int, Raw, Str, Wide};

impl Value {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Int(n) => out.push(0x40 | n),
            Str(s) => {
                match s.len() {
                    len @ ..0x20 => out.push(0x20 | len as u8),
                    len @ 0x20..0x100 => out.extend([9, len as u8]),
                    len => {
                        out.push(0x0a);
                        out.extend((len as u32).to_be_bytes());
                    }
                }
                out.extend(s.as_bytes());
            }
            Block(fields) => {
                assert!(fields.len() < 8);
                out.push(0x80 | (fields.len() as u8) << 4);
                fields.iter().for_each(|field| field.put(out));
            }
            Wide(fields) => {
                out.push(8);
                out.extend(((fields.len() as u32) << 10).to_be_bytes());
                fields.iter().for_each(|field| field.put(out));
            }
            Raw(bytes) => out.extend(*bytes),
        }
    }

    fn marshal(&self) -> Vec<u8> {
        let mut data = Vec::new();
        self.put(&mut data);
        let mut out = vec![0x84, 0x95, 0xa6, 0xbe];
        out.extend((data.len() as u32).to_be_bytes());
        out.extend([0; 12]);
        out.extend(data);
        out
    }
}

fn s(text: impl Into<String>) -> Value {
    Str(text.into())
}

/// Every other kind of data, around strings that hold `path`.
fn tree(path: &str) -> Value {
    Block(vec![
        // The next byte is the letter `A`, which could continue the name.
        s(path),
        Int(1),
        Wide(vec![
            s(format!("{path}/lib")),
            Raw(&[0x00, 0x80]),
            Raw(&[0x01, 0x01, 0x00]),
            Raw(&[0x02, 0x00, 0x01, 0x00, 0x00]),
            Raw(&[0x03, 1, 0, 0, 0, 0, 0, 0, 0]),
            Raw(&[0x04, 1]),
            Raw(&[0x05, 0, 1]),
            Raw(&[0x06, 0, 0, 0, 1]),
            Raw(&[0x0c, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f]),
        ]),
        Block(vec![
            Raw(&[0x0e, 1, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f]),
            Raw(&[0x07, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f]),
            Raw(b"\x19_i\0\0\0\0\x01"),
            Raw(b"\x19_j\0\0\0\0\0\0\0\0\x01"),
            Raw(b"\x19_n\0\x01\0\0\0\x01"),
            Raw(b"\x19_n\0\x02\0\0\0\0\0\0\0\x01"),
        ]),
        Block(vec![]),
        s(format!("{}{path}/bin", "-I ".repeat(100))),
        s(path),
    ])
}

fn plain() -> Vec<u8> {
    Block(vec![s("Stdlib"), Int(2)]).marshal()
}

fn object(kind: u8, parts: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = [b"Caml1999".as_slice(), &[kind], b"034"].concat();
    parts.iter().for_each(|part| bytes.extend(part));
    bytes
}

/// A `.cmo` or `.cma` with `between` before its table of contents.
fn library(kind: u8, between: &[u8], table: &Value) -> Vec<u8> {
    let at = (16 + between.len()) as u32;
    object(
        kind,
        &[at.to_be_bytes().to_vec(), between.to_vec(), table.marshal()],
    )
}

fn bytecode(header: &str, sections: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut bytes = header.as_bytes().to_vec();
    sections.iter().for_each(|(_, data)| bytes.extend(data));
    for (name, data) in sections {
        bytes.extend(*name);
        bytes.extend((data.len() as u32).to_be_bytes());
    }
    bytes.extend((sections.len() as u32).to_be_bytes());
    bytes.extend(b"Caml1999X034");
    bytes
}

fn program(path: &str) -> Vec<u8> {
    let debug = [
        2u32.to_be_bytes().to_vec(),
        8u32.to_be_bytes().to_vec(),
        tree(path).marshal(),
        plain(),
        0u32.to_be_bytes().to_vec(),
        plain(),
        Block(vec![s(path), Int(1)]).marshal(),
    ]
    .concat();
    bytecode(
        &format!("#!{path}/bin/ocamlrun\n"),
        &[
            (b"CODE", vec![0x54, 0, 0, 0]),
            (b"DLPT", format!("{path}/lib\0{path}\0").into_bytes()),
            (b"DLLS", vec![]),
            (b"PRIM", b"caml_abs_float\0".to_vec()),
            (b"DATA", tree(path).marshal()),
            (b"SYMB", plain()),
            (b"CRCS", plain()),
            (b"DBUG", debug),
        ],
    )
}

fn launch_info(path: &str) -> Vec<u8> {
    let mut bytes = format!("sh\n{path}/bin\0\n").into_bytes();
    bytes.extend(support::elf(
        &format!("{path}/lib/ld.so"),
        &format!("{path}/lib"),
    ));
    bytes
}

/// `library` is in the signed program.
fn darwin_launch_info(path: &str, library: &str) -> Vec<u8> {
    let mut bytes = format!("sh\n{path}/bin\0\n").into_bytes();
    bytes.extend(b"\xcf\xfa\xed\xfe\x0c\0\0\x01");
    bytes.extend(format!("{library}\0").as_bytes());
    bytes
}

/// A file of each kind, holding `path` wherever compilers put one.
fn files(path: &str) -> Vec<(&'static str, Vec<u8>)> {
    let value = || tree(path).marshal();
    let interface = || object(b'I', &[value(), plain(), value()]);
    // Code that holds the magic of a value, then two units' values.
    let between = [
        b"\x54\0\0\0\x84\x95\xa6\xbe\0\0\0\x01".to_vec(),
        value(),
        plain(),
        vec![0x54, 0, 0, 0],
        value(),
    ]
    .concat();
    vec![
        ("a.cmt", object(b'T', &[value()])),
        ("a.cmi", interface()),
        ("a.cmti", [interface(), object(b'T', &[value()])].concat()),
        ("a.cmx", object(b'Y', &[value(), vec![0x41; 16]])),
        ("a.cmxa", object(b'Z', &[value()])),
        ("a.cmo", library(b'O', b"\x54\0\0\0", &tree(path))),
        ("a.cma", library(b'A', &between, &tree(path))),
        ("a.byte", program(path)),
        ("runtime-launch-info", launch_info(path)),
        (
            "darwin/runtime-launch-info",
            darwin_launch_info(path, "/usr/lib"),
        ),
    ]
}

fn fixture() -> (StoreObject, Paths) {
    let object = StoreObject {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-karuta-0.1.0".into(),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    let paths = Paths::new(Path::new("/tmp/p"), std::slice::from_ref(&object)).unwrap();
    (object, paths)
}

/// Refused, with the file as it was.
fn refused(original: &[u8]) -> io::Error {
    let (_, paths) = fixture();
    let mut bytes = original.to_vec();
    let mut report = Report::default();
    let error = binary::rewrite(&mut bytes, &paths, &mut report).unwrap_err();
    assert_eq!(bytes, original);
    assert_eq!(report, Report::default());
    error
}

#[test]
fn relocates_strings_in_every_compiled_ocaml_file() {
    let (object, paths) = fixture();
    let relocated = paths.by_source[&object.store_path].to_str().unwrap();
    for ((name, mut bytes), (_, expected)) in
        files(&object.store_path).into_iter().zip(files(relocated))
    {
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
        assert_eq!(report.ocaml_files_changed, 1, "{name}");
        assert!(bytes == expected, "{name}");
    }
    assert!(paths.dangling().is_empty());
}

// A scan of the whole file would take the integer after the string as the
// name's last letter, and record a path that nothing refers to.
#[test]
fn a_reference_ends_with_its_string() {
    for (name, mut bytes) in files(UNMAPPED) {
        let (_, paths) = fixture();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert_eq!(
            paths.dangling().into_iter().collect::<Vec<_>>(),
            [UNMAPPED],
            "{name}"
        );
    }
}

#[test]
fn leaves_compiled_ocaml_files_without_references_unchanged() {
    let (_, paths) = fixture();
    let odd = object(b'Q', &[vec![0, 1, 2]]);
    for (name, original) in files("/usr/lib/ocaml").into_iter().chain([("odd", odd)]) {
        let mut bytes = original.clone();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
        assert!(bytes == original, "{name}");
        assert_eq!(report, Report::default());
    }
}

#[test]
fn refuses_references_outside_strings() {
    let (store, _) = fixture();
    let path = store.store_path.as_bytes().to_vec();
    let digest = [path.clone(), vec![0; 16]].concat();
    let mut code = program(&store.store_path);
    let at = code.windows(4).position(|w| w == [0x54, 0, 0, 0]).unwrap();
    code.splice(at..at, path.clone());
    // The section table still has the old length of the code.
    let table = code.windows(4).position(|w| w == b"CODE").unwrap();
    let len = (4 + path.len()) as u32;
    code[table + 4..table + 8].copy_from_slice(&len.to_be_bytes());
    for bytes in [
        library(b'A', &path, &tree("/usr")),
        library(b'O', &[plain(), path.clone()].concat(), &tree("/usr")),
        code,
        // A rewrite would leave the program with a stale signature.
        darwin_launch_info("/usr", &store.store_path),
        darwin_launch_info(&store.store_path, &store.store_path),
        bytecode(
            "#!/bin/ocamlrun\n",
            &[(b"XTRA", tree(&store.store_path).marshal())],
        ),
        // Not the single digest that ends a `.cmx`.
        object(b'Y', &[plain(), digest]),
    ] {
        let kind = refused(&bytes).kind();
        assert!(matches!(
            kind,
            ErrorKind::InvalidData | ErrorKind::Unsupported
        ));
    }
}

#[test]
fn refuses_compiled_ocaml_files_of_another_layout() {
    let (store, _) = fixture();
    let value = || tree(&store.store_path).marshal();
    // Compressed, and too large for the short header.
    let other_header = |last| {
        let mut other = value();
        other[3] = last;
        other
    };
    let with_tag = |tag: &'static [u8]| Block(vec![s(&store.store_path), Raw(tag)]).marshal();
    let mut long = value();
    long[7] += 1;
    long.push(0x40);
    let mut short = value();
    short[7] -= 1;
    for (name, bytes) in [
        ("kind", object(b'Q', &[value()])),
        ("another optimizer", object(b'y', &[value(), vec![0; 16]])),
        ("trailing data", object(b'T', &[value(), vec![0]])),
        ("two values", object(b'T', &[value(), value()])),
        ("two interface values", object(b'I', &[value(), value()])),
        (
            "tree of another kind",
            [
                object(b'I', &[value(), value(), value()]),
                object(b'Z', &[value()]),
            ]
            .concat(),
        ),
        ("missing digest", object(b'Y', &[value()])),
        ("compressed", object(b'T', &[other_header(0xbd)])),
        ("large", object(b'T', &[other_header(0xbf)])),
        ("data after the value", object(b'T', &[long])),
        ("value after the data", object(b'T', &[short])),
        (
            "code pointer",
            object(b'T', &[with_tag(&[0x10, 0, 0, 0, 0])]),
        ),
        (
            "custom value",
            object(b'T', &[with_tag(b"\x19_x\0\0\0\0\0")]),
        ),
        ("fields past the end", object(b'T', &[with_tag(&[0x90])])),
        (
            "table in the header",
            object(b'A', &[4u32.to_be_bytes().to_vec(), value()]),
        ),
        (
            "table past the end",
            object(b'A', &[u32::MAX.to_be_bytes().to_vec(), value()]),
        ),
        (
            "section of two values",
            bytecode(
                "#!/bin/ocamlrun\n",
                &[(b"DATA", [value(), value()].concat())],
            ),
        ),
        (
            "debugging data without a count",
            bytecode("#!/bin/ocamlrun\n", &[(b"DBUG", value())]),
        ),
        (
            "binary header",
            bytecode("#!/bin/ocamlrun\n\0\n", &[(b"DATA", value())]),
        ),
    ] {
        assert_eq!(refused(&bytes).kind(), ErrorKind::Unsupported, "{name}");
    }

    // Not a program, so it is checked like any other file.
    let (_, paths) = fixture();
    let mut launcher = format!("sh\n{}/bin\0\n\u{1}\0\0", store.store_path).into_bytes();
    let error = binary::rewrite(&mut launcher, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

#[test]
fn refuses_every_truncated_compiled_ocaml_file() {
    let (store, _) = fixture();
    for (name, bytes) in files(&store.store_path) {
        // A program loses its magic, and a launcher only the end of its program.
        if name == "a.byte" || name.ends_with("runtime-launch-info") {
            continue;
        }
        let first = memchr::memmem::find(&bytes, store.store_path.as_bytes()).unwrap();
        for len in first + store.store_path.len()..bytes.len() {
            // An interface without its typed tree is a whole `.cmi`.
            if name == "a.cmti" && bytes[len..].starts_with(b"Caml1999") {
                continue;
            }
            refused(&bytes[..len]);
        }
    }
}

#[test]
fn relocates_text_that_starts_like_a_compiled_ocaml_file() {
    let (store, paths) = fixture();
    let mut bytes = format!("Caml1999T034 {}/lib\n", store.store_path).into_bytes();
    let mut report = Report::default();
    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert_eq!(report.text_files_changed, 1);
    assert_eq!(report.ocaml_files_changed, 0);
}

#[test]
fn relocates_compiled_ocaml_files_in_a_tree_and_verifies_the_report() {
    let (store, _) = fixture();
    let objects = std::slice::from_ref(&store);
    let source = private();
    let root = input(source.path(), &store);
    fs::create_dir_all(root.join("darwin")).unwrap();
    let originals = files(&store.store_path);
    for (name, bytes) in &originals {
        fs::write(root.join(name), bytes).unwrap();
    }

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.ocaml_files_changed, originals.len());
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );
    let dest = &report.objects[0].path;
    for (name, expected) in files(dest.to_str().unwrap()) {
        assert!(fs::read(dest.join(name)).unwrap() == expected, "{name}");
    }
}

#[test]
fn renaming_the_store_changes_compiled_ocaml_files() {
    let (store, _) = fixture();
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&store)).unwrap();
    let renamed = store.store_path.replace("/nix/store", "/tmp/store");
    for ((name, mut bytes), (_, expected)) in
        files(&store.store_path).into_iter().zip(files(&renamed))
    {
        let mut report = Report::default();
        binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
        assert!(bytes == expected, "{name}");
        // Files without a leading magic are changed uncounted.
        let counted = name != "a.byte" && !name.ends_with("runtime-launch-info");
        assert_eq!(report.ocaml_files_changed, usize::from(counted), "{name}");
    }
}

proptest! {
    #[test]
    fn fuzz_damaged_compiled_ocaml_files_never_panic_or_resize(
        file in 0..10usize,
        damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let (store, paths) = fixture();
        let (_, mut bytes) = files(&store.store_path).swap_remove(file);
        for (at, byte) in damage {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        let len = bytes.len();
        let _ = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), len);
    }
}
