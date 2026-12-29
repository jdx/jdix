//! LLVM bitcode in static archives, written from the published description of
//! the format, with no compiler output.
use super::archive::{ROOT, member, object as macho, source};
use super::gnu_archive::{elf, gnu, refused};
use super::large::{object_with, relocated};
use super::{Paths, Report, Temp, binary, private, private_prefix};
use crate::tree;
use proptest::prelude::*;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    fn fixed(&mut self, width: usize, value: u64) {
        for bit in 0..width {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> bit & 1) as u8) << (self.len % 8);
            self.len += 1;
        }
    }

    fn variable(&mut self, width: usize, mut value: u64) {
        let more = 1 << (width - 1);
        while value >= more {
            self.fixed(width, value & (more - 1) | more);
            value >>= width - 1;
        }
        self.fixed(width, value);
    }

    fn align(&mut self) {
        self.fixed(self.len.next_multiple_of(32) - self.len, 0);
    }

    /// A block inside one whose codes have `outer` bits. Its own have four.
    fn block(&mut self, outer: usize, id: u64, fill: impl FnOnce(&mut Self)) {
        self.fixed(outer, 1);
        self.variable(8, id);
        self.variable(4, 4);
        self.align();
        let start = self.bytes.len();
        self.fixed(32, 0);
        fill(self);
        self.fixed(4, 0);
        self.align();
        let words = (self.bytes.len() - start - 4) as u32 / 4;
        self.bytes[start..start + 4].copy_from_slice(&words.to_le_bytes());
    }

    /// A record without a definition.
    fn record(&mut self, code: u64, values: &[u64]) {
        self.fixed(4, 3);
        self.variable(6, code);
        self.variable(6, values.len() as u64);
        for value in values {
            self.variable(6, *value);
        }
    }

    /// Define a record: its code and fields as (kind, width).
    fn define(&mut self, code: u64, fields: &[(u64, Option<u64>)]) {
        self.fixed(4, 2);
        self.variable(5, 1 + fields.len() as u64);
        self.fixed(1, 1);
        self.variable(8, code);
        for (kind, width) in fields {
            self.fixed(1, 0);
            self.fixed(3, *kind);
            if let Some(width) = width {
                self.variable(5, *width);
            }
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.variable(6, bytes.len() as u64);
        self.align();
        for byte in bytes {
            self.fixed(8, (*byte).into());
        }
        self.align();
    }

    /// The strings of debug information, with definition 4.
    fn strings(&mut self, strings: &[String]) {
        self.define(35, &[(2, Some(6)), (2, Some(6)), (5, None)]);
        let mut sizes = Self::default();
        for string in strings {
            sizes.variable(6, string.len() as u64);
        }
        sizes.align();
        self.fixed(4, 4);
        self.variable(6, strings.len() as u64);
        self.variable(6, sizes.bytes.len() as u64);
        self.bytes(&[&sizes.bytes, strings.concat().as_bytes()].concat());
    }
}

/// How a string is stored.
#[derive(Clone, Copy, Debug)]
enum As {
    /// Eight or seven bits a character.
    Fixed(u64),
    /// Seven bits a character, by a definition of the block itself.
    Own,
    /// In a record without a definition.
    Groups,
    /// In numbers of this many bytes, each on its own or as an array.
    Integers(usize),
    Array(usize),
}

#[derive(Clone, Debug, Default)]
struct Module {
    constants: Vec<(As, Vec<u8>)>,
    /// Constants of a function.
    local: Vec<(As, Vec<u8>)>,
    debug: Vec<String>,
    /// Debug information of a function.
    local_debug: Vec<String>,
    /// Records of the module: code and text.
    records: Vec<(u64, String)>,
    /// The name of the source file, and the bits of each character.
    source: Option<(u64, String)>,
    /// Records of symbols: whether each has a definition, its code and values.
    named: Vec<(bool, u64, Vec<u64>)>,
    /// The table of symbols, as numbers of 32 bits.
    symbols: Vec<u32>,
    names: String,
    /// Of the module's contents, and whether they are zeros of that width.
    hashes: Vec<Vec<u64>>,
    cleared: bool,
}

/// As LLVM writes it. The numbers take four to seven groups of bits.
const HASH: [u64; 5] = [0x6a10_ea68, 0x4d42, 0xffff_ffff, 0x004f_b4a2, 0x8000_0000];

impl Module {
    fn string(encoding: As, text: &str) -> Self {
        Self {
            constants: vec![(As::Fixed(7), b"x".to_vec()), (encoding, text.into())],
            ..Self::default()
        }
    }

    fn constants(bits: &mut Bits, constants: &[(As, Vec<u8>)]) {
        for (encoding, text) in constants {
            let number = |bytes: &[u8]| {
                let mut number = [0; 8];
                number[..bytes.len()].copy_from_slice(bytes);
                u64::from_le_bytes(number)
            };
            match *encoding {
                As::Fixed(width) => {
                    // Definition 4 has eight bits, and 5 has seven.
                    bits.fixed(4, 12 - width);
                    bits.variable(6, text.len() as u64);
                    for byte in text {
                        bits.fixed(width as usize, (*byte).into());
                    }
                }
                As::Own => {
                    bits.define(9, &[(3, None), (1, Some(7))]);
                    bits.fixed(4, 6);
                    bits.variable(6, text.len() as u64);
                    text.iter().for_each(|byte| bits.fixed(7, (*byte).into()));
                }
                As::Groups => {
                    let text: Vec<_> = text.iter().map(|byte| (*byte).into()).collect();
                    bits.record(9, &text);
                }
                As::Integers(size) => {
                    for part in text.chunks(size) {
                        bits.record(4, &[number(part) << 1]);
                    }
                }
                As::Array(size) => {
                    let parts: Vec<_> = text.chunks(size).map(number).collect();
                    bits.record(22, &parts);
                }
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        Self::file(&[self])
    }

    /// Clang puts two modules in a file to split what a link must see whole.
    fn file(modules: &[&Self]) -> Vec<u8> {
        let mut bits = Bits::default();
        bits.fixed(32, 0xdec0_4342);
        bits.block(2, 13, |bits| bits.record(1, &[76, 76, 86, 77]));
        for module in modules {
            module.block(&mut bits);
        }
        if !modules[0].symbols.is_empty() {
            let symbols = modules[0].symbols.iter();
            let symbols: Vec<_> = symbols.flat_map(|n| n.to_le_bytes()).collect();
            bits.block(2, 25, |bits| {
                bits.define(1, &[(5, None)]);
                bits.fixed(4, 4);
                bits.bytes(&symbols);
            });
        }
        bits.block(2, 23, |bits| {
            bits.define(1, &[(5, None)]);
            bits.fixed(4, 4);
            bits.bytes(modules[0].names.as_bytes());
        });
        bits.bytes
    }

    fn block(&self, bits: &mut Bits) {
        bits.block(2, 8, |bits| {
            bits.record(1, &[2]);
            bits.block(4, 0, |bits| {
                bits.record(1, &[11]);
                bits.define(8, &[(3, None), (1, Some(8))]);
                bits.define(9, &[(3, None), (1, Some(7))]);
            });
            for (code, text) in &self.records {
                let text: Vec<_> = text.bytes().map(u64::from).collect();
                bits.record(*code, &text);
            }
            if let Some((width, name)) = &self.source {
                bits.define(16, &[(3, None), (1, Some(*width))]);
                bits.fixed(4, 4);
                bits.variable(6, name.len() as u64);
                name.bytes()
                    .for_each(|byte| bits.fixed(*width as usize, byte.into()));
            }
            let mut definition = 4 + u64::from(self.source.is_some());
            for (defined, code, values) in &self.named {
                if *defined {
                    bits.define(*code, &vec![(1, Some(32)); values.len()]);
                    bits.fixed(4, definition);
                    values.iter().for_each(|value| bits.fixed(32, *value));
                    definition += 1;
                } else {
                    bits.record(*code, values);
                }
            }
            bits.block(4, 11, |bits| Self::constants(bits, &self.constants));
            bits.block(4, 15, |bits| bits.strings(&self.debug));
            bits.block(4, 12, |bits| {
                bits.block(4, 11, |bits| Self::constants(bits, &self.local));
                bits.block(4, 15, |bits| bits.strings(&self.local_debug));
            });
            for hash in &self.hashes {
                bits.record(17, hash);
                // Each of the last groups has five bits of a number.
                let groups = |value: &u64| (u64::BITS - value.leading_zeros()).div_ceil(5).max(1);
                let len = hash.iter().map(groups).sum::<u32>() as usize * 6;
                if self.cleared {
                    for bit in (bits.len - len..bits.len).filter(|bit| (bits.len - bit) % 6 != 1) {
                        bits.bytes[bit / 8] &= !(1 << (bit % 8));
                    }
                }
            }
        });
    }

    /// With a store path that a search for bytes finds.
    fn visible(mut self) -> Self {
        self.debug.push(format!("{ROOT}/include/a.h"));
        self
    }

    fn map(&self, new: &dyn Fn(&[u8]) -> Vec<u8>) -> Self {
        let mut module = self.clone();
        for (_, text) in module.constants.iter_mut().chain(&mut module.local) {
            *text = new(text);
        }
        for text in module.debug.iter_mut().chain(&mut module.local_debug) {
            *text = String::from_utf8(new(text.as_bytes())).unwrap();
        }
        let source = module.source.iter_mut().map(|(_, name)| name);
        for text in source.chain([&mut module.names]) {
            *text = String::from_utf8(new(text.as_bytes())).unwrap();
        }
        module
    }
}

/// Bitcode with one path that a search for bytes finds and one it doesn't.
pub(super) fn object() -> Vec<u8> {
    Module::string(As::Fixed(7), ROOT).visible().bytes()
}

/// `bitcode` as Clang writes it for macOS.
pub(super) fn wrap(bitcode: &[u8]) -> Vec<u8> {
    let header = [0x0b17_c0de, 0, 20, bitcode.len() as u32, u32::MAX];
    let mut bytes = header.map(u32::to_le_bytes).concat();
    bytes.extend_from_slice(bitcode);
    bytes.resize(bytes.len().next_multiple_of(16), 0);
    bytes
}

/// An archive as on macOS.
pub(super) fn bsd(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, b"__.SYMDEF SORTED", &[0; 8]);
    for (name, data) in members {
        member(&mut bytes, name.as_bytes(), data);
    }
    bytes
}

/// The bits of `bytes`, each with `width`.
fn bits_of(bytes: &[u8], width: usize) -> Vec<u8> {
    let bits = bytes
        .iter()
        .flat_map(|b| (0..width).map(move |i| b >> i & 1));
    bits.collect()
}

/// Whether `text` is at any bit of `bytes`, with `width` bits a character.
pub(super) fn holds(bytes: &[u8], text: &str, width: usize) -> bool {
    let text = bits_of(text.as_bytes(), width);
    memchr::memmem::find(&bits_of(bytes, 8), &text).is_some()
}

fn rewritten(prefix: &Path, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let paths = Paths::new(prefix, &[source()]).unwrap();
    let mut new = bytes.to_vec();
    let mut report = Report::default();
    let result = binary::rewrite(&mut new, &paths, &mut report);
    if result.is_err() {
        assert!(new == bytes, "a refused archive changed");
    }
    result?;
    assert_eq!(report.archives_changed, 1);
    Ok(new)
}

/// Relocate a file of `module`, and expect it with the new paths and no hash.
fn accepted_alone(module: &Module) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let mut expected = module.map(&|bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    });
    expected.cleared = true;
    let mut bytes = module.bytes();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes == expected.bytes(), "{module:?}");
}

fn refused_alone(case: &str, module: &Module) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let result = binary::rewrite(&mut module.bytes(), &paths, &mut Report::default());
    assert_eq!(
        result.map_err(|e| e.kind()),
        Err(ErrorKind::Unsupported),
        "{case}"
    );
}

/// Relocate archives of `module`, and expect it with the new paths.
fn accepted(module: &Module) {
    accepted_in(&private(), module);
}

fn accepted_in(prefix: &Temp, module: &Module) {
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let new = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    };
    let (old, expected) = (module.bytes(), module.map(&new).bytes());
    let code = elf(ROOT, b"code");
    let archive = |module: Vec<u8>, code: Vec<u8>| {
        // LLVM pads nothing, and a member can start at any even byte.
        let other = Module::string(As::Fixed(8), "none").bytes();
        gnu(&[("a.o", module), ("other.o", other), ("code.o", code)])
    };
    let changed = rewritten(prefix.path(), &archive(old, code.clone())).unwrap();
    assert!(changed == archive(expected, new(&code)), "{module:?}");
    for width in [7, 8] {
        assert!(!holds(&changed, &ROOT[11..], width));
    }
}

#[test]
fn bitcode_strings_relocate_at_every_bit() {
    let text = format!("'--prefix={ROOT}' '--libdir={ROOT}/lib:{ROOT}'");
    for encoding in [As::Fixed(7), As::Fixed(8)] {
        for before in 0..8 {
            let mut module = Module::string(encoding, &text);
            module.constants[0].1 = vec![b'x'; before];
            accepted(&module);
            accepted(&module.clone().visible());
            module.local = std::mem::take(&mut module.constants);
            accepted(&module);
        }
    }
    // The strings of debug information have nothing between them.
    let debug = [ROOT, "x", "", ROOT, "/include/b.h"].map(String::from);
    accepted(&Module {
        debug: debug.to_vec(),
        local_debug: debug.to_vec(),
        ..Module::default()
    });
}

#[test]
fn wrapped_bitcode_relocates_in_an_archive_of_macos() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let new = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    };
    let mut fills = std::collections::BTreeSet::new();
    for before in 0..32 {
        let mut module = Module::string(As::Fixed(7), ROOT).visible();
        module.constants[0].1 = vec![b'x'; before];
        let [old, expected] = [module.bytes(), module.map(&new).bytes()].map(|b| wrap(&b));
        fills.insert(old.len() - 20 - module.bytes().len());
        let none = wrap(&Module::string(As::Fixed(8), "none").bytes());
        let archive = |bitcode: &[u8], code: &[u8]| {
            bsd(&[("a.o", bitcode), ("none.o", &none), ("code.o", code)])
        };
        let changed = rewritten(prefix.path(), &archive(&old, &macho(ROOT))).unwrap();
        assert!(changed == archive(&expected, &new(&macho(ROOT))));

        // A file of its own as well, which loses its hash.
        module.hashes = vec![HASH.to_vec()];
        let mut expected = module.map(&new);
        expected.cleared = true;
        let mut bytes = wrap(&module.bytes());
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(bytes == wrap(&expected.bytes()));
    }
    assert_eq!(Vec::from_iter(fills), [0, 4, 8, 12]);
}

#[test]
fn a_path_split_after_its_first_folder_loses_its_hash() {
    let hash = &ROOT[11..43];
    let name = format!("store/{hash}-test-lib/include/x.h");
    let removed = name.replace(hash, &"e".repeat(32));
    let folder = "/nix".to_string();
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocate = |module: &Module| {
        let mut bytes = module.bytes();
        let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        result.map(|_| bytes).map_err(|error| error.kind())
    };
    // In the module's strings, those of a function, or both.
    for (debug, local) in [
        (vec![name.clone(), folder.clone(), name.clone()], vec![]),
        (vec![folder.clone()], vec!["x".into(), name.clone()]),
        (vec![], vec![folder.clone(), name.clone()]),
    ] {
        let mut module = Module {
            debug,
            local_debug: local,
            hashes: vec![HASH.to_vec()],
            ..Module::default()
        }
        .visible();
        let mut expected = module.map(&|text| match text == name.as_bytes() {
            true => removed.clone().into_bytes(),
            false => {
                let mut text = text.to_vec();
                paths.rewrite(&mut text).unwrap();
                text
            }
        });
        expected.cleared = true;
        assert!(relocate(&module) == Ok(expected.bytes()));

        // The same in both kinds of archive.
        module.hashes.clear();
        expected.hashes.clear();
        let old = gnu(&[("a.o", module.bytes())]);
        let new = rewritten(prefix.path(), &old).unwrap();
        assert!(new == gnu(&[("a.o", expected.bytes())]));
        let old = bsd(&[("a.o", &wrap(&module.bytes()))]);
        let new = rewritten(prefix.path(), &old).unwrap();
        assert!(new == bsd(&[("a.o", &wrap(&expected.bytes()))]));
    }

    let debug = |strings: &[&str]| Module {
        debug: strings.iter().map(|text| text.to_string()).collect(),
        ..Module::default()
    };
    let other = format!("store/{}-other/x.h", &OTHER[11..43]);
    let cut = |len: usize| debug(&["/nix", &name[..len]]);
    let constant = |encoding| Module {
        constants: vec![(encoding, name.clone().into_bytes())],
        ..debug(&["/nix"])
    };
    for (case, module) in [
        ("a constant", constant(As::Fixed(8))),
        ("a constant in 7 bits", constant(As::Fixed(7))),
        ("a constant of one byte each", constant(As::Array(1))),
        ("no folder", debug(&[&name])),
        ("another folder", debug(&["/nix/", "/nixos", &name])),
        ("not at the start", debug(&["/nix", &format!("./{name}")])),
        ("twice", debug(&["/nix", &format!("{name}:{name}")])),
        (
            "only the folder of a function",
            Module {
                local_debug: vec![folder.clone()],
                ..debug(&[&name])
            },
        ),
    ] {
        refused_alone(case, &module.visible());
    }
    // The last string of its block, cut in the hash or before the dash.
    for len in [14, 20, 37, 38] {
        let mut module = cut(len).visible();
        module.debug.rotate_right(1);
        refused_alone(&format!("cut to {len}"), &module);
    }
    // The hash of a path that isn't visible whole is removed as well.
    let new = relocate(&debug(&["/nix", &other]).visible()).unwrap();
    assert!(!holds(&new, &OTHER[11..43], 8));
    assert!(holds(
        &new,
        &format!("store/{}-other/x.h", "e".repeat(32)),
        8
    ));
    // Without the folder or a visible path, nothing in it is known as one.
    let module = debug(&[&other]).visible();
    let new = relocate(&module).unwrap();
    assert!(holds(&new, &other, 8));
    let module = debug(&["/nix", &name]);
    assert!(relocate(&module) == Ok(module.bytes()));
}

#[test]
fn no_member_keeps_a_part_of_a_path_that_another_one_shows() {
    let prefix = private();
    let both = |a: &Module, b: &Module| {
        [
            gnu(&[("a.o", a.bytes()), ("b.o", b.bytes())]),
            gnu(&[("b.o", b.bytes()), ("a.o", a.bytes())]),
            bsd(&[("a.o", &wrap(&a.bytes())), ("b.o", &wrap(&b.bytes()))]),
        ]
    };
    let visible = Module::default().visible();
    let hidden = Module::string(As::Fixed(7), ROOT);
    let numbers = [
        As::Integers(8),
        As::Integers(4),
        As::Array(1),
        As::Array(2),
        As::Array(4),
        As::Array(8),
    ];
    for encoding in numbers {
        for text in [ROOT, &ROOT[11..], &ROOT[16..32]] {
            let part = Module::string(encoding, text);
            for (i, bytes) in both(&visible, &part).into_iter().enumerate() {
                refused(format!("{encoding:?} {text} {i}"), bytes);
            }
            // The hash is only visible in code, or only in 7 bits.
            refused(
                "code",
                gnu(&[("a.o", elf(ROOT, b"")), ("b.o", part.bytes())]),
            );
            let mut other = hidden.clone();
            other.debug = vec![format!("{OTHER}/x.h")];
            refused("7 bits", both(&other, &part)[0].clone());
        }
        // Not a part of any path that is visible. The scan reads single bytes.
        let other = Module::string(encoding, &OTHER[11..]);
        for bytes in both(&visible, &other) {
            rewritten(prefix.path(), &bytes).unwrap();
        }
    }

    // Fewer than eight characters of a hash occur by chance, as in the tables
    // of PostgreSQL, but not in many places.
    let hash = &OTHER[11..43];
    let mut shown = visible.clone();
    shown.debug.push(format!("{OTHER}/x.h"));
    let parts = |encoding, parts: &[&str]| Module {
        constants: Vec::from_iter(
            parts
                .iter()
                .map(|text| (encoding, text.as_bytes().to_vec())),
        ),
        ..Module::default()
    };
    let four = As::Integers(4);
    for (case, module, accepted) in [
        ("4 in a table", parts(As::Array(1), &[&hash[..4]]), true),
        ("7 in a table", parts(As::Array(1), &[&hash[9..16]]), true),
        (
            "the same again",
            parts(four, &[&hash[..4], &hash[..4]]),
            true,
        ),
        ("8 in a table", parts(As::Array(1), &[&hash[9..17]]), false),
        (
            "in two numbers",
            parts(four, &[&hash[1..5], &hash[21..25]]),
            true,
        ),
        (
            "in three numbers",
            parts(four, &[&hash[1..5], &hash[21..25], &hash[9..13]]),
            false,
        ),
        (
            "8 in one number",
            parts(As::Integers(8), &[&hash[5..13]]),
            false,
        ),
        ("7 in text", parts(As::Fixed(8), &[&hash[9..16]]), true),
        ("8 in text", parts(As::Fixed(8), &[&hash[9..17]]), false),
        ("8 in 7 bits", parts(As::Fixed(7), &[&hash[9..17]]), false),
    ] {
        for (i, bytes) in both(&shown, &module).into_iter().enumerate() {
            let result = rewritten(prefix.path(), &bytes);
            assert_eq!(result.is_ok(), accepted, "{case} {i}");
        }
    }

    // A whole path in numbers, wherever they start in it and in both orders of
    // their bytes. LLVM keeps constants once each, so not in the order of the
    // text.
    let text = format!("{OTHER}/share/x.h");
    for size in [4, 8] {
        for start in 0..size {
            for reversed in [false, true] {
                let mut numbers: Vec<Vec<u8>> = text.as_bytes()[start..]
                    .chunks_exact(size)
                    .map(|bytes| match reversed {
                        true => bytes.iter().rev().copied().collect(),
                        false => bytes.to_vec(),
                    })
                    .collect();
                let array = |size| Module {
                    constants: vec![(As::Array(size), numbers.concat())],
                    ..Module::default()
                };
                refused(
                    format!("array of {size} from {start}, {reversed}"),
                    both(&shown, &array(size))[0].clone(),
                );
                numbers.sort();
                let single = Module {
                    constants: Vec::from_iter(
                        numbers.iter().map(|n| (As::Integers(size), n.clone())),
                    ),
                    ..Module::default()
                };
                refused(
                    format!("numbers of {size} from {start}, {reversed}"),
                    both(&shown, &single)[0].clone(),
                );
            }
        }
    }
    let swapped: Vec<u8> = text
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|[a, b]| [*b, *a])
        .collect();
    for (size, bytes) in [
        (1, text.clone().into_bytes()),
        (2, text.clone().into_bytes()),
        (2, swapped),
    ] {
        let module = Module {
            constants: vec![(As::Array(size), bytes)],
            ..Module::default()
        };
        refused(format!("array of {size}"), both(&shown, &module)[0].clone());
    }

    // The name of a split path, in a member without a whole one.
    let split = |name: &str| Module {
        debug: vec!["/nix".into(), name.into()],
        ..Module::default()
    };
    let removed = split(&ROOT[5..].replace(&ROOT[11..43], &"e".repeat(32)));
    let old = gnu(&[("a.o", visible.bytes()), ("b.o", split(&ROOT[5..]).bytes())]);
    let new = rewritten(prefix.path(), &old).unwrap();
    let shown = visible.map(&|bytes| {
        let mut bytes = bytes.to_vec();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    });
    assert!(new == gnu(&[("a.o", shown.bytes()), ("b.o", removed.bytes())]));

    // What nobody can read whole can't be searched.
    let mut unknown = Module::default().bytes();
    unknown.extend_from_slice(&[0xff; 4]);
    refused(
        "unknown",
        gnu(&[("a.o", visible.bytes()), ("b.o", unknown)]),
    );
}

#[test]
fn any_other_wrapper_is_refused_with_a_path() {
    let bitcode = object();
    let good = wrap(&bitcode);
    let word = |at: usize, value: u32| {
        let mut bytes = good.clone();
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        bytes
    };
    let size = bitcode.len() as u32;
    let mut long = good.clone();
    long.extend_from_slice(&[0; 16]);
    // Room for a tail that isn't zeros.
    let padded = (0..4)
        .map(|n| [&bitcode[..], &vec![0; n * 4]].concat())
        .find(|bytes| wrap(bytes).len() > 20 + bytes.len())
        .unwrap();
    let mut tail = wrap(&padded);
    *tail.last_mut().unwrap() = 1;
    let mut inner = good.clone();
    inner[20] = b'X';
    let cases = [
        ("version", word(4, 1)),
        ("offset", word(8, 24)),
        ("offset before the header's end", word(8, 0)),
        ("size too small", word(12, size - 16)),
        ("size one word short", word(12, size - 4)),
        ("size past the end", word(12, size + 16)),
        ("largest size", word(12, u32::MAX)),
        ("no size", word(12, 0)),
        ("processor type", word(16, 0x0100_000c)),
        ("longer tail", long),
        ("tail", tail),
        ("no bitcode", inner),
        ("two wrappers", wrap(&good)),
        ("cut", good[..good.len() - 4].to_vec()),
    ];
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocate = |bytes: &[u8]| {
        let mut new = bytes.to_vec();
        let result = binary::rewrite(&mut new, &paths, &mut Report::default());
        result.map(|_| new).map_err(|error| error.kind())
    };
    assert!(relocate(&good).is_ok());
    for (case, bytes) in cases {
        assert_eq!(relocate(&bytes), Err(ErrorKind::Unsupported), "{case}");
        refused(case, bsd(&[("a.o", &bytes)]));
    }

    // Without a path, nothing in it matters.
    let none = Module::string(As::Fixed(8), "none").bytes();
    let mut other = wrap(&none);
    other[4] = 1;
    for bytes in [wrap(&none), other, good[..8].to_vec()] {
        assert_eq!(relocate(&bytes), Ok(bytes.clone()));
    }

    // Each kind of archive has its own form, and none has a hash.
    refused("bitcode without a wrapper", bsd(&[("a.o", &bitcode)]));
    refused("a wrapper in a GNU archive", gnu(&[("a.o", good.clone())]));
    let module = Module {
        hashes: vec![HASH.to_vec()],
        ..Module::default()
    };
    let hash = wrap(&module.visible().bytes());
    refused("a hash", bsd(&[("a.o", &hash)]));
}

#[test]
fn a_bitcode_file_relocates_and_loses_its_hash() {
    for before in 0..8 {
        let mut module = Module::string(As::Fixed(7), &format!("{ROOT}/lib:{ROOT}")).visible();
        module.constants[0].1 = vec![b'x'; before];
        module.local_debug = vec![ROOT.into(), "x".into()];
        accepted_alone(&module);
        module.hashes = vec![HASH.to_vec()];
        accepted_alone(&module);
        module.hashes = vec![vec![0; 5]];
        accepted_alone(&module);
    }
}

#[test]
fn a_bitcode_file_with_two_modules_relocates() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let new = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    };
    let first = Module::string(As::Fixed(7), ROOT).visible();
    let mut second = Module::string(As::Own, ROOT).visible();
    second.hashes = vec![HASH.to_vec()];
    let mut cleared = second.map(&new);
    cleared.cleared = true;
    let mut bytes = Module::file(&[&first, &second]);
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes == Module::file(&[&first.map(&new), &cleared]));

    // With a hash each, or one inside the other, it is refused.
    let mut inside = Bits::default();
    inside.fixed(32, 0xdec0_4342);
    inside.block(2, 8, |bits| {
        bits.block(4, 15, |bits| bits.strings(&[ROOT.into()]));
        bits.block(4, 8, |bits| bits.record(17, &HASH));
    });
    for mut bytes in [Module::file(&[&second, &second]), inside.bytes] {
        let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        assert_eq!(result.map_err(|e| e.kind()), Err(ErrorKind::Unsupported));
    }
}

#[test]
fn a_text_that_starts_like_bitcode_is_text() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let mut expected = ROOT.as_bytes().to_vec();
    paths.rewrite(&mut expected).unwrap();
    for start in [b"BC\xc0\xde", b"\xde\xc0\x17\x0b"] {
        let text = |root: &[u8]| [start, &b" = GBK\nprefix="[..], root, b"/lib\n"].concat();
        let mut bytes = text(ROOT.as_bytes());
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(bytes == text(&expected));
    }
}

#[test]
fn a_bitcode_file_without_a_visible_path_keeps_its_hash() {
    let module = |text: &str| Module {
        hashes: vec![HASH.to_vec()],
        ..Module::string(As::Fixed(7), text)
    };
    // The second one is hidden, which isn't noticed.
    for text in [
        "none",
        ROOT,
        "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-x/a.h",
    ] {
        let mut module = module(text);
        module.debug = vec![format!("/nix/store/{}-x/b.h", "e".repeat(32))];
        let prefix = private();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        let mut bytes = module.bytes();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(bytes == module.bytes());
    }
}

#[test]
fn a_bitcode_file_with_an_unclear_hash_is_refused() {
    let hash = HASH.to_vec();
    let long = [&hash[..4], &[1 << 32]].concat();
    for hashes in [
        vec![hash.clone(), hash.clone()],
        vec![hash[..4].to_vec()],
        vec![[&hash[..], &[1]].concat()],
        vec![vec![]],
        vec![long],
    ] {
        let case = format!("{hashes:?}");
        let module = Module {
            hashes,
            ..Module::default()
        };
        refused_alone(&case, &module.visible());
    }
    let module = Module {
        hashes: vec![hash],
        ..Module::default()
    }
    .visible();
    refused("a hash in an archive", gnu(&[("a.o", module.bytes())]));

    // Its numbers with a definition, as bytes, or of the modules of an index.
    let file = |fill: &dyn Fn(&mut Bits)| {
        let mut bits = Bits::default();
        bits.fixed(32, 0xdec0_4342);
        bits.block(2, 8, |bits| {
            bits.block(4, 15, |bits| bits.strings(&[format!("{ROOT}/a")]));
            fill(bits);
        });
        bits.bytes
    };
    let numbers = |bits: &mut Bits| {
        bits.define(17, &[(3, None), (1, Some(32))]);
        bits.fixed(4, 4);
        bits.variable(6, 5);
        HASH.iter().for_each(|number| bits.fixed(32, *number));
    };
    let raw = |bits: &mut Bits| {
        bits.define(17, &[(5, None)]);
        bits.fixed(4, 4);
        bits.bytes(&[7; 20]);
    };
    let names = |bits: &mut Bits| bits.block(4, 19, |bits| bits.record(2, &HASH));
    let check = |case: &str, bytes: Vec<u8>, works: bool| {
        let prefix = private();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        let result = binary::rewrite(&mut bytes.clone(), &paths, &mut Report::default());
        assert_eq!(result.is_ok(), works, "{case}");
    };
    check("no hash", file(&|_| ()), true);
    check("numbers with a definition", file(&numbers), false);
    check("bytes", file(&raw), false);
    check("an index", file(&names), false);
}

#[test]
fn a_bitcode_file_too_large_to_read_whole_is_refused() {
    let bytes = Module::default().visible().bytes();
    let dir = private();
    let trees = object_with(dir.path(), "lib/bitcode/a.bc", &bytes);
    let prefix = private();
    relocated(tree::INPUT_LIMIT, &trees, prefix.path()).unwrap();
    assert!(relocated(bytes.len() as u64 - 1, &trees, prefix.path()).is_err());
}

#[test]
fn bitcode_names_a_path_outside_the_closure_like_other_files() {
    let gone = "/nix/store/11111111111111111111111111111111-gone/lib";
    let module = Module::string(As::Fixed(7), gone).visible();
    let prefix = private();
    let new = rewritten(prefix.path(), &gnu(&[("a.o", module.bytes())])).unwrap();
    for width in [7, 8] {
        assert!(!holds(&new, &gone[..43], width));
    }
}

const TARGET: &str = "wasm32-unknown-emscripten";

/// A module compiled from a source file in the store. LLVM repeats its name
/// after that of the target.
fn compiled(width: u64) -> Module {
    let name = format!("{ROOT}/lib/_exit.c");
    Module {
        records: vec![(2, TARGET.into())],
        names: format!("_exit_Exit22.1.8{TARGET}{name}"),
        source: Some((width, name)),
        ..Module::default()
    }
}

#[test]
fn bitcode_relocates_the_name_of_the_source_file() {
    for width in [7, 8] {
        accepted(&compiled(width));
        accepted(&compiled(width).visible());
    }
    // Two modules in a file have one table.
    let prefix = private();
    let bitcode = Module::file(&[&compiled(8), &compiled(7)]);
    let new = rewritten(prefix.path(), &gnu(&[("a.o", bitcode)])).unwrap();
    for width in [7, 8] {
        assert!(!holds(&new, &ROOT[..43], width));
    }
}

/// Where the name of the source file is in the table of [compiled], as the place
/// and length that symbols refer to text with.
fn source_in_table(module: &Module) -> [u64; 2] {
    let len = module.source.as_ref().unwrap().1.len();
    [module.names.len() - len, len].map(|n| n as u64)
}

/// Ranges that share text with the name at `[start, len]`: all of it, more, a part
/// inside, and one byte at each end.
fn shared([start, len]: [u64; 2]) -> [[u64; 2]; 5] {
    [
        [start, len],
        [0, start + len],
        [start + 20, 4],
        [start - 3, 4],
        [start + len - 1, 1],
    ]
}

#[test]
fn bitcode_refuses_a_symbol_named_like_a_part_of_the_source_file() {
    // Where the name of the symbol and that of its partition are.
    for (code, partition) in [
        (7, Some(16)),
        (8, Some(19)),
        (9, Some(10)),
        (12, None),
        (14, Some(11)),
        (18, Some(8)),
    ] {
        for (defined, at) in [false, true]
            .into_iter()
            .flat_map(|defined| [(defined, Some(0)), (defined, partition)])
        {
            let Some(at) = at else { continue };
            let module = |[start, len]: [u64; 2]| {
                let mut values = vec![0; 21];
                values[at] = start;
                values[at + 1] = len;
                let mut module = compiled(8);
                module.named = vec![(defined, 8, vec![0, 5]), (defined, code, values)];
                module
            };
            let source = source_in_table(&compiled(8));
            accepted(&module([5, 5]));
            accepted(&module([source[0] - 3, 3]));
            accepted(&module([source[0] + 5, 0]));
            for range in shared(source) {
                let case = format!("record {code}, value {at}, {range:?}");
                refused(&case, gnu(&[("a.o", module(range).bytes())]));
            }
            refused(
                "too far",
                gnu(&[("a.o", module([1, u64::from(u32::MAX)]).bytes())]),
            );
        }
    }
    // The second of two modules has it.
    let mut second = compiled(7);
    let source = source_in_table(&second);
    second.named = vec![(false, 8, source.to_vec())];
    let both = Module::file(&[&compiled(8), &second]);
    refused("another module", gnu(&[("a.o", both)]));
    // Without a path in the name of a source file, nothing there changes.
    let mut module = compiled(8);
    let source = source_in_table(&module);
    module.source = Some((8, "a.c".into()));
    module.names = module.names.replace(ROOT, &"x".repeat(ROOT.len()));
    module.named = vec![(false, 8, source.to_vec())];
    accepted(&module.visible());
}

/// The table of symbols: a header of 19 numbers, then a group, a symbol, what
/// few symbols have, and a library.
fn symbols([start, len]: [u64; 2]) -> Vec<u32> {
    let [start, len] = [start, len].map(|n| n as u32);
    let target = TARGET.len() as u32;
    let mut table = vec![3, 10, 6, 76, 1, 88, 1, 100, 1, 124, 1];
    table.extend([start - target, target, start, len, 0, 0, 148, 1]);
    table.extend([0, 1, 0]); // The module.
    table.extend([0, 5, 0]);
    table.extend([0, 5, 5, 5, 0, 9217]);
    table.extend([0, 0, 0, 0, 0, 5]);
    table.extend([5, 5]);
    table
}

#[test]
fn bitcode_refuses_a_table_of_symbols_that_shares_the_source_files_name() {
    let source = source_in_table(&compiled(8));
    let module = |change: &dyn Fn(&mut Vec<u32>)| {
        let mut module = compiled(8);
        module.symbols = symbols(source);
        change(&mut module.symbols);
        module
    };
    accepted(&module(&|_| ()));
    let refused = |case: &str, change: &dyn Fn(&mut Vec<u32>)| {
        refused(case, gnu(&[("a.o", module(change).bytes())]));
    };
    // The producer, options for the linker, and all texts in the lists.
    for at in [1, 15, 22, 25, 27, 33, 35, 37] {
        for range in shared(source) {
            refused(&format!("number {at}, {range:?}"), &|table| {
                table[at..at + 2].copy_from_slice(&range.map(|n| n as u32));
            });
        }
    }
    refused("another place of the source file", &|table| table[13] += 1);
    refused("another length of the source file", &|table| table[14] -= 1);
    refused("another target", &|table| table[12] -= 1);
    refused("another header", &|table| table[3] += 4);
    refused("a short header", &|table| table.truncate(15));
    refused("a list after the end", &|table| table[8] = 9);
    refused("a list without an end", &|table| table[8] = u32::MAX);
}

#[test]
fn bitcode_refuses_a_long_name_of_the_target() {
    let module = |len: usize| {
        let mut module = compiled(8);
        let target = "t".repeat(len);
        module.names = module.names.replace(TARGET, &target);
        module.records = vec![(2, target)];
        module
    };
    accepted(&module(256));
    refused("257 characters", gnu(&[("a.o", module(257).bytes())]));
    // It only counts for the name of a source file with a store path.
    let mut module = module(5000);
    module.source = Some((8, "a.c".into()));
    module.names.clear();
    accepted(&module.visible());
}

#[test]
fn bitcode_refuses_the_name_of_a_source_file_it_cannot_place() {
    let refused = |case: &str, change: &dyn Fn(&mut Module)| {
        let mut module = compiled(8);
        change(&mut module);
        refused(case, gnu(&[("a.o", module.bytes())]));
    };
    refused("only in the table", &|module| module.source = None);
    refused("another name in the module", &|module| {
        module.source = Some((8, "../lib/_exit.c".into()));
    });
    refused("another name in the table", &|module| {
        module.names = module.names.replace("_exit.c", "_exit.d");
    });
    refused("after another target", &|module| {
        module.names = module.names.replace("wasm32", "wasm64");
    });
    refused("no target", &|module| module.records.clear());
    refused("twice in the table", &|module| {
        module.names = module.names.repeat(2);
    });
    refused("also in a symbol", &|module| {
        module.names.insert_str(0, ROOT);
    });
    refused("in a record without a definition", &|module| {
        let (_, name) = module.source.take().unwrap();
        module.records.push((16, name));
    });
    // Each one is looked for in the whole table.
    let module = compiled(8);
    let many = |count| gnu(&[("a.o", Module::file(&vec![&module; count]))]);
    rewritten(private().path(), &many(8)).unwrap();
    super::gnu_archive::refused("nine modules", many(9));
    // Also if each has a table of its own. Only the first has the file's header.
    let bytes = module.bytes();
    let apart = |count| {
        let bytes = [&bytes[..4], &bytes[4..].repeat(count)].concat();
        gnu(&[("a.o", bytes)])
    };
    rewritten(private().path(), &apart(8)).unwrap();
    super::gnu_archive::refused("nine tables", apart(9));
    // An index in another file could have identifiers made from the name.
    refused_alone("a file of its own", &compiled(8));
}

#[test]
fn bitcode_refuses_a_path_in_any_other_place() {
    let refused = |case: &str, module: &Module| {
        refused(case, gnu(&[("a.o", module.clone().visible().bytes())]));
    };
    let hash = &ROOT[11..43];
    let part = "829wdfzh7bhnay6g998pwq915dkfdlgb";
    let other = format!("/nix/store/{part}-x");
    for (encoding, text) in [
        (As::Groups, ROOT),
        // Without the directory, no search finds these.
        (As::Fixed(7), hash),
        (As::Fixed(8), hash),
        (As::Groups, hash),
    ] {
        let case = format!("{encoding:?} {text}");
        refused(&case, &Module::string(encoding, text));
    }
    // Parts that the compiler copied.
    for size in [4, 8] {
        for start in 0..8 {
            for encoding in [As::Integers(size), As::Array(size), As::Array(1)] {
                let mut module = Module::string(As::Fixed(7), &other);
                module
                    .constants
                    .push((encoding, part[start..start + 12].into()));
                refused(&format!("{encoding:?} from {start}"), &module);
                module.local.push(module.constants.pop().unwrap());
                refused(&format!("local {encoding:?} from {start}"), &module);
            }
        }
    }
    // The triple, the assembly, a section and the name of the source.
    for code in [2, 4, 5, 16] {
        let mut module = Module::default();
        module.records.push((code, ROOT.into()));
        refused(&format!("record {code}"), &module);
    }
    let mut module = Module::default();
    module.records.push((17, "hash".into()));
    refused("a hash of the module", &module);
    let module = Module {
        names: format!("main{ROOT}"),
        ..Module::default()
    };
    refused("a symbol's name", &module);
}

#[test]
fn bitcode_refuses_what_it_cannot_read() {
    let good = Module::string(As::Fixed(7), ROOT).visible().bytes();
    let refused = |case: &str, bytes: Vec<u8>| refused(case, gnu(&[("a.o", bytes)]));
    let accepted = (4..good.len()).step_by(4).filter(|len| {
        // The visible path of the other member counts.
        let bytes = gnu(&[("a.o", good[..*len].to_vec()), ("b.o", elf(ROOT, b""))]);
        rewritten(private().path(), &bytes).is_ok()
    });
    // Nothing, only the block that names the compiler, or no names of symbols.
    let first = 4 + 8 + 4 * u32::from_le_bytes(good[8..12].try_into().unwrap()) as usize;
    assert_eq!(Vec::from_iter(accepted), [4, first, good.len() - 16]);
    refused("more", [&good[..], &[0; 4]].concat());
    // The wrapper that names where the bitcode is.
    let size = good.len() as u32;
    let wrapper = [0x0b17_c0de, 0, 20, size, 7].map(u32::to_le_bytes).concat();
    refused("wrapped", [&wrapper[..], &good].concat());

    // Definitions that say more than their bits can hold.
    let block = |fill: &dyn Fn(&mut Bits)| {
        let mut bits = Bits::default();
        bits.fixed(32, 0xdec0_4342);
        bits.block(2, 8, |bits| {
            bits.block(4, 15, |bits| bits.strings(&[format!("{ROOT}/a")]));
            fill(bits);
        });
        bits.bytes
    };
    let huge = u64::from(u32::MAX);
    refused(
        "elements without bits",
        block(&|bits| {
            bits.define(9, &[(3, None), (1, Some(0))]);
            bits.fixed(4, 4);
            bits.variable(6, huge);
        }),
    );
    refused(
        "a long array",
        block(&|bits| {
            bits.define(9, &[(3, None), (1, Some(7))]);
            bits.fixed(4, 4);
            bits.variable(6, u64::MAX);
        }),
    );
    refused(
        "long bytes",
        block(&|bits| {
            bits.define(9, &[(5, None)]);
            bits.fixed(4, 4);
            bits.variable(6, u64::MAX);
        }),
    );
    refused(
        "many values",
        block(&|bits| {
            bits.fixed(4, 3);
            bits.variable(6, 1);
            bits.variable(6, u64::MAX);
        }),
    );
    refused(
        "many fields",
        block(&|bits| bits.define(9, &[(4, None); 64])),
    );
    refused(
        "a wide field",
        block(&|bits| bits.define(9, &[(1, Some(65))])),
    );
    refused(
        "a narrow field",
        block(&|bits| bits.define(9, &[(2, Some(1))])),
    );
    refused(
        "an unknown field",
        block(&|bits| bits.define(9, &[(6, None)])),
    );
    refused("no definition", block(&|bits| bits.fixed(4, 9)));
    refused(
        "many definitions",
        block(&|bits| {
            bits.block(4, 0, |bits| {
                bits.record(1, &[15]);
                (0..257).for_each(|_| bits.define(9, &[(4, None)]));
            });
        }),
    );
    refused(
        "many definitions in a block",
        block(&|bits| (0..257).for_each(|_| bits.define(9, &[(4, None)]))),
    );
    refused(
        "definitions for many kinds of blocks",
        block(&|bits| {
            bits.block(4, 0, |bits| {
                for kind in 0..258 {
                    bits.record(1, &[1000 + kind]);
                    bits.define(9, &[(4, None)]);
                }
            });
        }),
    );
    refused(
        "a definition for no block",
        block(&|bits| {
            bits.block(4, 0, |bits| bits.define(9, &[(4, None)]));
        }),
    );
    refused(
        "deep",
        block(&|bits| {
            fn nest(bits: &mut Bits, depth: usize) {
                if depth != 0 {
                    bits.block(4, 12, |bits| nest(bits, depth - 1));
                }
            }
            nest(bits, 40);
        }),
    );
}

#[test]
fn bitcode_takes_a_prefix_as_long_as_other_files_do() {
    let longest = crate::paths::MAX_PREFIX_LEN;
    for len in [20, 40, 41, longest] {
        accepted_in(
            &private_prefix(len),
            &Module::string(As::Fixed(7), ROOT).visible(),
        );
    }
}

#[test]
fn bitcode_with_seven_bits_needs_an_ascii_prefix() {
    let parent = private();
    let prefix = parent.path().join("ö");
    std::fs::create_dir(&prefix).unwrap();
    std::fs::set_permissions(&prefix, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (width, works) in [(7, false), (8, true)] {
        let module = Module::string(As::Fixed(width), ROOT).visible();
        let dir = private();
        let bytes = gnu(&[("a.o", module.bytes())]);
        let trees = object_with(dir.path(), "lib/libpgcommon.a", &bytes);
        match relocated(tree::INPUT_LIMIT, &trees, &prefix) {
            Ok(_) => assert!(works),
            Err(error) => {
                assert!(!works);
                assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
                let error = error.to_string();
                assert!(error.contains("lib/libpgcommon.a: "), "{error}");
                assert!(error.contains("outside ASCII"), "{error}");
            }
        }
    }
}

#[test]
fn an_archive_with_bitcode_too_large_to_read_whole_is_refused() {
    let bytes = gnu(&[("a.o", Module::default().visible().bytes())]);
    let dir = private();
    let trees = object_with(dir.path(), "lib/liba.a", &bytes);
    let prefix = private();
    relocated(tree::INPUT_LIMIT, &trees, prefix.path()).unwrap();
    let streamed = relocated(bytes.len() as u64 - 1, &trees, prefix.path());
    assert_eq!(streamed.unwrap_err().kind(), ErrorKind::Unsupported);
}

/// A path outside the closure, whose hash has no piece twice.
const OTHER: &str = "/nix/store/829wdfzh7bhnay6g998pwq915dkfdlgb-other/lib";

/// Whether `bytes` have `path` up to the dash after its hash, and whether they
/// have any eight characters of that hash, at any bit.
fn whole_and_piece(bytes: &[u8], path: &str) -> (bool, bool) {
    let bits = bits_of(bytes, 8);
    let has = |text: &[u8]| {
        let mut widths = [7, 8].iter();
        widths.any(|width| memchr::memmem::find(&bits, &bits_of(text, *width)).is_some())
    };
    let mut pieces = path.as_bytes()[11..43].windows(8);
    (has(&path.as_bytes()[..44]), pieces.any(has))
}

/// The documented limit: where the damage hit every whole path with a hash, a
/// piece of that hash isn't noticed.
fn never_kept(old: &[u8], new: &[u8]) -> Result<(), TestCaseError> {
    for path in [ROOT, OTHER] {
        let (whole, _) = whole_and_piece(old, path);
        let (_, piece) = whole_and_piece(new, path);
        prop_assert!(!(whole && piece), "a piece of {path}");
    }
    Ok(())
}

proptest! {
    #[test]
    fn damaged_bitcode_never_keeps_a_path(
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
        cut in prop::option::weighted(0.2, any::<prop::sample::Index>()),
        alone: bool,
        wrapped: bool,
        split: bool,
    ) {
        let mut module = Module::string(As::Fixed(7), &format!("{ROOT}:{OTHER}")).visible();
        module.debug.push(OTHER.into());
        if split {
            module.debug.push("/nix".into());
            module.debug.push(ROOT[5..].into());
        }
        module.local = module.constants.clone();
        module.local_debug = module.debug.clone();
        module.hashes = Vec::from_iter(alone.then(|| HASH.to_vec()));
        let mut bytes = module.bytes();
        if wrapped {
            bytes = wrap(&bytes);
        }
        for (at, bit) in edits {
            let at = at.index(bytes.len());
            bytes[at] ^= 1 << (bit % 8);
        }
        if let Some(cut) = cut {
            bytes.truncate(cut.index(bytes.len()));
        }
        if alone {
            let prefix = private();
            let paths = Paths::new(prefix.path(), &[source()]).unwrap();
            let mut new = bytes.clone();
            let mut report = Report::default();
            if binary::rewrite(&mut new, &paths, &mut report).is_ok() && new != bytes {
                never_kept(&bytes, &new)?;
            }
            return Ok(());
        }
        // Another member keeps a path that a search for bytes finds.
        let archive = match wrapped {
            true => bsd(&[("a.o", &bytes), ("b.o", &macho(ROOT))]),
            false => gnu(&[("a.o", bytes.clone()), ("b.o", elf(ROOT, b""))]),
        };
        if let Ok(new) = rewritten(private().path(), &archive) {
            prop_assert_eq!(new.len(), archive.len());
            for width in [7, 8] {
                prop_assert!(!holds(&new, ROOT, width));
            }
            let at = memchr::memmem::find(&archive, &bytes).unwrap();
            let member = &new[at..at + bytes.len()];
            never_kept(&archive, member)?;
        }
    }
}
