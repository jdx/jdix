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
    let mut kernel = uefi();
    put(&mut kernel, SECTIONS + 20, &0x210_u32.to_le_bytes());
    rewritten(&kernel);
    put(&mut kernel, 0x202, b"HdrS");
    refused("Linux kernel", &kernel);
    // All but the first are empty.
    let mut many = uefi();
    many.splice(SECTION..SECTION, vec![0; 0x1000]);
    put(
        &mut many,
        SECTIONS + 20,
        &(SECTION as u32 + 0x1000).to_le_bytes(),
    );
    put(&mut many, PE + 6, &[96, 0]);
    rewritten(&many);
    put(&mut many, PE + 6, &[97, 0]);
    refused("too many sections", &many);
}

#[test]
fn a_path_at_the_start_of_a_section_is_rewritten() {
    let mut file = uefi();
    put(&mut file, SECTIONS + 20, &(PATH as u32).to_le_bytes());
    put(&mut file, PATH - 1, b"x");
    let mut expected = file.clone();
    assert!(paths().rewrite(&mut expected).unwrap());
    assert_eq!(rewritten(&file), expected);
}

/// The constants with which a compiler copies `path`, 16 bytes each. The last
/// one overlaps the one before it.
fn pieces(path: &[u8]) -> Vec<u8> {
    let cut = (path.len() - 1) / 16 * 16;
    [&path[..cut], &path[path.len() - 16..]].concat()
}

#[test]
fn a_path_in_pieces_is_rewritten_or_refused() {
    let mut whole = format!("{}/lib", jq()[0].store_path).into_bytes();
    let mut file = uefi();
    file[PATH..].fill(0);
    put(&mut file, PATH, &pieces(&whole));
    let mut expected = file.clone();
    paths().rewrite(&mut whole).unwrap();
    put(&mut expected, PATH, &pieces(&whole));
    assert_eq!(rewritten(&file), expected);
    // Compilers align them, so elsewhere it isn't sure what they are.
    let constants = file[PATH..PATH + 80].to_vec();
    file[PATH..].fill(0);
    put(&mut file, PATH + 8, &constants);
    refused("not aligned", &file);
    // The path starts inside a constant.
    file[PATH..].fill(0);
    let old = format!("\0\0{}/lib", jq()[0].store_path);
    let mut new = old.clone().into_bytes();
    paths().rewrite(&mut new).unwrap();
    let mut expected = file.clone();
    put(&mut file, PATH, &pieces(old.as_bytes()));
    put(&mut expected, PATH, &pieces(&new));
    assert_eq!(rewritten(&file), expected);
}

#[test]
fn too_many_parts_of_paths_are_refused() {
    let path = jq()[0].store_path.clone();
    let mut file = uefi();
    file.extend(path.as_bytes()[11..43].repeat(1 << 13));
    let error = binary::rewrite(&mut file, &paths(), &mut Report::default()).unwrap_err();
    assert!(error.to_string().contains("too many parts"), "{error}");
}

/// Beside a whole path, one in pieces that show no whole path.
#[test]
fn a_part_of_a_hash_is_refused() {
    let path = jq()[0].store_path.clone();
    let other = PATH + 0x100;
    let case = |what: &str, constants: &[u8]| {
        let mut file = uefi();
        put(&mut file, other, constants);
        refused(what, &file);
    };
    // The string starts in the middle of a constant.
    let text = format!("prefix={path}/lib/file");
    let mut apart = Vec::new();
    for piece in text.as_bytes().chunks(16) {
        apart.extend(piece);
        apart.resize(apart.len().next_multiple_of(32), 0);
    }
    case("cut in the store directory", &apart);
    let mut wide = path.as_bytes()[..32].to_vec();
    wide.extend([0; 32]);
    wide.extend(&path.as_bytes()[32..]);
    case("32 bytes each", &wide);
    // A name of one character: the last constant overlaps the one before it.
    let short = [&path.as_bytes()[..32], &path.as_bytes()[29..45]].concat();
    case("a short string", &short);
    // Other text of the characters that a hash can have.
    let mut file = uefi();
    put(&mut file, other, &path.as_bytes()[11..18]);
    put(&mut file, other + 0x20, b"0123456789abcdfghijklmnpqrsvwxyz");
    rewritten(&file);
}

/// The first constants show a whole path, the last one starts in its hash.
#[test]
fn the_end_of_a_hash_is_refused() {
    let digits = "0123456789abcdfghijklmnpqrsvwxyz";
    for (name, more, size, lengths) in [
        ("tool-1.0", "/lib/", 32, 68..=74),
        // The second constant ends with the name.
        ("a-name-that-is-long-", "/", 32, 68..=74),
        ("ab", "/lib/", 16, 52..=58),
        ("abcd", "-debug/", 16, 55..=58),
    ] {
        let mut object = jq()[0].clone();
        object.store_path = format!("/nix/store/{digits}-{name}");
        let paths = Paths::new(Path::new("/home/user/.p"), &[object.clone()]).unwrap();
        for length in lengths {
            let mut text = format!("{}{more}", object.store_path);
            text.extend(std::iter::repeat_n('x', length - text.len()));
            let last = &text.as_bytes()[length - size..];
            assert!((1..8).contains(&(43 - (length - size))));
            // Without the last constant, it is a path like any other.
            let mut file = uefi();
            file[PATH..].fill(0);
            let shown = (length - 1) / size * size;
            put(&mut file, PATH, &text.as_bytes()[..shown]);
            let mut other = file.clone();
            put(
                &mut other,
                PATH + 0x100,
                format!("y-{name}{more}").as_bytes(),
            );
            for file in [&mut file, &mut other] {
                binary::rewrite(&mut file.clone(), &paths, &mut Report::default()).unwrap();
                put(file, PATH + 0x80, last);
                let error = binary::rewrite(file, &paths, &mut Report::default());
                let error = error.expect_err(&format!("{name}, {length} bytes"));
                assert_eq!(error.kind(), ErrorKind::Unsupported);
            }
        }
    }
}

/// The new path can have the same character before its name.
#[test]
fn a_rewritten_end_of_a_hash_is_no_part() {
    let mut same = 0;
    for number in 100..500 {
        let mut object = jq()[0].clone();
        object.store_path = format!("/nix/store/0123456789abcdfghijklmnpqrsvw{number}-jq-1.7");
        let paths = Paths::new(Path::new("/home/user/.p"), &[object.clone()]).unwrap();
        let text = format!("{}/lib/x", object.store_path);
        let mut new = text.clone().into_bytes();
        paths.rewrite(&mut new).unwrap();
        same += usize::from(new[42] == text.as_bytes()[42]);
        let mut file = uefi();
        file[PATH..].fill(0);
        let mut expected = file.clone();
        put(&mut file, PATH, &pieces(text.as_bytes()));
        put(&mut expected, PATH, &pieces(&new));
        binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap();
        assert_eq!(file, expected, "{number}");
    }
    assert!(same > 0);
}

/// Two characters that are the same where a constant could start.
#[test]
fn a_whole_path_is_not_in_pieces() {
    let mut object = jq()[0].clone();
    // The 32nd and 33rd byte of the path.
    let digits = "0123456789abcdfghijj".to_owned() + "kkllmmnnppqq";
    object.store_path = format!("/nix/store/{digits}-tool-1.0");
    let paths = Paths::new(Path::new("/home/user/.p"), std::slice::from_ref(&object)).unwrap();
    let mut file = uefi();
    file[PATH..].fill(0);
    put(&mut file, PATH, object.store_path.as_bytes());
    binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap();
}

/// The first piece ends in the name, and the next one starts with the
/// character that is missing there. So the name looks whole.
#[test]
fn a_piece_that_continues_a_name_by_chance_is_refused() {
    let mut object = jq()[0].clone();
    object.store_path = "/nix/store/nc3r8hmyxzqxpdrihd13pcis1bdi9aki-a.bba".into();
    let paths = Paths::new(Path::new("/home/user/.p"), std::slice::from_ref(&object)).unwrap();
    let path = format!("{}/bin/sh", object.store_path);
    let mut file = uefi();
    file[PATH..].fill(0);
    put(&mut file, PATH, &pieces(path.as_bytes()));
    assert!(file[PATH..].starts_with(object.store_path.as_bytes()));
    let error = binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("in pieces"), "{error}");
}

/// Another string can be the end of a path.
#[test]
fn a_prefix_that_keeps_no_names_is_refused() {
    let relocated = |prefix: usize| {
        let prefix = format!("/{}", "p".repeat(prefix - 1));
        let paths = Paths::new(Path::new(&prefix), &jq()).unwrap();
        let mut file = uefi();
        binary::rewrite(&mut file, &paths, &mut Report::default()).map(|_| file)
    };
    let tail = PATH + jq()[0].store_path.len() - 5;
    assert_eq!(relocated(41).unwrap()[tail..], uefi()[tail..]);
    let error = relocated(42).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("at most 41 bytes"), "{error}");
}

#[test]
fn a_library_in_a_dos_program_is_rewritten() {
    let library = library();
    let local = rewritten(&library);
    assert_ne!(local, library);
    let contents = [&library[..], b"between", &library].concat();
    let expected = [&local[..], b"between", &local].concat();
    assert_eq!(rewritten(&dos(&contents)), dos(&expected));
    // Data that looks like the start of another file.
    let (mut library, mut local) = (library, local);
    for file in [&mut library, &mut local] {
        put(file, 0x34 + 3 * 32, b"\x7fELF\x01\x01");
    }
    assert_eq!(rewritten(&dos(&library)), dos(&local));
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
    // The table is where it was, but its library is said to end before.
    case("bytes before the headers", table + 40 + 20, &[0, 0]);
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
