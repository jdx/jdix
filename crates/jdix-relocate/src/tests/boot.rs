//! SYSLINUX's programs for UEFI and DOS, with the paths of its own library
//! directory in the store.

use super::{jq, support};
use crate::{Report, binary, paths::Paths};
use std::io::ErrorKind;
use std::path::Path;

const PE: usize = 0x80;
const OPTIONAL: usize = PE + 24;
const SECTIONS: usize = OPTIONAL + 160;
/// Where the one section starts, and where the path in it is.
const SECTION: usize = 0x200;
const PATH: usize = SECTION + 0x40;

fn put(bytes: &mut [u8], at: usize, new: &[u8]) {
    bytes[at..at + new.len()].copy_from_slice(new);
}

/// An UEFI application with six directories and one section, which starts
/// with a store path at [PATH].
fn uefi() -> Vec<u8> {
    let mut file = vec![0; 0x600];
    put(&mut file, 0, b"MZ");
    put(&mut file, 0x3c, &(PE as u32).to_le_bytes());
    put(&mut file, PE, b"PE\0\0\x64\x86\x01\0");
    put(&mut file, PE + 20, &160_u16.to_le_bytes());
    put(&mut file, OPTIONAL, &0x20b_u16.to_le_bytes());
    put(&mut file, OPTIONAL + 68, &10_u16.to_le_bytes());
    put(&mut file, OPTIONAL + 108, &6_u32.to_le_bytes());
    put(&mut file, SECTIONS, b".text");
    put(&mut file, SECTIONS + 16, &0x300_u32.to_le_bytes());
    put(&mut file, SECTIONS + 20, &(SECTION as u32).to_le_bytes());
    let path = format!("{}/lib/ld.so", jq()[0].store_path);
    put(&mut file, PATH, path.as_bytes());
    file
}

/// A 32-bit library with section headers at its end.
fn library() -> Vec<u8> {
    let path = &jq()[0].store_path;
    let mut file = support::elf32(&format!("{path}/lib/ld.so"), &format!("{path}/lib"));
    let table = file.len();
    put(&mut file, 32, &(table as u32).to_le_bytes());
    put(&mut file, 46, &[40, 0, 2, 0]);
    file.resize(table + 80, 0);
    // All before the table, as one section.
    put(&mut file, table + 40 + 4, &[1]);
    put(&mut file, table + 40 + 20, &(table as u32).to_le_bytes());
    file
}

/// A DOS program with `contents`.
fn dos(contents: &[u8]) -> Vec<u8> {
    let mut file = vec![0x90; 700];
    file[..0x40].fill(0);
    put(&mut file, 0, b"MZ");
    file.extend(contents);
    file.extend([1; 33]);
    let (pages, last) = (file.len().div_ceil(512), file.len() % 512);
    put(&mut file, 2, &(last as u16).to_le_bytes());
    put(&mut file, 4, &(pages as u16).to_le_bytes());
    file
}

fn paths() -> Paths {
    Paths::new(Path::new("/home/user/.p"), &jq()).unwrap()
}

fn rewritten(file: &[u8]) -> Vec<u8> {
    let mut data = file.to_vec();
    assert!(!binary::rewrite(&mut data, &paths(), &mut Report::default()).unwrap());
    data
}

fn refused(what: &str, file: &[u8]) {
    let error = binary::rewrite(&mut file.to_vec(), &paths(), &mut Report::default());
    let error = error.expect_err(what);
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
}

#[test]
fn an_uefi_application_is_rewritten() {
    let mut expected = uefi();
    assert!(paths().rewrite(&mut expected).unwrap());
    assert_ne!(expected, uefi());
    assert_eq!(rewritten(&uefi()), expected);
    // Drivers, no directories, and a section without contents.
    let mut other = uefi();
    other[OPTIONAL + 68] = 12;
    other[OPTIONAL + 108] = 0;
    put(&mut other, PE + 6, &[2, 0]);
    let mut expected = other.clone();
    assert!(paths().rewrite(&mut expected).unwrap());
    assert_eq!(rewritten(&other), expected);
}

#[test]
fn other_portable_executables_are_refused() {
    let case = |what: &str, at: usize, new: &[u8]| {
        let mut file = uefi();
        put(&mut file, at, new);
        refused(what, &file);
    };
    case("no PE header", PE, b"XE");
    case("header behind the end", 0x3c, &[0xff; 4]);
    case("Windows", OPTIONAL + 68, &[3]);
    case("checksum", OPTIONAL + 64, &[1]);
    case("signature", OPTIONAL + 112 + 32, &[1]);
    case("unknown kind", OPTIONAL, &[7]);
    case("cut optional header", PE + 20, &[60]);
    case("more sections", PE + 6, &[0xff, 0xff]);
    case("section behind the end", SECTIONS + 16, &[0, 0, 1]);
    case("section over the headers", SECTIONS + 20, &[0x10, 0]);
    case("path behind the section", SECTIONS + 16, &[0x40, 0]);
    case("path before the section", SECTIONS + 20, &[0x50, 2]);
    case("text before the path", PATH - 1, b"x");
    let end = PATH + jq()[0].store_path.len() + "/lib/ld.so".len();
    case("text behind the path", end, b"\"");
    let wide: Vec<u8> = (jq()[0].store_path.bytes()).flat_map(|b| [b, 0]).collect();
    case("UTF-16", SECTION + 0x100, &wide);
}

#[test]
fn a_library_in_a_dos_program_is_rewritten() {
    let library = library();
    let local = rewritten(&library);
    assert_ne!(local, library);
    let contents = [&library[..], b"between", &library].concat();
    let expected = [&local[..], b"between", &local].concat();
    assert_eq!(rewritten(&dos(&contents)), dos(&expected));
}

#[test]
fn other_dos_programs_are_refused() {
    let path = jq()[0].store_path.clone();
    refused("path in the program", &dos(path.as_bytes()));
    let both = [&library()[..], path.as_bytes()].concat();
    refused("path behind the library", &dos(&both));
    let case = |what: &str, at: usize, new: &[u8]| {
        let mut file = dos(&library());
        put(&mut file, at, new);
        refused(what, &file);
    };
    case("size", 2, &[1]);
    case("no pages", 4, &[0]);
    case("relocations", 6, &[1]);
    case("checksum", 0x12, &[1]);
    let table = 700 + library().len() - 80;
    case("section behind the headers", table + 40 + 21, &[0xff]);
    case("no sections", 700 + 48, &[0]);
    case("header table behind the end", 700 + 33, &[0xff]);
    case("64 bits", 700 + 4, &[2]);
    let mut newer = dos(&library());
    put(&mut newer, 0x3c, &100_u32.to_le_bytes());
    put(&mut newer, 100, b"NE");
    refused("16-bit Windows", &newer);
}

/// Whatever a byte of a header is, no store path stays.
#[test]
fn no_reference_stays_in_a_changed_program() {
    let store = jq()[0].store_path.clone().into_bytes();
    for file in [uefi(), dos(&library())] {
        let heads = (0..0x40).chain(PE..SECTIONS + 40).chain(700..752);
        for at in heads.filter(|&at| !(PATH..700).contains(&at)) {
            for flip in [1, 0x10, 0x80, 0xff] {
                let mut data = file.clone();
                data[at] ^= flip;
                if binary::rewrite(&mut data, &paths(), &mut Report::default()).is_ok() {
                    assert!(memchr::memmem::find(&data, &store).is_none(), "{at}");
                }
            }
        }
    }
}
