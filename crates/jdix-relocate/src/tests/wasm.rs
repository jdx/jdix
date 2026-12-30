//! WebAssembly objects in static libraries, written here with only what
//! relocation reads.
use super::archive::{ROOT, source};
use super::gnu_archive::{gnu, refused};
use super::macho_archive::{accepted, lines, survives_damage};
use super::{Paths, Report, bitcode, private};
use crate::binary;

/// A number of any size in groups of seven bits, with a last group more than
/// needed, as LLVM leaves space for a size.
fn number(mut value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.extend_from_slice(&[value as u8 | 0x80, 0]);
    bytes
}

fn section(kind: u8, content: &[u8]) -> Vec<u8> {
    [&[kind], &number(content.len())[..], content].concat()
}

fn custom(name: &str, content: &[u8]) -> Vec<u8> {
    section(0, &[&[name.len() as u8], name.as_bytes(), content].concat())
}

/// The version and no more.
const LINKING: &[u8] = &[2];

/// A relocation section for the one with number `target`.
fn relocations(target: u8, entries: &[(u8, usize)]) -> Vec<u8> {
    let mut content = vec![target, entries.len() as u8];
    for &(kind, at) in entries {
        content.push(kind);
        content.extend_from_slice(&number(at));
        // The function, and what to add: -1.
        content.extend_from_slice(&[0, 0x7f]);
    }
    custom("reloc..debug_line", &content)
}

fn module(sections: &[Vec<u8>]) -> Vec<u8> {
    [&b"\0asm\x01\0\0\0"[..], &sections.concat()].concat()
}

/// A line table whose program sets an address.
fn table(folders: &[&str], files: &[(&str, u8)]) -> Vec<u8> {
    let mut table = lines(folders, files);
    let end = table.len() - 3;
    table.splice(end..end, [0, 5, 2, 0, 0, 0, 0]);
    let len = (table.len() - 4) as u32;
    table[..4].copy_from_slice(&len.to_le_bytes());
    table
}

/// Where the address in a line table is.
fn address(table: &[u8]) -> usize {
    table.len() - 7
}

/// An object with line tables, and a relocation for each address in them.
fn with_tables(tables: &[Vec<u8>]) -> Vec<u8> {
    let mut entries = Vec::new();
    let mut at = 0;
    for table in tables {
        entries.push((8, at + address(table)));
        at += table.len();
    }
    module(&[
        section(1, &[0]),
        custom(".debug_line", &tables.concat()),
        custom("linking", LINKING),
        relocations(1, &entries),
    ])
}

/// As Clang writes the header of its own folder.
fn first(path: &str) -> Vec<u8> {
    let folder = format!("{path}/lib/clang/22/include");
    table(
        &["cache/sysroot/include", &folder],
        &[("a.c", 0), ("stddef.h", 2)],
    )
}

fn library(object: Vec<u8>) -> Vec<u8> {
    let plain = module(&[section(1, &[0]), custom("linking", LINKING)]);
    gnu(&[("plain.o", plain), ("a_name_with_a_path.o", object)])
}

#[test]
fn line_tables_of_webassembly_objects_relocate() {
    accepted(|path| library(with_tables(&[first(path)])));
    accepted(|path| {
        let file = format!("{path}/src/a.c");
        let second = table(&[path], &[(&file, 0), ("b.h", 1), (&file, 1)]);
        library(with_tables(&[first(path), second, first("/usr")]))
    });
}

#[test]
fn webassembly_objects_with_a_path_elsewhere_are_refused() {
    let good = first(ROOT);
    let linking = || custom("linking", LINKING);
    let lines = |table: &[u8]| custom(".debug_line", table);
    let relocated =
        |entries: &[(u8, usize)]| module(&[lines(&good), linking(), relocations(0, entries)]);
    let at = address(&good);
    accepted(|path| {
        let entry = relocations(0, &[(8, at)]);
        library(module(&[lines(&first(path)), linking(), entry]))
    });
    let mut other_version = good.clone();
    other_version[4] = 5;
    let mut trailing = good.clone();
    trailing.extend_from_slice(ROOT.as_bytes());
    let in_program = [&good[..good.len() - 3], ROOT.as_bytes()].concat();
    let split = table(&["/nix/store"], &[(&ROOT[11..], 1)]);
    let beside = custom("name", &ROOT.as_bytes()[11..]);
    for (case, object) in [
        ("data", module(&[section(11, ROOT.as_bytes()), linking()])),
        (
            "other debug information",
            module(&[custom(".debug_str", ROOT.as_bytes()), linking()]),
        ),
        (
            "the name of a section",
            module(&[custom(ROOT, b""), linking()]),
        ),
        ("DWARF 5", with_tables(&[other_version])),
        ("after a table", module(&[lines(&trailing), linking()])),
        ("in a program", module(&[lines(&in_program), linking()])),
        ("no object", module(&[lines(&good)])),
        (
            "another object version",
            module(&[lines(&good), custom("linking", &[1])]),
        ),
        (
            "two of a section",
            module(&[lines(&good), lines(&good), linking()]),
        ),
        ("another relocation", relocated(&[(9, at)])),
        ("a relocation in a name", relocated(&[(8, 40)])),
        ("a relocation beside an address", relocated(&[(8, at + 1)])),
        ("a relocation after the table", relocated(&[(8, at + 400)])),
        (
            "relocations before their section",
            module(&[relocations(1, &[(8, at)]), lines(&good), linking()]),
        ),
        ("a cut section", {
            let mut object = with_tables(&[first(ROOT)]);
            object.pop();
            object
        }),
        (
            "the folder of the store apart",
            with_tables(&[good.clone(), split]),
        ),
        (
            "a name without its folder",
            module(&[lines(&good), linking(), beside]),
        ),
    ] {
        refused(case, library(object));
    }
    let mut control = first(ROOT);
    let slash = control.iter().rposition(|&b| b == b'/').unwrap();
    control[slash] = 1;
    refused("a control character", library(with_tables(&[control])));
}

#[test]
fn a_store_name_apart_from_its_folder_says_so() {
    let split = table(&["/nix/store"], &[(&ROOT[11..], 1)]);
    let whole = with_tables(&[first(ROOT)]);
    let mut bytes = gnu(&[("a.o", with_tables(&[split])), ("b.o", whole)]);
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert!(error.to_string().contains("without its folder"), "{error}");
}

// Emscripten's libraries for link-time optimization have both.
#[test]
fn webassembly_objects_relocate_beside_bitcode() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let wasm = with_tables(&[first(ROOT)]);
    let mut bytes = gnu(&[("a.o", bitcode::object()), ("b.o", wasm.clone())]);
    let len = bytes.len();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert_eq!(bytes.len(), len);
    assert!(memchr::memmem::find(&bytes, &ROOT.as_bytes()[11..43]).is_none());
    let mut alone = gnu(&[("b.o", wasm)]);
    binary::rewrite(&mut alone, &paths, &mut Report::default()).unwrap();
    assert!(bytes.ends_with(&alone[alone.len() - 200..]));
}

#[test]
fn a_damaged_webassembly_object_only_changes_in_paths() {
    survives_damage(&library(with_tables(&[first(ROOT)])));
}
