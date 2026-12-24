//! Big-endian 64-bit ELF files, such as the test files of a tool that reads
//! ELF, checked as strictly as little-endian ones.

use super::{jq, support};
use crate::{Report, binary, paths::Paths};
use std::io::{ErrorKind, Result};
use std::path::Path;

/// Where [support::elf] puts its headers and tables.
const LOAD: usize = 64;
const INTERP: usize = LOAD + 56;
const DYNAMIC: usize = INTERP + 56;
const OFFSET: usize = 8;
const FILE_SIZE: usize = 32;
const STRTAB_ENTRY: usize = 0x380;
const STRSZ_ENTRY: usize = 0x390;
const RUNPATH_ENTRY: usize = 0x3a0;
const NULL_ENTRY: usize = 0x3b0;

/// [support::elf] for 64-bit PowerPC, with every number the other way round.
fn elf(interp: &str, runpath: &str) -> Vec<u8> {
    let mut bytes = support::elf(interp, runpath);
    bytes[18] = 21;
    let mut at = 16;
    let mut swap = |start, widths: &[usize]| {
        at = start;
        for width in widths {
            bytes[at..at + width].reverse();
            at += width;
        }
    };
    swap(16, &[2, 2, 4, 8, 8, 8, 4, 2, 2, 2, 2, 2, 2]);
    for header in [LOAD, INTERP, DYNAMIC] {
        swap(header, &[4, 4, 8, 8, 8, 8, 8, 8]);
    }
    swap(STRTAB_ENTRY, &[8; 8]);
    bytes[5] = 2;
    bytes
}

fn paths() -> Paths {
    Paths::new(Path::new("/home/user/.p"), &jq()).unwrap()
}

fn rewrite(bytes: &mut [u8]) -> Result<Report> {
    let mut report = Report::default();
    assert!(!binary::rewrite(bytes, &paths(), &mut report)?);
    Ok(report)
}

/// The error for a file that differs from a valid one in `patch`.
fn refused(patch: impl FnOnce(&mut Vec<u8>)) -> ErrorKind {
    let source = jq()[0].store_path.clone();
    let mut bytes = elf(&source, &source);
    patch(&mut bytes);
    rewrite(&mut bytes).unwrap_err().kind()
}

#[test]
fn rewrites_the_interpreter_and_runpath() {
    let source = &jq()[0].store_path;
    let local = paths().by_source[source].display().to_string();
    // A path that no object of the closure has gets a name that never exists.
    let other = format!("/nix/store/{}-hello-2.10", "0".repeat(32));
    let mut bytes = elf(&format!("{source}/lib/ld64.so.2"), &format!("{other}/lib"));
    assert_eq!(rewrite(&mut bytes).unwrap().elf_files_changed, 1);
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("/nix/store/") && text.contains(&local));

    let mut bytes = elf(source, source);
    rewrite(&mut bytes).unwrap();
    assert_eq!(bytes, elf(&local, &local));
}

#[test]
fn refuses_what_it_cannot_check() {
    let word = |at: usize, value: u64| {
        move |b: &mut Vec<u8>| b[at..at + 8].copy_from_slice(&value.to_be_bytes())
    };
    let past_end = 0x401;
    let cases = [
        ("program header offset", 32, past_end),
        ("loadable segment range", LOAD + FILE_SIZE, past_end),
        ("interpreter offset", INTERP + OFFSET, past_end),
        ("unterminated interpreter", INTERP + FILE_SIZE, 4),
        ("dynamic table range", DYNAMIC + OFFSET, past_end),
        ("string table address", STRTAB_ENTRY + 8, 0x10),
        ("string table size", STRSZ_ENTRY + 8, u64::MAX),
        ("no string table", STRTAB_ENTRY, 0x15),
        ("string offset", RUNPATH_ENTRY + 8, u64::MAX),
        ("unterminated dynamic table", NULL_ENTRY, 1),
    ];
    for (name, at, value) in cases {
        assert_eq!(refused(word(at, value)), ErrorKind::InvalidData, "{name}");
    }
    // No loadable segment, and an object that is only an input of the linker.
    assert_eq!(refused(|b| b[LOAD + 3] = 4), ErrorKind::Unsupported);
    assert_eq!(refused(|b| b[17] = 1), ErrorKind::Unsupported);
    // Neither byte order can pass for the other, and there is no third.
    for order in [0, 1, 3] {
        assert!(matches!(
            refused(|b| b[5] = order),
            ErrorKind::Unsupported | ErrorKind::InvalidData
        ));
    }
    // 32-bit files are read in one byte order only.
    assert_eq!(refused(|b| b[4] = 1), ErrorKind::Unsupported);
}

#[test]
fn refuses_a_v8_snapshot_whose_checksum_it_would_not_find() {
    let field = |text: &str| {
        let mut field = text.as_bytes().to_vec();
        field.resize(64, 0);
        move |b: &mut Vec<u8>| b.extend(field)
    };
    assert_eq!(refused(field("11.3.244.8-node.23")), ErrorKind::Unsupported);
    // Another version, which V8 does not check, or other text.
    let source = &jq()[0].store_path;
    for text in ["12.4.254.21-node.33", "11.3.", "11.3 kB"] {
        let mut bytes = elf(source, source);
        field(text)(&mut bytes);
        rewrite(&mut bytes).unwrap();
    }
}
