//! The path of OpenSSL in the static library of .NET's SDK, as in
//! `opensslshim.c.o`, and forms that differ from it.
use super::archive::{ROOT, source};
use super::gnu_archive::{gnu, put, refused};
use super::{Paths, Report, binary, private};
use crate::binary::openssl_shim::{
    BLOCK, BLOCK_FIELDS, HEAD, HEAD_FIELDS, LAST, LOADS, SIZE, TAIL, TAIL_FIELD,
};

const PC32: u64 = 2;
const PLT32: u64 = 4;
const CODE: u16 = 1;
const ARRAY: u16 = 2;
const LOCAL: u8 = 0;
const GLOBAL: u8 = 1;

/// The symbols of the object, by number.
const PATH: u64 = 1;
const OTHER: u64 = 2;
const STRCAT: u64 = 3;
const DLOPEN: u64 = 4;

#[derive(Clone)]
struct Object {
    machine: u64,
    array: Vec<u8>,
    code: Vec<u8>,
    code_flags: u64,
    /// Where each relocation writes, its type, symbol and addend.
    relocations: Vec<(u64, u64, u64, i64)>,
    /// The type of the table with them, and the section it is for.
    table: (u64, u64),
    /// The section with the symbols that it uses.
    link: u64,
    /// Name, binding, section and value.
    symbols: Vec<(&'static str, u8, u16, u64)>,
}

/// As Clang writes it, with a library for each of `versions`.
fn shim(path: &str, versions: usize) -> Object {
    let mut array = format!("{path}/lib/libssl.so.").into_bytes();
    array.resize(array.len() + 33, 0);
    let len = array.len();
    let mut code = HEAD.to_vec();
    code[LAST] = (len as u8).wrapping_sub(0xa0);
    code[SIZE] = len as u8;
    let mut relocations: Vec<_> = (LOADS.into_iter().enumerate())
        .map(|(i, at)| match i {
            0 => (at as u64, PC32, PATH, len as i64 - 20),
            _ => (at as u64, PC32, PATH, 0x60 - 16 * i as i64 - 4),
        })
        .collect();
    relocations.extend(HEAD_FIELDS.map(|at| match at {
        0xad => (at as u64, PLT32, STRCAT, -4),
        0xba => (at as u64, PLT32, DLOPEN, -4),
        _ => (at as u64, PC32, OTHER, -4),
    }));
    for _ in 0..versions {
        relocations.extend(BLOCK_FIELDS.map(|at| ((code.len() + at) as u64, PC32, OTHER, -4)));
        code.extend(BLOCK);
    }
    relocations.push(((code.len() + TAIL_FIELD) as u64, PLT32, OTHER, -4));
    code.extend(TAIL);
    Object {
        machine: 62,
        array,
        code,
        code_flags: 6,
        relocations,
        table: (4, CODE.into()),
        link: 4,
        symbols: vec![
            ("", LOCAL, ARRAY, 0),
            ("other", GLOBAL, 0, 0),
            ("__strcat_chk", GLOBAL, 0, 0),
            ("dlopen", GLOBAL, 0, 0),
        ],
    }
}

impl Object {
    fn bytes(&self) -> Vec<u8> {
        let mut names = b"\0".to_vec();
        let mut symbols = vec![0; 24];
        for &(name, binding, section, value) in &self.symbols {
            let at = symbols.len();
            symbols.resize(at + 24, 0);
            put(&mut symbols, at, names.len() as u64, 4);
            symbols[at + 4] = binding << 4;
            put(&mut symbols, at + 6, section.into(), 2);
            put(&mut symbols, at + 8, value, 8);
            names.extend_from_slice(name.as_bytes());
            names.push(0);
        }
        let mut relocations = Vec::new();
        for &(at, kind, symbol, addend) in &self.relocations {
            relocations.extend(at.to_le_bytes());
            relocations.extend((symbol << 32 | kind).to_le_bytes());
            relocations.extend(addend.to_le_bytes());
        }
        let mut bytes = vec![0; 64];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        let mut table = vec![0; 64];
        for (kind, flags, content, link, info, entry) in [
            (1, self.code_flags, &self.code, 0, 0, 0),
            (1, 2, &self.array, 0, 0, 0),
            (
                self.table.0,
                0x40,
                &relocations,
                self.link,
                self.table.1,
                24,
            ),
            (2, 0, &symbols, 5, 2, 24),
            (3, 0, &names, 0, 0, 0),
        ] {
            bytes.resize(bytes.len().next_multiple_of(16), 0);
            let at = table.len();
            table.resize(at + 64, 0);
            for (field, value, width) in [
                (4, kind, 4),
                (8, flags, 8),
                (24, bytes.len() as u64, 8),
                (32, content.len() as u64, 8),
                (40, link, 4),
                (44, info, 4),
                (56, entry, 8),
            ] {
                put(&mut table, at + field, value, width);
            }
            bytes.extend_from_slice(content);
        }
        bytes.resize(bytes.len().next_multiple_of(16), 0);
        for (at, value, width) in [
            (16, 1, 2), // ET_REL
            (18, self.machine, 2),
            (20, 1, 4),
            (40, bytes.len() as u64, 8),
            (52, 64, 2),
            (58, 64, 2),
            (60, 6, 2),
            (62, 5, 2),
        ] {
            put(&mut bytes, at, value, width);
        }
        bytes.extend_from_slice(&table);
        bytes
    }

    fn library(&self) -> Vec<u8> {
        gnu(&[("opensslshim.c.o", self.bytes())])
    }
}

#[test]
fn the_path_is_rewritten_and_nothing_else() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    for versions in [1, 3, 5, 6] {
        let old = shim(ROOT, versions);
        let mut bytes = old.library();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        let mut new = old.clone();
        assert!(paths.rewrite(&mut new.array).unwrap());
        assert!(new.array.ends_with(&old.array[ROOT.len()..]));
        assert!(!new.array.starts_with(b"/nix/store/"));
        assert!(bytes == new.library(), "{versions}");
    }
}

#[test]
fn every_length_is_accepted_whose_constants_reach_all_of_the_array() {
    let prefix = private();
    for len in 45..70 {
        let mut path = ROOT.to_owned();
        path.truncate(len);
        while path.len() < len {
            path.push('x');
        }
        let object = shim(&path, 5);
        let store = crate::StoreObject {
            store_path: path,
            ..source()
        };
        let paths = Paths::new(prefix.path(), &[store]).unwrap();
        let result = binary::rewrite(&mut object.library(), &paths, &mut Report::default());
        assert_eq!(result.is_ok(), (49..=64).contains(&len), "{len}");
    }
}

#[test]
fn any_other_code_is_refused() {
    let object = shim(ROOT, 2);
    let written = |at: usize| {
        let mut fields = object.relocations.iter().map(|r| r.0 as usize);
        fields.any(|field| (field..field + 4).contains(&at))
    };
    for at in 0..object.code.len() {
        if !written(at) {
            for bit in [1, 0x80] {
                let mut other = object.clone();
                other.code[at] ^= bit;
                refused(at, other.library());
            }
        }
    }
    let size = object.code.len();
    for change in [
        |code: &mut Vec<u8>| code.push(0x90),
        |code: &mut Vec<u8>| code.truncate(code.len() - 1),
        |code: &mut Vec<u8>| code.extend(TAIL),
        |code: &mut Vec<u8>| code.clear(),
    ] {
        let mut other = object.clone();
        change(&mut other.code);
        refused(other.code.len(), other.library());
    }
    assert_eq!(object.code.len(), size);
    refused("no fixed version", shim(ROOT, 0).library());
}

#[test]
fn any_other_relocation_is_refused() {
    let object = shim(ROOT, 2);
    for i in 0..object.relocations.len() {
        type Relocation = (u64, u64, u64, i64);
        let changes: [fn(&mut Relocation); 3] = [|r| r.0 += 1, |r| r.0 = 1 << 63, |r| r.1 = 1];
        for change in changes {
            let mut other = object.clone();
            change(&mut other.relocations[i]);
            refused((i, other.relocations[i]), other.library());
        }
        let mut other = object.clone();
        other.relocations.remove(i);
        refused(("removed", i), other.library());
        let mut other = object.clone();
        other.relocations.push(object.relocations[i]);
        refused(("twice", i), other.library());
        if object.relocations[i].2 == PATH {
            let mut other = object.clone();
            other.relocations[i].3 += 1;
            refused(("another constant", i), other.library());
        } else {
            let mut other = object.clone();
            other.relocations[i].2 = PATH;
            refused(("another use", i), other.library());
        }
    }
}

#[test]
fn an_array_that_something_else_could_use_is_refused() {
    let object = shim(ROOT, 2);
    let case = |name: &str, change: fn(&mut Object)| {
        let mut other = object.clone();
        change(&mut other);
        refused(name, other.library());
    };
    case("another object", |o| o.symbols[0].1 = GLOBAL);
    case("a second symbol", |o| {
        o.symbols.push(("array", GLOBAL, ARRAY, 0));
    });
    case("a start in the array", |o| o.symbols[0].3 = 1);
    case("other calls", |o| o.symbols[2].0 = "strcmp");
    case("another loader", |o| o.symbols[3].0 = "puts");
    case("its own strcat", |o| o.symbols[2].2 = CODE);
    case("its own loader", |o| o.symbols[3].2 = CODE);
    case("a fixed address", |o| o.symbols[3].2 = 0xfff1);
    case("code that can change", |o| o.code_flags = 7);
    case("AArch64", |o| o.machine = 183);
    case("no addends", |o| o.table.0 = 9);
    case("relocations for the array", |o| o.table.1 = ARRAY.into());
    case("symbols of another section", |o| o.link = 5);
    for call in [STRCAT, DLOPEN] {
        let mut other = object.clone();
        let mut calls = other.relocations.iter_mut();
        calls.find(|r| r.2 == call).unwrap().3 = -5;
        refused(("not the start of a call", call), other.library());
    }
    case("fewer NULs", |o| {
        o.array.pop();
    });
    case("text at the end", |o| *o.array.last_mut().unwrap() = b'x');
    case("another library", |o| {
        let at = o.array.windows(6).position(|w| w == b"libssl").unwrap();
        o.array[at + 3] = b'z';
    });
}
