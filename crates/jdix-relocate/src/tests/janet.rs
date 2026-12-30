//! The image of Janet's core library in its static library. The images here only
//! have a few of the values of a real one.
use super::archive::{ROOT, rejected};
use super::archive_arrays::{Object, accepted};
use super::gnu_archive::refused;
use super::macho_archive::{self, Section, Symbol, archive, object, section, survives_damage};

const NAME: &[u8] = b"janet_core_image_bytes";

/// A string as `marshal` writes it.
fn string(text: &str) -> Vec<u8> {
    let len = text.len();
    let len = match len {
        0..128 => vec![len as u8],
        _ => vec![0x80 | (len >> 8) as u8, len as u8],
    };
    [&[206], &len[..], text.as_bytes()].concat()
}

/// An image with a string between other values, whose bytes are no text.
fn image(string: &[u8]) -> Vec<u8> {
    [
        b"\xd3\x02\xd0\x07syspath\xda\x08",
        string,
        b"\xda\x81\xdf\xcb",
    ]
    .concat()
}

fn elf(string: &[u8]) -> Object {
    let mut object = Object::with(&image(string));
    object.name = NAME;
    object
}

/// `__const` with the array between two others, `__data` with the number of its
/// bytes, and the symbols of the four.
fn parts(string: &[u8]) -> (Vec<Section>, Vec<Symbol>) {
    let mut bytes = vec![7; 8];
    let start = bytes.len();
    bytes.extend_from_slice(&image(string));
    let end = bytes.len();
    bytes.extend_from_slice(&[9; 8]);
    let symbol = |name: &str, at: usize| Symbol {
        name: name.into(),
        kind: 14, // N_SECT
        section: 2,
        offset: at as u64,
    };
    let symbols = vec![
        symbol("_after", end),
        symbol("_janet_core_image_bytes", start),
        symbol("ltmp1", 0),
        Symbol {
            name: "_janet_core_image_size".into(),
            kind: 15, // The same, for other objects.
            section: 3,
            offset: 8,
        },
    ];
    let mut data = vec![0; 8];
    data.extend_from_slice(&((end - start) as u64).to_le_bytes());
    let sections = vec![
        section("__TEXT", "__text", &[0; 8]),
        section("__TEXT", "__const", &bytes),
        section("__DATA", "__data", &data),
    ];
    (sections, symbols)
}

fn macho(string: &[u8]) -> Vec<u8> {
    let (sections, symbols) = parts(string);
    archive(&object(&sections, &[symbols]))
}

/// What a string can hold around a path.
fn texts(path: &str) -> [String; 4] {
    [
        format!("{path}/lib/janet"),
        format!("{path}/lib:{path}/bin"),
        // The length takes two bytes from 128 on.
        format!("{path}/{}", "x".repeat(127)),
        format!("{path}/{}", "x".repeat(8000)),
    ]
}

#[test]
fn a_path_in_janets_image_relocates() {
    for i in 0..4 {
        accepted("ELF", |path| elf(&string(&texts(path)[i])));
        macho_archive::accepted(|path| macho(&string(&texts(path)[i])));
    }
    accepted("two strings", |path| {
        elf(&[string(path), string(&format!("{path}/lib"))].concat())
    });
}

#[test]
fn a_path_elsewhere_in_janets_image_is_refused() {
    let good = string(&format!("{ROOT}/lib"));
    let with = |at: usize, byte: u8| {
        let mut string = good.clone();
        string[at] = byte;
        string
    };
    let short = (ROOT.len() - 1) as u8;
    for (case, string) in [
        ("another type", with(0, 207)),
        ("a string that ends in the path", with(1, short)),
        ("a string that ends after the image", with(1, 0x7f)),
        (
            "a string that ends in another value",
            with(1, good.len() as u8 + 2),
        ),
        ("a path without a length", ROOT.as_bytes().to_vec()),
        ("a path inside a string", string(&format!("-L{ROOT}"))),
        ("a control character", string(&format!("{ROOT}/\x01"))),
        (
            "a negative length",
            [&[206, 0xa0, 0x40], ROOT.as_bytes()].concat(),
        ),
        ("one string of two", [good.clone(), with(0, 207)].concat()),
    ] {
        refused(case, elf(&string).library());
        rejected(macho(&string));
    }
}

#[test]
fn only_janets_own_array_is_read_as_an_image() {
    let good = string(ROOT);
    let mut object = elf(&good);
    object.name = b"janet_core_image";
    refused("another name", object.library());
    let mut object = elf(&good);
    object.relocations = vec![object.text().start + 16];
    refused("a relocation", object.library());
    let mut object = elf(&good);
    let start = object.text().start;
    object.symbols.push((start + 4, 8, 1, 1));
    refused("a symbol inside", object.library());

    let refuse = |change: &dyn Fn(&mut Vec<Section>, &mut Vec<Symbol>)| {
        let (mut sections, mut symbols) = parts(&good);
        change(&mut sections, &mut symbols);
        rejected(archive(&macho_archive::object(&sections, &[symbols])));
    };
    refuse(&|_, symbols| symbols[1].name = "_janet_core_image".into());
    refuse(&|_, symbols| symbols[1].name = "janet_core_image_bytes".into());
    refuse(&|_, symbols| symbols[1].kind = 0x24); // For debuggers.
    refuse(&|_, symbols| symbols[1].section = 1);
    // The next one starts in the string.
    refuse(&|_, symbols| symbols[0].offset -= 8);
    refuse(&|_, symbols| symbols.push(symbols[1].clone()));
    refuse(&|sections, _| sections[1].relocations.push((0, macho_archive::ADDRESS)));
    refuse(&|sections, _| sections[1].flags = 1);
    refuse(&|sections, _| sections[1].name = "__const2");
    refuse(&|sections, _| sections.push(section("__TEXT", "__const", &image(&good))));
    // The number of its bytes.
    refuse(&|_, symbols| symbols[3].name = "_janet_core_image".into());
    refuse(&|_, symbols| symbols[3].kind = 1); // In another object.
    refuse(&|_, symbols| symbols[3].offset = 9);
    refuse(&|_, symbols| symbols.push(symbols[3].clone()));
    refuse(&|sections, _| sections[2].relocations.push((8, macho_archive::ADDRESS)));
    refuse(&|sections, _| sections[2].bytes[8] += 1);
    refuse(&|sections, _| sections[2].bytes[8] -= 8);
    refuse(&|sections, _| sections[2].bytes[15] = 0xff);
    let (sections, symbols) = parts(&good);
    rejected(archive(&macho_archive::object(&sections, &[])));
    rejected(archive(&macho_archive::object(
        &sections,
        &[symbols.clone(), symbols],
    )));
}

#[test]
fn a_constant_behind_janets_image_is_refused() {
    // No symbol tells it from the array. It reads like one of its strings.
    let behind = |array: &str, constant: &str| {
        let (mut sections, mut symbols) = parts(&string(array));
        symbols.remove(0);
        sections[1].bytes.extend_from_slice(&string(constant));
        archive(&object(&sections, &[symbols]))
    };
    rejected(behind(ROOT, ROOT));
    rejected(behind("/usr", ROOT));
    macho_archive::accepted(|path| behind(path, "/usr"));
}

#[test]
fn a_damaged_janet_image_only_changes_in_paths() {
    let string = string(&format!("{ROOT}/lib"));
    survives_damage(&elf(&string).library());
    survives_damage(&macho(&string));
}

/// Its symbols say where the image is.
#[test]
fn janets_image_in_an_object_with_a_gap_is_refused() {
    let object = |path: &str| {
        let (mut sections, symbols) = parts(&string(&texts(path)[0]));
        sections.push(section("__LD", "__compact_unwind", &[0; 8]));
        object(&sections, &[symbols])
    };
    macho_archive::accepted(|path| archive(&object(path)));
    // Before the image, before the number with its length, and after both.
    for from in [2, 3, 4] {
        // Also further than the object is long.
        for by in [0x40, 0x10_0000] {
            let mut object = object(ROOT);
            super::macho_gaps::shift(&mut object, from, by);
            rejected(archive(&object));
        }
    }
}
