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
    Owned(Vec<u8>),
}
use Value::{Block, Int, Owned, Raw, Str, Wide};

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
            Owned(bytes) => out.extend(bytes),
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

/// An interface from OxCaml, with `len` as the length of the section.
fn oxcaml_interface(len: usize, section: &[Vec<u8>], values: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = b"Caml1999I561".to_vec();
    bytes.extend((len as u64).to_le_bytes());
    bytes.extend(section.concat());
    bytes.extend(values.concat());
    bytes
}

/// A `.cmx` from OxCaml.
fn oxcaml_code(values: &[Vec<u8>], digest: usize) -> Vec<u8> {
    let mut bytes = b"Caml1999Y561".to_vec();
    bytes.extend(values.concat());
    bytes.extend(vec![0x41; digest]);
    bytes
}

/// An integer in its four-byte form.
fn wide_int(n: usize) -> Value {
    let mut bytes = vec![2];
    bytes.extend((n as u32).to_be_bytes());
    Owned(bytes)
}

/// The code of a unit and its debugging values.
type Unit = (Vec<u8>, Vec<u8>);

/// The table's entry for a unit whose code starts at `at`.
fn entry(path: &str, at: usize, (code, debug): &Unit, oxcaml: bool) -> Value {
    let debug_at = if debug.is_empty() { 0 } else { at + code.len() };
    let mut fields = vec![
        s("Karuta"),
        wide_int(at),
        wide_int(code.len()),
        tree(path),
        Int(0),
        Int(0),
        Block(vec![s(path), Int(0)]),
        Int(0),
        wide_int(debug_at),
        wide_int(debug.len()),
    ];
    if oxcaml {
        fields.splice(7..7, [Block(vec![Int(1)]), Int(0)]);
    }
    Wide(fields)
}

fn with_table(kind: u8, between: &[u8], table: &Value) -> Vec<u8> {
    let at = (16 + between.len()) as u32;
    object(
        kind,
        &[at.to_be_bytes().to_vec(), between.to_vec(), table.marshal()],
    )
}

/// A `.cmo` of one unit, or a `.cma`, whose table holds `path`.
fn library(kind: u8, units: &[Unit], path: &str) -> Vec<u8> {
    library_from(kind, units, path, false)
}

fn oxcaml_library(kind: u8, units: &[Unit], path: &str) -> Vec<u8> {
    oxcaml(library_from(kind, units, path, true))
}

/// The file with the version of OxCaml.
fn oxcaml(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes[9..12].copy_from_slice(b"561");
    bytes
}

fn library_from(kind: u8, units: &[Unit], path: &str, oxcaml: bool) -> Vec<u8> {
    let mut between = Vec::new();
    let mut entries = Vec::new();
    for unit in units {
        entries.push(entry(path, 16 + between.len(), unit, oxcaml));
        between.extend(&unit.0);
        between.extend(&unit.1);
    }
    let table = if kind == b'O' {
        entries.remove(0)
    } else {
        let list = entries
            .into_iter()
            .rfold(Int(0), |tail, unit| Block(vec![unit, tail]));
        Block(vec![list, Int(0), tree(path), Int(0), Int(0)])
    };
    with_table(kind, &between, &table)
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

/// A program linked with `-use-runtime`, whose first line is partly in a
/// section of its own.
fn chosen_runtime(path: &str) -> Vec<u8> {
    bytecode(
        "#!",
        &[
            (b"RNTM", format!("{path}/bin/ocamlrun\n").into_bytes()),
            (b"CODE", vec![0x54, 0, 0, 0]),
            (b"DATA", tree(path).marshal()),
        ],
    )
}

/// A program of OCaml 5.5, which names the standard library's directory in a
/// section without a NUL. The next section starts with a letter, which a scan
/// of the whole file would take as part of the path.
fn standard_library(path: &str) -> Vec<u8> {
    bytecode(
        &format!("#!{path}/bin/ocamlrun\n"),
        &[
            (b"CODE", vec![0x54, 0, 0, 0]),
            (b"DATA", tree(path).marshal()),
            (b"OSLD", path.as_bytes().to_vec()),
            (b"PRIM", b"caml_abs_float\0".to_vec()),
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

/// The file of OCaml 5.5, which starts with the runtime's identifier.
fn launch_info_with_id(id: &str, path: &str) -> Vec<u8> {
    let mut bytes = id.as_bytes().to_vec();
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
    let values = [value(), plain(), value()];
    let interface = || object(b'I', &values);
    let section = [plain(), value()];
    let section_len = section.concat().len();
    // Code that holds the magic of a value, and a unit without `-g`.
    let units = [
        (
            b"\x54\0\0\0\x84\x95\xa6\xbe\0\0\0\x01".to_vec(),
            [value(), plain()].concat(),
        ),
        (vec![0x54, 0, 0, 0], vec![]),
        (vec![0x54, 0, 0, 0], [plain(), value()].concat()),
    ];
    vec![
        ("a.cmt", object(b'T', &[value()])),
        ("a.cmi", interface()),
        ("a.cmti", [interface(), object(b'T', &[value()])].concat()),
        ("oxcaml/empty.cmi", oxcaml_interface(0, &[], &values)),
        (
            "oxcaml/a.cmi",
            oxcaml_interface(section_len, &section, &values),
        ),
        (
            "oxcaml/a.cmti",
            [
                oxcaml_interface(section_len, &section, &values),
                [b"Caml1999T561".to_vec(), value()].concat(),
            ]
            .concat(),
        ),
        ("oxcaml/a.cmo", oxcaml_library(b'O', &units[1..2], path)),
        ("oxcaml/a.cma", oxcaml_library(b'A', &units, path)),
        ("oxcaml/a.cmx", oxcaml_code(&[value()], 16)),
        (
            "oxcaml/more.cmx",
            oxcaml_code(&[plain(), value(), value()], 16),
        ),
        ("a.cmx", object(b'Y', &[value(), vec![0x41; 16]])),
        ("a.cmxa", object(b'Z', &[value()])),
        ("flambda.cmx", object(b'y', &[value(), vec![0x41; 16]])),
        ("flambda.cmxa", object(b'z', &[value()])),
        ("a.cmo", library(b'O', &units[1..2], path)),
        ("a.cma", library(b'A', &units, path)),
        ("a.byte", program(path)),
        ("runtime.byte", chosen_runtime(path)),
        ("stdlib.byte", standard_library(path)),
        ("runtime-launch-info", launch_info(path)),
        (
            "with-id/runtime-launch-info",
            launch_info_with_id("a104", path),
        ),
        (
            "oxcaml/runtime-launch-info",
            format!("sh\n{path}/bin\0\n").into_bytes(),
        ),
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

/// Long enough for a reference, with only the start of one at its end.
fn split_store_path() -> String {
    format!("xx/nix/store/{}", "a".repeat(32))
}

#[test]
fn refuses_references_outside_strings() {
    let (store, _) = fixture();
    let path = store.store_path.as_bytes().to_vec();
    let digest = [path.clone(), vec![0; 16]].concat();
    let value = tree(&store.store_path).marshal();
    let mut code = program(&store.store_path);
    let at = code.windows(4).position(|w| w == [0x54, 0, 0, 0]).unwrap();
    code.splice(at..at, path.clone());
    // The section table still has the old length of the code.
    let table = code.windows(4).position(|w| w == b"CODE").unwrap();
    let len = (4 + path.len()) as u32;
    code[table + 4..table + 8].copy_from_slice(&len.to_be_bytes());
    for bytes in [
        library(b'A', &[(path.clone(), vec![])], "/usr"),
        library(b'O', &[(path.clone(), plain())], "/usr"),
        // Code that spells a whole value is still code.
        library(b'O', &[(value.clone(), vec![])], "/usr"),
        library(b'A', &[(value.clone(), plain())], "/usr"),
        code,
        // A rewrite would leave the program with a stale signature.
        darwin_launch_info("/usr", &store.store_path),
        darwin_launch_info(&store.store_path, &store.store_path),
        bytecode(
            "#!/bin/ocamlrun\n",
            &[(b"XTRA", tree(&store.store_path).marshal())],
        ),
        // Only the first section can be part of the first line.
        bytecode(
            "#!/bin/ocamlrun\n",
            &[
                (b"CODE", vec![]),
                (b"RNTM", format!("{}\n", store.store_path).into_bytes()),
            ],
        ),
        // Not the single digest that ends a `.cmx`.
        object(b'Y', &[plain(), digest]),
        // The length of the next string, `-`, completes a reference that no
        // string holds.
        object(
            b'T',
            &[Block(vec![s(split_store_path()), s("x".repeat(13))]).marshal()],
        ),
    ] {
        let kind = refused(&bytes).kind();
        assert!(matches!(
            kind,
            ErrorKind::InvalidData | ErrorKind::Unsupported
        ));
    }
}

// The version does not decide whether a file in OCaml's layout is relocated.
#[test]
fn relocates_the_layout_of_ocaml_in_the_version_of_oxcaml() {
    let (store, paths) = fixture();
    let relocated = paths.by_source[&store.store_path].to_str().unwrap();
    let files = |path: &str| {
        let value = || tree(path).marshal();
        let units = [(vec![0x54, 0, 0, 0], [value(), plain()].concat())];
        // Too short for a reference, whatever its first bytes are.
        let digest = value()[..16].to_vec();
        [
            ("interface", object(b'I', &[value(), plain(), value()])),
            ("unit", library(b'O', &units, path)),
            ("library", library(b'A', &units, path)),
            ("code", object(b'Y', &[value(), digest])),
        ]
        .map(|(name, bytes)| (name, oxcaml(bytes)))
    };
    for ((name, mut bytes), (_, expected)) in
        files(&store.store_path).into_iter().zip(files(relocated))
    {
        binary::rewrite(&mut bytes, &paths, &mut Report::default())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(bytes == expected, "{name}");
    }
}

#[test]
fn refuses_compiled_ocaml_files_of_another_layout() {
    let (store, _) = fixture();
    let path = &store.store_path;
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
    let three = [value(), value(), value()];
    let len = three[0].len();
    let units = [(vec![0x54, 0, 0, 0], [value(), plain()].concat())];
    let mut other_version = oxcaml_interface(0, &[], &three);
    other_version[11] = b'2';
    for (name, bytes) in [
        ("kind", object(b'Q', &[value()])),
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
        ("section in another version", other_version),
        (
            "section that ends in a value",
            oxcaml_interface(len - 1, &three[..1], &three),
        ),
        (
            "section that ends after a value",
            oxcaml_interface(len + 1, &three[..1], &three),
        ),
        (
            "section past the end",
            oxcaml_interface(usize::MAX, &[], &three),
        ),
        (
            "section of all values",
            oxcaml_interface(3 * len, &three, &[]),
        ),
        (
            "section that is no value",
            oxcaml_interface(8, &[vec![0; 8]], &three),
        ),
        (
            "OxCaml code that ends in a value cut short",
            oxcaml_code(&[value(), value(), value()[..16].to_vec()], 0),
        ),
        (
            "OxCaml unit in another version",
            library_from(b'O', &units, &store.store_path, true),
        ),
        (
            "OxCaml library in another version",
            library_from(b'A', &units, &store.store_path, true),
        ),
        ("OxCaml code without a digest", oxcaml_code(&three, 0)),
        ("OxCaml code with a short digest", oxcaml_code(&three, 15)),
        ("OxCaml code with a long digest", oxcaml_code(&three, 17)),
        (
            "more values in another version",
            object(b'Y', &[three.concat(), vec![0x41; 16]]),
        ),
        ("missing digest", object(b'Y', &[value()])),
        ("missing flambda digest", object(b'y', &[value()])),
        (
            "digest after a flambda library",
            object(b'z', &[value(), vec![0; 16]]),
        ),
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
            "first line without an end",
            bytecode(
                "#!",
                &[(b"RNTM", format!("{path}/bin/ocamlrun").into_bytes())],
            ),
        ),
        (
            "binary first line",
            bytecode("#!", &[(b"RNTM", format!("{path}\0\x01\n").into_bytes())]),
        ),
        (
            "binary directory of the standard library",
            bytecode(
                "#!/bin/ocamlrun\n",
                &[(b"OSLD", format!("{path}\0\x01").into_bytes())],
            ),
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

// Every byte before the table belongs to the code or the debugging values of
// a unit, in the order of the table.
#[test]
fn refuses_unit_tables_that_do_not_account_for_the_file() {
    let (store, _) = fixture();
    let path = store.store_path.as_str();
    let value = [tree(path).marshal(), tree(path).marshal()].concat();
    let code = [0x54, 0, 0, 0];
    let between = [code.to_vec(), value.clone()].concat();
    let unit = |at, code, debug_at, debug| {
        Wide(vec![
            s("Karuta"),
            wide_int(at),
            wide_int(code),
            Int(0),
            Int(0),
            Int(0),
            Int(0),
            Int(0),
            wide_int(debug_at),
            wide_int(debug),
        ])
    };
    let len = value.len();
    let good = with_table(b'O', &between, &unit(16, 4, 20, len));
    let (_, paths) = fixture();
    assert!(binary::rewrite(&mut good.clone(), &paths, &mut Report::default()).is_ok());
    for (name, table) in [
        ("unclaimed debugging values", unit(16, 4, 0, 0)),
        ("debugging values cut short", unit(16, 4, 20, len - 1)),
        ("debugging values past the table", unit(16, 4, 20, len + 1)),
        ("debugging values in the code", unit(16, 4 + len, 20, len)),
        ("code after a gap", unit(17, 3, 20, len)),
        ("code before the file's", unit(12, 8, 20, len)),
        ("gap before the debugging values", unit(16, 3, 20, len)),
        ("position without values", unit(16, 4 + len, 20, 0)),
        ("unit of another shape", {
            let Wide(mut fields) = unit(16, 4, 20, len) else {
                unreachable!()
            };
            fields.insert(3, Int(0));
            Wide(fields)
        }),
        ("few fields", Block(vec![s("Karuta"), wide_int(16)])),
        ("no block", Int(0)),
        (
            "negative length",
            Wide(vec![
                s("Karuta"),
                wide_int(16),
                Raw(&[0x00, 0x80]),
                Int(0),
                Int(0),
                Int(0),
                Int(0),
                Int(0),
                wide_int(20),
                wide_int(len),
            ]),
        ),
        (
            "shared position",
            Wide(vec![
                s("Karuta"),
                Raw(&[0x04, 1]),
                wide_int(4),
                Int(0),
                Int(0),
                Int(0),
                Int(0),
                Int(0),
                wide_int(20),
                wide_int(len),
            ]),
        ),
    ] {
        let bytes = with_table(b'O', &between, &table);
        assert_eq!(refused(&bytes).kind(), ErrorKind::Unsupported, "{name}");
    }
    let entry = || unit(16, 4, 20, len);
    let library = |units| Block(vec![units, Int(0), Int(0), Int(0), Int(0)]);
    let list = |units: Vec<Value>| {
        let cons = |tail, unit| Block(vec![unit, tail]);
        units.into_iter().rfold(Int(0), cons)
    };
    let good = with_table(b'A', &between, &library(list(vec![entry()])));
    assert!(binary::rewrite(&mut good.clone(), &paths, &mut Report::default()).is_ok());
    for (name, table) in [
        ("library without units", library(list(vec![]))),
        ("units that are no list", library(s("Karuta"))),
        ("empty library record", Block(vec![])),
        (
            "library of another shape",
            Block(vec![list(vec![entry()]), Int(0)]),
        ),
        ("unit twice", library(list(vec![entry(), entry()]))),
    ] {
        let bytes = with_table(b'A', &between, &table);
        assert_eq!(refused(&bytes).kind(), ErrorKind::Unsupported, "{name}");
    }
}

// Each record claims no data, then a block with millions of fields, which
// would hold every record after it.
fn runaway_values(count: usize) -> Vec<u8> {
    let mut record = vec![0x84, 0x95, 0xa6, 0xbe];
    record.extend([0; 16]);
    record.extend([8, 0xff, 0xff, 0xff, 0xff]);
    record.repeat(count)
}

#[test]
fn values_end_where_their_header_says() {
    let (store, paths) = fixture();
    // Quadratic in the count when the code is searched for values.
    let code = library(
        b'O',
        &[(runaway_values(100_000), vec![])],
        &store.store_path,
    );
    let mut bytes = code.clone();
    assert!(binary::rewrite(&mut bytes, &paths, &mut Report::default()).is_ok());
    assert_eq!(bytes.len(), code.len());
    let debug = library(
        b'O',
        &[(vec![], runaway_values(100_000))],
        &store.store_path,
    );
    assert_eq!(refused(&debug).kind(), ErrorKind::Unsupported);
}

/// Files that are mostly table, whose entries are smaller than what is known
/// about each of them.
fn files_with_large_tables(count: usize, path: &str) -> [Vec<u8>; 2] {
    let mut sections = vec![(b"NONE", vec![]); count];
    sections.push((b"DATA", tree(path).marshal()));
    let units = vec![(vec![], vec![]); count];
    [
        bytecode(&format!("#!{path}/bin/ocamlrun\n"), &sections),
        library(b'A', &units, path),
    ]
}

#[test]
fn relocates_files_with_large_tables() {
    let (store, paths) = fixture();
    let relocated = paths.by_source[&store.store_path].to_str().unwrap();
    let expected = files_with_large_tables(1_000, relocated);
    for (mut bytes, expected) in files_with_large_tables(1_000, &store.store_path)
        .into_iter()
        .zip(expected)
    {
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(bytes == expected);
    }
}

#[test]
fn relocates_the_program_of_a_launcher_like_a_file_of_its_own() {
    let (store, paths) = fixture();
    for mut launcher in [
        launch_info(&store.store_path),
        launch_info_with_id("a104", &store.store_path),
    ] {
        let start = launcher.windows(4).position(|w| w == b"\x7fELF").unwrap();
        let before = launcher[..start].to_vec();
        let mut program = launcher[start..].to_vec();
        binary::rewrite(&mut launcher, &paths, &mut Report::default()).unwrap();
        binary::rewrite(&mut program, &paths, &mut Report::default()).unwrap();
        assert_eq!(launcher[start..], program);
        // Only a directory has something to rewrite before the program.
        assert_eq!(launcher[..start] == before, start == 4);
    }
}

#[test]
fn a_launcher_gets_the_rules_for_strings_in_programs() {
    let (store, short) = fixture();
    let path = &store.store_path;
    // No room for the start of the object's name.
    let long = format!("/tmp/{}", "p".repeat(38));
    let long = Paths::new(Path::new(&long), std::slice::from_ref(&store)).unwrap();
    let program = |text: &str| {
        let mut bytes = support::elf("/lib/ld.so", "");
        let at = bytes.len();
        bytes.extend(text.as_bytes());
        let size = (bytes.len() as u64).to_le_bytes();
        bytes[96..104].copy_from_slice(&size);
        bytes[104..112].copy_from_slice(&size);
        (bytes, at)
    };
    let rewrite = |mut bytes: Vec<u8>, paths: &Paths| {
        binary::rewrite(&mut bytes, paths, &mut Report::default())
            .map(|_| bytes)
            .map_err(|error| error.to_string())
    };
    // A path in two constants of 16 bytes, the second of which overlaps.
    let whole = format!("{path}/lib");
    let (split, at) = program(&format!("{}{}", &whole[..48], &whole[whole.len() - 16..]));
    let new = rewrite(split.clone(), &short).unwrap();
    let local = short.object(path).unwrap().1;
    assert_eq!(&new[at..at + 48], &local[..48]);
    // `lea rdi, [rip + ...]` of the name's start in the path.
    let (mut shared, at) = program(&format!("{path}\0"));
    shared[0x240..0x243].copy_from_slice(&[0x48, 0x8d, 0x3d]);
    let distance = (at + 43 - (0x240 + 7)) as u32;
    shared[0x243..0x247].copy_from_slice(&distance.to_le_bytes());
    let error = rewrite(shared.clone(), &long).unwrap_err();
    assert!(error.contains("shares the end of"), "{error}");

    for start in [b"a104".to_vec(), format!("sh\n{path}/bin\0\n").into_bytes()] {
        for program in [&split, &shared] {
            for paths in [&short, &long] {
                let launcher = [start.as_slice(), program].concat();
                let new = rewrite(launcher, paths).map(|new| new[start.len()..].to_vec());
                assert_eq!(new, rewrite(program.clone(), paths));
            }
        }
    }
}

#[test]
fn refuses_programs_after_anything_but_an_identifier() {
    let (store, paths) = fixture();
    let refused = |bytes: &[u8]| {
        binary::rewrite(&mut bytes.to_vec(), &paths, &mut Report::default()).unwrap_err();
    };
    for id in ["a", "a10", "a1040", "a10\0", "a10\n", "a1-4", "sh\n/"] {
        refused(&launch_info_with_id(id, &store.store_path));
    }
    // A program that does not load, and another kind of program.
    let whole = launch_info_with_id("a104", &store.store_path);
    let mut segments = whole.clone();
    segments[4 + 56..4 + 58].fill(0);
    refused(&segments);
    let mut other = whole.clone();
    other[4..8].copy_from_slice(b"\xcf\xfa\xed\xfe");
    refused(&other);
}

#[test]
fn refuses_launchers_with_anything_else_after_the_directory() {
    let (store, paths) = fixture();
    for end in ["\0", "\0\n\0", "\0\nx", "\0\0\n"] {
        let mut bytes = format!("sh\n{}/bin{end}\x01", store.store_path).into_bytes();
        let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{end:?}");
    }
}

#[test]
fn restores_the_file_when_a_rewrite_fails() {
    let (store, _) = fixture();
    let mut launcher = launch_info(&store.store_path);
    // The program starts like an ELF one, but has no segments.
    let program = launcher.windows(4).position(|w| w == b"\x7fELF").unwrap();
    launcher[program + 56..program + 58].fill(0);
    refused(&launcher);

    // No alias of the second path fits after this prefix.
    let prefix = format!("/tmp/{}", "p".repeat(41));
    let paths = Paths::new(Path::new(&prefix), std::slice::from_ref(&store)).unwrap();
    let dangling = format!("/nix/store/{}-x", "b".repeat(32));
    let original = object(
        b'T',
        &[Block(vec![s(&store.store_path), s(dangling)]).marshal()],
    );
    let mut bytes = original.clone();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(bytes, original);
}

#[test]
fn refuses_every_truncated_compiled_ocaml_file() {
    let (store, _) = fixture();
    for (name, bytes) in files(&store.store_path) {
        // A program loses its magic, and a launcher only the end of its program.
        if name.ends_with(".byte") || name.ends_with("runtime-launch-info") {
            continue;
        }
        let first = memchr::memmem::find(&bytes, store.store_path.as_bytes()).unwrap();
        for len in first + store.store_path.len()..bytes.len() {
            // An interface without its typed tree is a whole `.cmi`.
            if name.ends_with(".cmti") && bytes[len..].starts_with(b"Caml1999") {
                continue;
            }
            refused(&bytes[..len]);
        }
    }
}

#[test]
fn relocates_text_that_starts_like_a_compiled_ocaml_file() {
    let (store, paths) = fixture();
    for start in ["Caml1999T034", "a104\x7fELF"] {
        let mut bytes = format!("{start} {}/lib\n", store.store_path).into_bytes();
        let mut report = Report::default();
        binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
        assert_eq!(report.text_files_changed, 1);
        assert_eq!(report.ocaml_files_changed, 0);
    }
}

#[test]
fn relocates_compiled_ocaml_files_in_a_tree_and_verifies_the_report() {
    let (store, _) = fixture();
    let objects = std::slice::from_ref(&store);
    let source = private();
    let root = input(source.path(), &store);
    for dir in ["darwin", "oxcaml", "with-id"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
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
        let counted = !name.ends_with(".byte") && !name.ends_with("runtime-launch-info");
        assert_eq!(report.ocaml_files_changed, usize::from(counted), "{name}");
    }
}

proptest! {
    #[test]
    fn fuzz_damaged_compiled_ocaml_files_never_panic_or_resize(
        file in any::<prop::sample::Index>(),
        damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let (store, paths) = fixture();
        let mut files = files(&store.store_path);
        let (_, mut bytes) = files.swap_remove(file.index(files.len()));
        for (at, byte) in damage {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        let len = bytes.len();
        let _ = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), len);
    }
}
