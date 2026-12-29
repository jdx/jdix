//! Static archives of arm64 Mach-O objects with debug information. The objects
//! are written here, with only what relocation reads.
use super::archive::{ROOT, member, rejected, source};
use super::{Paths, Report, binary, bitcode, fs, private, relocate_trees, store};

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
            let split: Vec<_> = memchr::memmem::find_iter(&damaged, "store/").collect();
            for (i, _) in (damaged.iter().zip(&bytes).enumerate()).filter(|(_, (a, b))| a != b) {
                let within = |starts: &[usize], part: std::ops::Range<usize>| {
                    let last = starts.partition_point(|&start| start <= i).checked_sub(1);
                    last.is_some_and(|last| part.contains(&(i - starts[last])))
                };
                assert!(
                    within(&store, 0..ROOT.len()) || within(&split, 6..38) && bytes[i] == b'e',
                    "changed byte {i} after byte {at}"
                );
            }
        }
    }
}

fn strings(path: &str) -> Vec<u8> {
    format!("clang\0main.c\0{path}/SDKs/MacOSX.sdk\0MacOSX.sdk\0{path}\0main\0").into_bytes()
}

/// A DWARF 4 line table with folders, and files with the number of theirs.
pub(super) fn lines(folders: &[&str], files: &[(&str, u8)]) -> Vec<u8> {
    let mut names = Vec::new();
    for folder in folders {
        names.extend_from_slice(format!("{folder}\0").as_bytes());
    }
    names.push(0);
    for (file, folder) in files {
        names.extend_from_slice(format!("{file}\0").as_bytes());
        match folder {
            0..128 => names.push(*folder),
            _ => names.extend_from_slice(&[*folder, 1]),
        }
        // A time and a size, the second in two bytes.
        names.extend_from_slice(&[0, 0x81, 1]);
    }
    names.push(0);
    let mut table = 4_u16.to_le_bytes().to_vec();
    let header = [&[1, 1, 1, 0xfb, 14, 4, 0, 1, 1][..], &names].concat();
    table.extend_from_slice(&(header.len() as u32).to_le_bytes());
    table.extend_from_slice(&header);
    // The program: the end of a sequence.
    table.extend_from_slice(&[0, 1, 1]);
    [&(table.len() as u32).to_le_bytes()[..], &table].concat()
}

/// Line tables that name headers below the folder `/nix`, one of them of a
/// package that nothing else names. The hashes are removed when `path` is not
/// the one in the store.
pub(super) fn header(path: &str) -> Vec<u8> {
    let name = |hash: &str, name: &str| {
        let hash = if path == ROOT { hash } else { REMOVED };
        format!("store/{hash}-{name}")
    };
    let known = name(&ROOT[11..43], "test-lib/include/a.h");
    let other = name(OTHER, "other/include/b.h");
    let files = [("main.c", 0), (&*known, 2), ("c.h", 1), (&*other, 2)];
    [
        lines(&["../include", "/nix"], &files),
        lines(&[], &[("main.c", 0)]),
        lines(&["/nix"], &[(&*other, 1)]),
    ]
    .concat()
}
const OTHER: &str = "0123456789abcdfghijklmnpqrsvwxyz";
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

pub(super) fn with_debug_strings(path: &str) -> Vec<u8> {
    whole(&debug(path))
}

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
    let changes: [fn(&mut Vec<Section>); 8] = [
        // A path elsewhere.
        |s| s[INFO].bytes = strings(ROOT),
        |s| (s[INFO].name, s[INFO].bytes) = ("__debug_line", strings(ROOT)),
        |s| s[STR].flags = 0,
        |s| s[STR].segment = "__TEXT",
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

/// [debug] and a member with line tables, but without a whole path.
fn with_lines(path: &str, name: &'static str, table: &[u8]) -> Vec<u8> {
    with_section(whole(&debug(path)), name, table)
}

pub(super) fn with_line_tables(bytes: Vec<u8>, table: &[u8]) -> Vec<u8> {
    with_section(bytes, "__debug_line", table)
}

fn with_section(mut bytes: Vec<u8>, name: &'static str, table: &[u8]) -> Vec<u8> {
    let sections = [section("__DWARF", name, table)];
    member(&mut bytes, b"other.o", &object(&sections, &[Vec::new()]));
    bytes
}

#[test]
fn macho_archive_removes_the_hashes_of_split_paths() {
    accepted(|path| with_lines(path, "__debug_line", &header(path)));
    // Without a path in debug strings, only the literals change, as before.
    accepted(|path| {
        let mut sections = debug(path);
        sections[STR].bytes = b"main\0".to_vec();
        sections[LINES].bytes = header(ROOT);
        whole(&sections)
    });
    // As nixpkgs removes one.
    accepted(|path| {
        with_lines(
            path,
            "__debug_str",
            format!("store/{REMOVED}-a\0").as_bytes(),
        )
    });
}

#[test]
fn macho_archive_refuses_split_paths_it_cannot_read() {
    for hash in [&ROOT[11..43], OTHER] {
        let name = format!("store/{hash}-a/b.h");
        let good = lines(&["/usr", "/nix"], &[(&name, 2)]);
        accepted(|path| {
            let removed = name.replace(hash, REMOVED);
            let name = if path == ROOT { &name } else { &removed };
            with_lines(
                path,
                "__debug_line",
                &lines(&["/usr", "/nix"], &[(name, 2)]),
            )
        });
        let with = |at: usize, byte: u8| {
            let mut table = good.clone();
            table[at] = byte;
            table
        };
        let tables = [
            // Below another folder, that of the compilation, and none.
            lines(&["/usr", "/nix"], &[(&name, 1)]),
            lines(&["/nix"], &[(&name, 0)]),
            lines(&["/nix"], &[(&name, 2)]),
            // A folder, and not from the start of a name.
            lines(&["/nix", &name], &[("b.h", 2)]),
            lines(&["/nix"], &[(&format!("x{name}"), 1)]),
            lines(&["/nix"], &[(&format!("../{name}"), 1)]),
            // After the table, and in the instructions.
            [&good, name.as_bytes()].concat(),
            {
                let mut table = [&good, name.as_bytes()].concat();
                table[0] += name.len() as u8;
                table
            },
            // DWARF 2 and 5, another length of the names and of the table.
            with(4, 2),
            with(4, 5),
            with(6, good[6] - 1),
            with(6, good[6] + 1),
            with(0, good[0] + 1),
            with(0, good[0] - 1),
            with(3, 0xff),
            // The number of kinds of instructions.
            with(15, 200),
            good[..good.len() - 4].to_vec(),
        ];
        for table in tables {
            rejected(with_lines(ROOT, "__debug_line", &table));
        }
        for section in ["__debug_info", "__debug_str", "__debug_line_str"] {
            rejected(with_lines(ROOT, section, &good));
        }
        // Outside debug information: a literal, another segment, a member's
        // name and the table of symbols.
        let mut sections = debug(ROOT);
        sections
            .last_mut()
            .unwrap()
            .bytes
            .extend_from_slice(format!("{name}\0").as_bytes());
        rejected(whole(&sections));
        let mut sections = debug(ROOT);
        sections[LINES].segment = "__DATA";
        rejected(whole(&sections));
        let mut bytes = whole(&debug(ROOT));
        let short = object(&[section("__TEXT", "__text", &[0; 8])], &[Vec::new()]);
        member(&mut bytes, format!("store-{hash}-a.o").as_bytes(), &short);
        rejected(bytes);
        let mut names = [0_u32.to_le_bytes(), 64_u32.to_le_bytes()].concat();
        names.extend_from_slice(name.as_bytes());
        names.resize(8 + 64, 0);
        let mut bytes = b"!<arch>\n".to_vec();
        member(&mut bytes, b"__.SYMDEF", &names);
        member(&mut bytes, b"first.o", &object(&debug(ROOT), &[Vec::new()]));
        rejected(bytes);
    }
}

/// Clang names a file of a folder in the store without `/nix/store`, when it
/// compiles there.
#[test]
fn macho_archive_refuses_split_paths_below_the_store() {
    for hash in [&ROOT[11..43], OTHER] {
        let file = format!("{hash}-a.c");
        let folder = format!("{hash}-a/include");
        let above = format!("../{folder}");
        let mut text = strings(ROOT);
        text.extend_from_slice(format!("{file}\0").as_bytes());
        let mut sections = debug(ROOT);
        sections[STR].bytes = text;
        let table = |table: &[u8]| with_lines(ROOT, "__debug_line", table);
        for mut bytes in [
            table(&lines(&["/nix/store"], &[(&file, 1)])),
            table(&lines(&[], &[(&file, 0)])),
            table(&lines(&["/nix/store", &folder], &[("a.h", 2)])),
            table(&lines(&[&above], &[("a.h", 1)])),
            whole(&sections),
            with_line_tables(
                super::ocaml_archive::macho_strings(ROOT),
                &lines(&["/nix/store"], &[(&file, 1)]),
            ),
        ] {
            let old = bytes.clone();
            let prefix = private();
            let paths = Paths::new(prefix.path(), &[source()]).unwrap();
            let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            let expected = format!("names {hash}-... without its folder");
            assert!(error.to_string().contains(&expected), "{error}");
            assert!(bytes == old);
        }
    }
}

/// Every store path has a dash after its hash.
#[test]
fn macho_archive_keeps_names_that_only_begin_like_a_hash() {
    let split = format!("store/{OTHER}.h");
    let file = format!("{OTHER}.h");
    let table = lines(&["/usr", "/nix/store"], &[(&split, 1), (&file, 2)]);
    accepted(|path| with_lines(path, "__debug_line", &table));
}

/// A folder's number has two bytes from 128 on.
#[test]
fn macho_archive_reads_the_numbers_of_many_folders() {
    let name = |hash: &str| format!("store/{hash}-a/b.h");
    let table = |first: &str, last: &str, name: &str| {
        let mut folders = vec!["/usr"; 200];
        (folders[0], folders[128]) = (first, last);
        lines(&folders, &[(name, 129)])
    };
    accepted(|path| {
        let hash = if path == ROOT { OTHER } else { REMOVED };
        with_lines(path, "__debug_line", &table("/usr", "/nix", &name(hash)))
    });
    let other = table("/nix", "/usr", &name(OTHER));
    rejected(with_lines(ROOT, "__debug_line", &other));
    // The first number without a folder, for a name that doesn't count.
    let end = |folder| {
        let split = name(OTHER);
        lines(&["/nix"; 200], &[(&split, 1), ("b.h", folder)])
    };
    let good = with_lines(ROOT, "__debug_line", &end(200));
    assert!(memchr::memmem::find(&rewritten(good), OTHER.as_bytes()).is_none());
    rejected(with_lines(ROOT, "__debug_line", &end(201)));
}

/// The hash of a named path without the rest of a name.
#[test]
fn macho_archive_refuses_a_bare_hash_beside_debug_strings() {
    let hash = &ROOT[11..43];
    for text in [
        format!("{hash}\0"),
        format!("x{hash}.drv\0"),
        format!("/nix/store/{hash}\0"),
    ] {
        let mut sections = debug(ROOT);
        sections
            .last_mut()
            .unwrap()
            .bytes
            .extend_from_slice(text.as_bytes());
        rejected(whole(&sections));
        // As before without debug strings.
        sections[STR].bytes = b"main\0".to_vec();
        rewritten(whole(&sections));
    }
}

fn rewritten(mut bytes: Vec<u8>) -> Vec<u8> {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    bytes
}

/// Bitcode has split paths too, which are found in another way.
#[test]
fn macho_archive_refuses_bitcode_beside_debug_strings() {
    let with = |path: &str| {
        let mut bytes = whole(&debug(path));
        member(&mut bytes, b"code.o", &bitcode::wrap(&bitcode::object()));
        bytes
    };
    rejected(with(ROOT));
    let mut bytes = archive(&super::archive::object(ROOT));
    member(&mut bytes, b"code.o", &bitcode::wrap(&bitcode::object()));
    rewritten(bytes);
}

/// A build's store has the same length, so nothing else may change there.
#[test]
fn a_store_rename_keeps_split_paths() {
    let store = store::store_dir();
    let original = whole(&debug(ROOT));
    let (copy, _) = store::relocate_file(&store, &original).unwrap();
    let renamed = format!("{}/", store.path().to_str().unwrap());
    let mut expected = original.clone();
    for at in memchr::memmem::find_iter(&original, "/nix/store/") {
        expected[at..at + renamed.len()].copy_from_slice(renamed.as_bytes());
    }
    assert!(expected != original);
    assert!(copy == expected);
    let split = format!("\0store/{OTHER}-other");
    assert!(memchr::memmem::find(&copy, split.as_bytes()).is_some());
}
