//! Static archives of arm64 Mach-O objects with debug information. The objects
//! are written here, with only what relocation reads.
use super::archive::{ROOT, member, rejected, source};
use super::{Paths, Report, binary, fs, private, relocate_trees};

pub(super) const DEBUG: u32 = 0x0200_0000;
const LITERALS: u32 = 2;
/// ARM64_RELOC_UNSIGNED of eight bytes, for the first symbol.
pub(super) const ADDRESS: u32 = 1 << 27 | 3 << 25;

pub(super) struct Section {
    pub(super) segment: &'static str,
    pub(super) name: &'static str,
    pub(super) bytes: Vec<u8>,
    pub(super) flags: u32,
    /// As a power of two.
    pub(super) align: u32,
    /// Offsets in the section, and the second word of each entry.
    pub(super) relocations: Vec<(u32, u32)>,
}

pub(super) fn section(segment: &'static str, name: &'static str, bytes: &[u8]) -> Section {
    Section {
        segment,
        name,
        bytes: bytes.to_vec(),
        flags: if segment == "__DWARF" { DEBUG } else { 0 },
        align: 0,
        relocations: Vec::new(),
    }
}

#[derive(Clone)]
pub(super) struct Symbol {
    pub(super) name: String,
    pub(super) kind: u8,
    /// Counts from one.
    pub(super) section: u8,
    pub(super) offset: u64,
}

/// Every symbol table in `tables` gets a command of its own.
pub(super) fn object(sections: &[Section], tables: &[Vec<Symbol>]) -> Vec<u8> {
    let words = |out: &mut Vec<u8>, words: &[u32]| {
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
    };
    let name = |out: &mut Vec<u8>, name: &str| {
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len() + 16 - name.len(), 0);
    };
    let commands = 72 + 80 * sections.len() + 24 * tables.len();
    let start = 32 + commands;
    let mut contents = Vec::new();
    let mut starts = Vec::new();
    for section in sections {
        contents.resize(contents.len().next_multiple_of(1 << section.align), 0_u8);
        starts.push(contents.len());
        contents.extend_from_slice(&section.bytes);
    }
    let size = contents.len();
    let mut after = Vec::new();
    let mut relocations = Vec::new();
    for section in sections {
        relocations.push((start + size + after.len()) as u32);
        for &(at, info) in &section.relocations {
            words(&mut after, &[at, info]);
        }
    }
    let mut symtabs = Vec::new();
    for table in tables {
        let symbols = (start + size + after.len()) as u32;
        let mut names = vec![0];
        for symbol in table {
            words(&mut after, &[names.len() as u32]);
            after.extend_from_slice(&[symbol.kind, symbol.section, 0, 0]);
            let base = starts[usize::from(symbol.section) - 1] as u64;
            after.extend_from_slice(&(base + symbol.offset).to_le_bytes());
            names.extend_from_slice(symbol.name.as_bytes());
            names.push(0);
        }
        let strings = (start + size + after.len()) as u32;
        words(
            &mut symtabs,
            &[
                2,
                24,
                symbols,
                table.len() as u32,
                strings,
                names.len() as u32,
            ],
        );
        after.extend_from_slice(&names);
    }
    let mut out = Vec::new();
    let count = 1 + tables.len() as u32;
    words(
        &mut out,
        &[0xfeed_facf, 0x0100_000c, 0, 1, count, commands as u32, 0, 0],
    );
    words(&mut out, &[0x19, 72 + 80 * sections.len() as u32]);
    name(&mut out, "");
    let size = size as u32;
    words(&mut out, &[0, 0, size, 0, start as u32, 0, size, 0]);
    words(&mut out, &[7, 7, sections.len() as u32, 0]);
    for ((section, at), table) in sections.iter().zip(starts).zip(relocations) {
        name(&mut out, section.name);
        name(&mut out, section.segment);
        words(&mut out, &[at as u32, 0, section.bytes.len() as u32, 0]);
        words(&mut out, &[(start + at) as u32, section.align, table]);
        words(&mut out, &[section.relocations.len() as u32, section.flags]);
        words(&mut out, &[0; 3]);
    }
    out.extend_from_slice(&symtabs);
    out.extend_from_slice(&contents);
    out.extend_from_slice(&after);
    out
}

pub(super) fn archive(object: &[u8]) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, b"first.o", object);
    bytes
}

/// Relocates an archive as part of a package. `expected` gives its bytes for
/// the new path.
pub(super) fn accepted(expected: impl Fn(&str) -> Vec<u8>) {
    let input = private();
    let file = input.path().join("libtest.a");
    fs::write(&file, expected(ROOT)).unwrap();
    let output = private();
    let report = relocate_trees(&[(source(), file)], output.path(), output.path()).unwrap();
    let path = &report.objects[0].path;
    assert_eq!(fs::read(path).unwrap(), expected(path.to_str().unwrap()));
    assert_eq!(report.archives_changed, 1);
    report.verify_at(output.path()).unwrap();
}

/// Changes every byte after an archive's first line in three ways. Each result must be refused
/// without a change, or change only in paths.
pub(super) fn survives_damage(original: &[u8]) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    for at in 8..original.len() {
        for flip in [1, 0x80, 0xff] {
            let mut damaged = original.to_vec();
            damaged[at] ^= flip;
            let mut bytes = damaged.clone();
            if binary::rewrite(&mut bytes, &paths, &mut Report::default()).is_err() {
                assert!(bytes == damaged, "changed although refused, byte {at}");
                continue;
            }
            let store: Vec<_> = memchr::memmem::find_iter(&damaged, "/nix/store/").collect();
            let split: Vec<_> = memchr::memmem::find_iter(&damaged, "\0store/").collect();
            for (i, _) in (damaged.iter().zip(&bytes).enumerate()).filter(|(_, (a, b))| a != b) {
                let within = |starts: &[usize], len| {
                    let last = starts.partition_point(|&start| start <= i).checked_sub(1);
                    last.is_some_and(|last| i < starts[last] + len)
                };
                assert!(
                    within(&store, ROOT.len()) || within(&split, 39) && bytes[i] == b'e',
                    "changed byte {i} after byte {at}"
                );
            }
        }
    }
}

fn strings(path: &str) -> Vec<u8> {
    format!("clang\0main.c\0{path}/SDKs/MacOSX.sdk\0MacOSX.sdk\0{path}\0main\0").into_bytes()
}

/// The name of a header below the folder `/nix` in a line table. Its hash is
/// removed when `path` is not the one in the store.
fn header(path: &str) -> Vec<u8> {
    let hash = if path == ROOT { &ROOT[11..43] } else { REMOVED };
    format!("/nix\0\0store/{hash}-test-lib/include/a.h\0\u{1}\0\0").into_bytes()
}
const REMOVED: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn hash(name: &str) -> [u8; 4] {
    let step = |hash: u32, byte: u8| hash.wrapping_mul(33).wrapping_add(byte.into());
    name.bytes().fold(5381, step).to_le_bytes()
}

/// The sections of an object from Clang with `-g`.
fn debug(path: &str) -> Vec<Section> {
    let mut literals = section("__TEXT", "__cstring", format!("in {path}\0").as_bytes());
    literals.flags = LITERALS;
    let mut info = section("__DWARF", "__debug_info", &[7; 32]);
    info.relocations = vec![(8, ADDRESS)];
    vec![
        section("__TEXT", "__text", &[0x1f; 8]),
        section("__DWARF", "__debug_abbrev", &[1, 17, 1, 0]),
        info,
        section("__DWARF", "__debug_str", &strings(path)),
        section("__DWARF", "__apple_names", &hash("main")),
        section("__DWARF", "__apple_types", &[]),
        section("__DWARF", "__debug_line", &header(path)),
        literals,
    ]
}
const INFO: usize = 2;
const STR: usize = 3;
const NAMES: usize = 4;
const LINES: usize = 6;

fn whole(sections: &[Section]) -> Vec<u8> {
    archive(&object(sections, &[Vec::new()]))
}

#[test]
fn macho_archive_relocates_the_strings_of_debug_information() {
    accepted(|path| whole(&debug(path)));
    // Also without literals.
    accepted(|path| {
        let mut sections = debug(path);
        sections.pop();
        whole(&sections)
    });
    survives_damage(&whole(&debug(ROOT)));
}

#[test]
fn macho_archive_refuses_other_debug_information_with_a_path() {
    let changes: [fn(&mut Vec<Section>); 7] = [
        // A path elsewhere.
        |s| s[INFO].bytes = strings(ROOT),
        |s| (s[INFO].name, s[INFO].bytes) = ("__debug_line", strings(ROOT)),
        |s| s[STR].flags = 0,
        |s| s[STR].flags = DEBUG | LITERALS,
        |s| s[STR].relocations = vec![(0, ADDRESS)],
        // The last string has no end.
        |s| s[STR].bytes.push(b'x'),
        |s| s.push(section("__DWARF", "__debug_str", &strings(ROOT))),
    ];
    for change in changes {
        let mut sections = debug(ROOT);
        change(&mut sections);
        rejected(whole(&sections));
    }
    // What holds no path needs no such check.
    accepted(|path| {
        let mut sections = debug(path);
        sections[STR].bytes = b"no end".to_vec();
        sections[STR].flags = 0;
        sections[LINES].bytes = header(ROOT);
        whole(&sections)
    });
}

/// The hash of a name with a path would no longer be the one of the name.
#[test]
fn macho_archive_refuses_an_indexed_name_with_a_path() {
    let lambda = |path: &str| format!("(lambda at {path}/include/A.h:1:2)");
    let with = |path: &str, name: &'static str, index: &[u8]| {
        let mut sections = debug(path);
        let text = lambda(path);
        sections[STR].bytes.extend_from_slice(text.as_bytes());
        sections[STR].bytes.push(0);
        sections[NAMES].name = name;
        sections[NAMES].bytes.extend_from_slice(index);
        whole(&sections)
    };
    let exact = hash(&lambda(ROOT));
    let folded = hash(&lambda(ROOT).to_lowercase());
    for name in ["__apple_names", "__apple_types", "__debug_names"] {
        accepted(|path| with(path, name, &[0; 4]));
        for index in [exact, folded] {
            rejected(with(ROOT, name, &index));
            // Wherever the index has it.
            rejected(with(ROOT, name, &[&[0; 3], &index[..], &[0]].concat()));
        }
    }
    let other = |path: &str, index: &[u8]| {
        let mut sections = debug(path);
        (sections[STR].bytes).extend_from_slice(format!("{path}/\u{c4}\0").as_bytes());
        sections[NAMES].bytes = index.to_vec();
        whole(&sections)
    };
    accepted(|path| other(path, &[]));
    rejected(other(ROOT, &[0; 4]));
}

#[test]
fn macho_archive_removes_the_hash_of_a_split_path() {
    // In a member that names no whole path, too.
    let other = |path: &str| {
        let sections = [section("__DWARF", "__debug_line", &header(path))];
        object(&sections, &[Vec::new()])
    };
    let both = |path: &str, last: &[u8]| {
        let mut bytes = whole(&debug(path));
        member(&mut bytes, b"other.o", last);
        bytes
    };
    accepted(|path| both(path, &other(path)));
    // Nothing is known about one that isn't named whole.
    accepted(|path| {
        let mut sections = debug(path);
        let unknown = String::from_utf8(header(ROOT))
            .unwrap()
            .replace("0000", "0a0a");
        sections[LINES].bytes = unknown.into_bytes();
        whole(&sections)
    });
    let refused: [&dyn Fn(&mut Section); 5] = [
        &|section| section.name = "__debug_info",
        &|section| section.name = "__debug_str",
        &|section| section.segment = "__DATA",
        // Not a name of its own.
        &|section| section.bytes[5] = b'/',
        &|section| section.bytes[7] = b'x',
    ];
    for change in refused {
        let mut sections = [section("__DWARF", "__debug_line", &header(ROOT))];
        change(&mut sections[0]);
        rejected(both(ROOT, &object(&sections, &[Vec::new()])));
        let mut sections = debug(ROOT);
        change(&mut sections[LINES]);
        rejected(whole(&sections));
    }
    // Without debug strings, nothing changes but the literals, as before.
    accepted(|path| {
        let mut sections = debug(path);
        sections[STR].bytes = b"main\0".to_vec();
        sections[LINES].bytes = header(ROOT);
        whole(&sections)
    });
}
