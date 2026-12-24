//! 32-bit x86 and ARM ELF files, checked as strictly as 64-bit ones.

use super::{jq, support};
use crate::{Report, binary, paths::Paths};
use std::io::{ErrorKind, Result};
use std::path::Path;

/// Where [support::elf32] puts its headers and tables.
const LOAD: usize = 52;
const INTERP: usize = LOAD + 32;
const DYNAMIC: usize = INTERP + 32;
const OFFSET: usize = 4;
const FILE_SIZE: usize = 16;
const STRTAB_ENTRY: usize = 0x380;
const STRSZ_ENTRY: usize = 0x388;
const RUNPATH_ENTRY: usize = 0x390;
const NULL_ENTRY: usize = 0x398;

fn rewrite(bytes: &mut [u8]) -> Result<Report> {
    let paths = Paths::new(Path::new("/home/user/.p"), &jq()).unwrap();
    let mut report = Report::default();
    assert!(!binary::rewrite(bytes, &paths, &mut report)?);
    Ok(report)
}

/// The error for a file that differs from a valid one in `patch`.
fn refused(patch: impl FnOnce(&mut Vec<u8>)) -> ErrorKind {
    let source = jq()[0].store_path.clone();
    let mut bytes = support::elf32(&source, &source);
    patch(&mut bytes);
    rewrite(&mut bytes).unwrap_err().kind()
}

fn put(at: usize, value: u32) -> impl FnOnce(&mut Vec<u8>) {
    move |bytes| bytes[at..at + 4].copy_from_slice(&value.to_le_bytes())
}

#[test]
fn rewrites_the_interpreter_and_runpath() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let source = &objects[0].store_path;
    let local = paths.by_source[source].display();
    let file = |root: &str| {
        support::elf32(
            &format!("{root}/lib/ld-linux.so.2"),
            &format!("{root}/lib:$ORIGIN"),
        )
    };
    let mut bytes = file(source);
    assert_eq!(rewrite(&mut bytes).unwrap().elf_files_changed, 1);
    assert_eq!(bytes, file(&local.to_string()));

    // As for 64-bit files, an empty path is a valid dynamic string.
    rewrite(&mut support::elf32(source, "")).unwrap();
}

#[test]
fn rewrites_arm_files_with_the_same_checks() {
    let source = &jq()[0].store_path;
    let paths = Paths::new(Path::new("/home/user/.p"), &jq()).unwrap();
    let local = paths.by_source[source].display().to_string();
    let file = |root: &str| {
        let mut bytes = support::elf32(&format!("{root}/lib/ld-linux-armhf.so.3"), root);
        bytes[18] = 40;
        bytes[39] = 5; // EF_ARM_EABI_VER5
        bytes
    };
    let mut bytes = file(source);
    assert_eq!(rewrite(&mut bytes).unwrap().elf_files_changed, 1);
    assert_eq!(bytes, file(&local));

    for (kind, patch) in [
        (ErrorKind::InvalidData, (STRTAB_ENTRY + 4, 0x10)),
        (ErrorKind::InvalidData, (INTERP + FILE_SIZE, 4)),
        (ErrorKind::InvalidData, (NULL_ENTRY, 1)),
        (ErrorKind::Unsupported, (LOAD, 0)),
    ] {
        let arm = |bytes: &mut Vec<u8>| {
            bytes[18] = 40;
            put(patch.0, patch.1)(bytes);
        };
        assert_eq!(refused(arm), kind);
    }
    // Big-endian ARM, and objects, which only the linker reads.
    for (at, value) in [(5, 2), (16, 1)] {
        let other = |bytes: &mut Vec<u8>| {
            bytes[18] = 40;
            bytes[at] = value;
        };
        assert_eq!(refused(other), ErrorKind::Unsupported);
    }
}

#[test]
fn refuses_other_machines_classes_and_byte_orders() {
    // PowerPC, MIPS and x32, which is ELF32 for EM_X86_64.
    for machine in [20, 8, 62, 0] {
        assert_eq!(refused(|b| b[18] = machine), ErrorKind::Unsupported);
    }
    assert_eq!(refused(|b| b[5] = 2), ErrorKind::Unsupported);
    for class in [0, 3] {
        assert_eq!(refused(|b| b[4] = class), ErrorKind::Unsupported);
    }
    // Neither class can pass for the other.
    assert_eq!(refused(|b| b[4] = 2), ErrorKind::Unsupported);
    let source = jq()[0].store_path.clone();
    let mut wide = support::elf(&source, &source);
    wide[4] = 1;
    assert_eq!(
        rewrite(&mut wide).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}

#[test]
fn refuses_what_it_cannot_check() {
    let past_end = 0x401;
    let cases: [(&str, usize, u32); 11] = [
        ("identification version", 4, 0x0002_0101),
        ("program header offset", 28, past_end),
        ("program header size and count", 42, 0x0003_0038),
        ("loadable segment range", LOAD + FILE_SIZE, past_end),
        ("interpreter offset", INTERP + OFFSET, past_end),
        ("unterminated interpreter", INTERP + FILE_SIZE, 4),
        ("dynamic table range", DYNAMIC + OFFSET, past_end),
        ("string table address", STRTAB_ENTRY + 4, 0x10),
        ("string table size", STRSZ_ENTRY + 4, u32::MAX),
        ("string offset", RUNPATH_ENTRY + 4, u32::MAX),
        ("unterminated dynamic table", NULL_ENTRY, 1),
    ];
    for (name, at, value) in cases {
        assert_eq!(refused(put(at, value)), ErrorKind::InvalidData, "{name}");
    }
    // A string table without its entry, and strings that no byte ends.
    for entry in [STRTAB_ENTRY, STRSZ_ENTRY] {
        assert_eq!(refused(put(entry, 0x15)), ErrorKind::InvalidData);
    }
    assert_eq!(
        refused(|b| {
            let len = jq()[0].store_path.len();
            b[0x301 + len] = b'x';
        }),
        ErrorKind::InvalidData
    );
    assert_eq!(refused(put(LOAD, 0)), ErrorKind::Unsupported);
    assert_eq!(refused(|b| b.truncate(0x355)), ErrorKind::InvalidData);
}
