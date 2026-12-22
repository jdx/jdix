//! GNU static archives of ELF relocatable objects, as in libpython3.x.a.
use super::archive::{ROOT, archive, object, source};
use super::{Paths, Report, binary, fs, private, relocate_trees};
use std::io::ErrorKind;

#[track_caller]
pub(super) fn refused(case: impl std::fmt::Debug, mut bytes: Vec<u8>) {
    let original = bytes.clone();
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
    let kind = result.as_ref().map_err(|e| e.kind());
    assert_eq!(kind, Err(ErrorKind::Unsupported), "{case:?}");
    assert!(bytes == original, "{case:?} changed the input");
}

const SHSTRTAB: &[u8] = b"\0.text\0.rodata.str1.1\0.shstrtab\0";
const TEXT: usize = 1;
const STRINGS: usize = 2;
// Section header fields.
const TYPE: usize = 4;
const FLAGS: usize = 8;
const OFFSET: usize = 24;
const SIZE: usize = 32;
const INFO: usize = 44;
const ENTSIZE: usize = 56;

pub(super) fn put(data: &mut [u8], at: usize, value: u64, width: usize) {
    data[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
}

/// Offset of a field in a section header of an object from [elf].
fn sh(data: &[u8], index: usize, field: usize) -> usize {
    let table = u64::from_le_bytes(data[40..48].try_into().unwrap()) as usize;
    table + 64 * index + field
}

// An x86-64 ET_REL with code, one merged string section and the section names.
pub(super) fn elf(path: &str, text: &[u8]) -> Vec<u8> {
    let literals = format!("before\0{path}/lib\0{path}\0");
    let strings = 64 + text.len();
    let names = strings + literals.len();
    let table = (names + SHSTRTAB.len()).next_multiple_of(8);
    let mut data = vec![0; table + 4 * 64];
    data[..8].copy_from_slice(b"\x7fELF\x02\x01\x01\0");
    put(&mut data, 16, 1, 2); // ET_REL
    put(&mut data, 18, 62, 2); // EM_X86_64
    put(&mut data, 20, 1, 4);
    put(&mut data, 40, table as u64, 8);
    put(&mut data, 52, 64, 2);
    put(&mut data, 58, 64, 2);
    put(&mut data, 60, 4, 2);
    put(&mut data, 62, 3, 2);
    data[64..strings].copy_from_slice(text);
    data[strings..names].copy_from_slice(literals.as_bytes());
    data[names..names + SHSTRTAB.len()].copy_from_slice(SHSTRTAB);
    for (index, name, kind, flags, offset, size, entsize) in [
        (1, 1, 1, 0x6, 64, text.len(), 0), // .text: SHF_ALLOC | SHF_EXECINSTR
        (2, 7, 1, 0x32, strings, literals.len(), 1), // SHF_ALLOC | SHF_MERGE | SHF_STRINGS
        (3, 22, 3, 0, names, SHSTRTAB.len(), 0), // SHT_STRTAB
    ] {
        let at = table + 64 * index;
        put(&mut data, at, name, 4);
        put(&mut data, at + TYPE, kind, 4);
        put(&mut data, at + FLAGS, flags, 8);
        put(&mut data, at + OFFSET, offset as u64, 8);
        put(&mut data, at + SIZE, size as u64, 8);
        put(&mut data, at + ENTSIZE, entsize, 8);
    }
    data
}

pub(super) fn header(bytes: &mut Vec<u8>, name: &str, size: usize) {
    let fields = if name == "//" {
        format!("{name:<48}{size:<10}`\n")
    } else {
        format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n", 0, 0, 0, 644)
    };
    bytes.extend_from_slice(fields.as_bytes());
}

fn padded(bytes: &mut Vec<u8>, data: &[u8]) {
    bytes.extend_from_slice(data);
    if !bytes.len().is_multiple_of(2) {
        bytes.push(b'\n');
    }
}

// The layout GNU ar writes: a symbol table naming one symbol per object,
// long names in the `//` member, then the objects.
pub(super) fn gnu(objects: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let symbols: Vec<_> = (0..objects.len()).map(|i| format!("symbol{i}")).collect();
    gnu_with(objects, &symbols)
}

fn gnu_with(objects: &[(&str, Vec<u8>)], symbols: &[String]) -> Vec<u8> {
    let mut names = Vec::new();
    let mut fields = Vec::new();
    for (name, _) in objects {
        if name.len() < 16 {
            fields.push(format!("{name}/"));
        } else {
            fields.push(format!("/{}", names.len()));
            names.extend_from_slice(name.as_bytes());
            names.extend_from_slice(b"/\n");
        }
    }
    let symbols: Vec<u8> = symbols
        .iter()
        .flat_map(|name| format!("{name}\0").into_bytes())
        .collect();
    let table = 4 + 4 * objects.len() + symbols.len();
    let mut at = 8 + 60 + table.next_multiple_of(2);
    if !names.is_empty() {
        at += 60 + names.len().next_multiple_of(2);
    }
    let mut index = (objects.len() as u32).to_be_bytes().to_vec();
    for (_, data) in objects {
        index.extend_from_slice(&(at as u32).to_be_bytes());
        at += 60 + data.len().next_multiple_of(2);
    }
    index.extend_from_slice(&symbols);
    let mut bytes = b"!<arch>\n".to_vec();
    header(&mut bytes, "/", index.len());
    padded(&mut bytes, &index);
    if !names.is_empty() {
        header(&mut bytes, "//", names.len());
        padded(&mut bytes, &names);
    }
    for (field, (_, data)) in fields.iter().zip(objects) {
        header(&mut bytes, field, data.len());
        padded(&mut bytes, data);
    }
    bytes
}

fn library(path: &str) -> Vec<u8> {
    let mut odd = elf(path, &[0x90; 8]);
    odd.push(0);
    gnu(&[
        ("getpath.o", elf(path, &[0x90; 8])),
        ("a-rather-long-object-name.o", odd),
        ("token.o", elf("no references", &[0xc3; 8])),
    ])
}

#[test]
fn gnu_archive_only_changes_string_literals() {
    let input = private();
    let file = input.path().join("libpython3.14.a");
    fs::write(&file, library(ROOT)).unwrap();
    let output = private();
    let report = relocate_trees(&[(source(), file.clone())], output.path(), output.path()).unwrap();
    let path = &report.objects[0].path;
    assert_eq!(fs::read(path).unwrap(), library(path.to_str().unwrap()));
    assert_eq!(fs::read(file).unwrap(), library(ROOT));
    assert_eq!(report.archives_changed, 1);
    report.verify_at(output.path()).unwrap();
}

#[test]
fn gnu_archive_accepts_aarch64_and_sym64_and_ignores_unreferenced_archives() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocated = paths.by_source[ROOT].to_str().unwrap();

    let arm = |path| {
        let mut data = elf(path, &[0; 8]);
        put(&mut data, 18, 183, 2); // EM_AARCH64
        gnu(&[("arm.o", data)])
    };
    let mut bytes = arm(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, arm(relocated));

    // The same archive with a 64-bit symbol table.
    let sym64 = |path| {
        let data = elf(path, &[0; 8]);
        let index = [&1_u64.to_be_bytes()[..], &0_u64.to_be_bytes(), b"symbol\0"].concat();
        let mut bytes = b"!<arch>\n".to_vec();
        header(&mut bytes, "/SYM64/", index.len());
        padded(&mut bytes, &index);
        let at = bytes.len() as u64;
        bytes[68 + 8..68 + 16].copy_from_slice(&at.to_be_bytes());
        header(&mut bytes, "sym.o/", data.len());
        padded(&mut bytes, &data);
        bytes
    };
    let mut bytes = sym64(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, sym64(relocated));

    // GNU ar writes -1 for a member dated one second before the epoch.
    let before_epoch = |path| {
        let bytes = gnu(&[("early.o", elf(path, &[0; 8]))]);
        patched(bytes, b"0           0", b"-1          0")
    };
    let mut bytes = before_epoch(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, before_epoch(relocated));

    // Extended numbering: header zero's size holds the section count, here
    // larger than the offset of the strings.
    let extended = |path| {
        let mut data = elf(path, &[]);
        data.resize(data.len() + 66 * 64, 0);
        put(&mut data, 60, 0, 2);
        let at = sh(&data, 0, SIZE);
        put(&mut data, at, 70, 8);
        gnu(&[("many.o", data)])
    };
    let mut bytes = extended(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, extended(relocated));

    // Relocations may apply to other sections that refer to the strings.
    let code_relocations = |path| {
        let mut data = elf(path, &[0; 8]);
        let at = sh(&data, TEXT, TYPE);
        put(&mut data, at, 4, 4); // SHT_RELA
        let at = sh(&data, TEXT, INFO);
        put(&mut data, at, TEXT as u64, 4);
        gnu(&[("code.o", data)])
    };
    let mut bytes = code_relocations(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, code_relocations(relocated));

    let original = gnu(&[("other.o", elf("no references", &[0; 8]))]);
    let mut bytes = original.clone();
    let mut report = Report::default();
    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!((bytes, report.archives_changed), (original, 0));
}

// An i386 ET_REL with the same sections as [elf].
pub(super) fn elf32(path: &str) -> Vec<u8> {
    let literals = format!("before\0{path}/lib\0{path}\0");
    let strings = 52 + 8;
    let names = strings + literals.len();
    let table = (names + SHSTRTAB.len()).next_multiple_of(4);
    let mut data = vec![0; table + 4 * 40];
    data[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put(&mut data, 16, 1, 2); // ET_REL
    put(&mut data, 18, 3, 2); // EM_386
    put(&mut data, 20, 1, 4);
    put(&mut data, 32, table as u64, 4);
    put(&mut data, 40, 52, 2);
    put(&mut data, 46, 40, 2);
    put(&mut data, 48, 4, 2);
    put(&mut data, 50, 3, 2);
    data[strings..names].copy_from_slice(literals.as_bytes());
    data[names..names + SHSTRTAB.len()].copy_from_slice(SHSTRTAB);
    for (index, fields) in [
        // Name, type, flags, address, offset, size, link, info, align, entsize.
        (1, [1, 1, 0x6, 0, 52, 8, 0, 0, 1, 0]),
        (2, [7, 1, 0x32, 0, strings, literals.len(), 0, 0, 4, 1]),
        (3, [22, 3, 0, 0, names, SHSTRTAB.len(), 0, 0, 1, 0]),
    ] {
        for (field, value) in fields.into_iter().enumerate() {
            put(&mut data, table + 40 * index + 4 * field, value as u64, 4);
        }
    }
    data
}

#[test]
fn gnu_archive_accepts_i386_and_no_other_32_bit_machine() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocated = paths.by_source[ROOT].to_str().unwrap();
    let library = |path| gnu(&[("getpath.o", elf32(path))]);
    let mut bytes = library(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, library(relocated));

    let table = elf32(ROOT).len() - 4 * 40;
    let (text, strings) = (table + 40, table + 80);
    for (at, value, width) in [
        (5, 2, 1),              // big-endian
        (4, 2, 1),              // 64-bit
        (16, 2, 2),             // ET_EXEC
        (18, 62, 2),            // EM_X86_64, as in the x32 ABI
        (18, 40, 2),            // EM_ARM
        (18, 8, 2),             // EM_MIPS
        (18, 243, 2),           // EM_RISCV
        (44, 1, 2),             // program headers
        (strings + 8, 0x33, 4), // SHF_WRITE
        (strings + 8, 0x36, 4), // SHF_EXECINSTR
        (strings + 8, 0x2, 4),  // not strings
        (strings + 36, 4, 4),   // entry size
    ] {
        let mut data = elf32(ROOT);
        put(&mut data, at, value, width);
        refused((at, value), gnu(&[("bad.o", data)]));
    }
    // SHT_REL that writes into the strings.
    let mut data = elf32(ROOT);
    put(&mut data, text + 4, 9, 4);
    put(&mut data, text + 28, STRINGS as u64, 4);
    refused("relocated", gnu(&[("bad.o", data)]));
}

#[test]
fn gnu_archive_accepts_string_sections_without_string_flags() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocated = paths.by_source[ROOT].to_str().unwrap();
    // As DMD writes them: only SHF_ALLOC, and no entry size.
    let unmarked = |path: &str| {
        let mut data = elf(path, &[0; 8]);
        for (field, value) in [(FLAGS, 0x2), (ENTSIZE, 0)] {
            let at = sh(&data, STRINGS, field);
            put(&mut data, at, value, 8);
        }
        data
    };
    let library = |path: &str| gnu(&[("timezone.o", unmarked(path))]);
    let mut bytes = library(ROOT);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes, library(relocated));

    let object = |data| gnu(&[("bad.o", data)]);
    // Another name with the same flags: constants of any type, or a single
    // object that the compiler may split.
    for name in [
        &b".rodata.cst16.\0"[..],
        b".rodata..L_a.b\0",
        b".rodata.str4.4\0",
    ] {
        let data = patched(unmarked(ROOT), b".rodata.str1.1\0", name);
        refused(String::from_utf8_lossy(name), object(data));
    }
    // Content that is not text, or a last string without an end.
    for text in [&b"bef\x01re"[..], b"bef\xffre", b"bef\x7fre"] {
        refused(text, object(patched(unmarked(ROOT), b"before", text)));
    }
    let mut data = unmarked(ROOT);
    let at = sh(&data, STRINGS, SIZE);
    let size = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    put(&mut data, at, size - 1, 8);
    refused("unterminated", object(data));
    // A relocation section that writes into the strings.
    let mut data = unmarked(ROOT);
    for (field, value) in [(TYPE, 4), (INFO, STRINGS as u64)] {
        let at = sh(&data, TEXT, field);
        put(&mut data, at, value, 4);
    }
    refused("relocated", object(data));
}

#[test]
fn gnu_archive_reads_shared_unmarked_strings_once() {
    let text = format!("{ROOT}/lib\0{}\0", "x".repeat(4 << 20));
    // `count` string sections over the same text, or one part of it each.
    let library = |count: usize, shared: bool| {
        let mut data = elf(ROOT, &[0; 8]);
        let start = data.len();
        let [old_table, first] = [0, STRINGS].map(|index| sh(&data, index, 0));
        let old = data[old_table..].to_vec();
        for _ in 0..if shared { 1 } else { count } {
            data.extend_from_slice(text.as_bytes());
        }
        data.resize(data.len().next_multiple_of(8), 0);
        let table = data.len();
        put(&mut data, 40, table as u64, 8);
        put(&mut data, 60, 4 + count as u64, 2);
        data.extend_from_slice(&old);
        let header = old[first - old_table..][..64].to_vec();
        for i in 0..count {
            data.extend_from_slice(&header);
            let offset = start + if shared { 0 } else { i * text.len() };
            for (field, value) in [
                (FLAGS, 0x2),
                (ENTSIZE, 0),
                (OFFSET, offset as u64),
                (SIZE, text.len() as u64),
            ] {
                let at = sh(&data, 4 + i, field);
                put(&mut data, at, value, 8);
            }
        }
        gnu(&[("many.o", data)])
    };
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    binary::rewrite(&mut library(2, false), &paths, &mut Report::default()).unwrap();
    // Reading the text once per section would take over 100 GB of reads.
    refused("shared", library(30_000, true));
}

/// Replace the first occurrence of `from` with `to`, which has the same length.
fn patched(mut bytes: Vec<u8>, from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let at = memchr::memmem::find(&bytes, from).unwrap();
    bytes[at..at + to.len()].copy_from_slice(to);
    bytes
}

#[test]
fn gnu_archive_rejects_bad_framing_tables_and_names() {
    let bytes = library(ROOT);
    for (from, to) in [
        (&b"!<arch>"[..], &b"!<thin>"[..]),
        (b"getpath.o/", b"getpath.c/"),       // not an object
        (b"getpath.o/", b"get/ath.o/"),       // a path, not a name
        (b"token.o/ ", b"token.o  "),         // unterminated name
        (b"/0  ", b"/99 "),                   // outside the name table
        (b"/0  ", b"/1  "),                   // inside a name
        (b"0           0", b"x           0"), // mtime
        (b"0           0", b"-           0"),
        (b"0           0", b"--1         0"),
        (b"0           0", b"1-          0"),
        (b"644     ", b"648     "), // mode
        (b"`\n", b"`x"),
        (b"-name.o/\n", b"-name.o/x"),
        (b"symbol0\0", b"symbolsx"), // too few symbol names
    ] {
        refused(
            String::from_utf8_lossy(to),
            patched(bytes.clone(), from, to),
        );
    }
    // Every symbol must name an object member's header.
    let symbol = 8 + 60 + 4;
    for delta in [-1_i64, 1, 60] {
        let mut bytes = bytes.clone();
        let at = u32::from_be_bytes(bytes[symbol..symbol + 4].try_into().unwrap());
        let moved = (i64::from(at) + delta) as u32;
        bytes[symbol..symbol + 4].copy_from_slice(&moved.to_be_bytes());
        refused(delta, bytes);
    }
    let mut count = bytes.clone();
    count[8 + 60..8 + 64].copy_from_slice(&u32::MAX.to_be_bytes());
    refused("count", count);
    let mut truncated = bytes.clone();
    truncated.pop();
    refused("truncated", truncated);

    // Tables after an object, and BSD and GNU members in one archive.
    let short = gnu(&[("a.o", elf(ROOT, &[0; 8]))]);
    let index = 8 + 60 + 4 + 4 + "symbol0\0".len();
    for (field, data) in [("/", &short[68..index]), ("//", b"b.o/\n")] {
        let mut late = short.clone();
        header(&mut late, field, data.len());
        padded(&mut late, data);
        refused(field, late);
    }
    let mut mixed = archive(ROOT);
    header(&mut mixed, "gnu.o/", object(ROOT).len());
    padded(&mut mixed, &object(ROOT));
    refused("mixed", mixed);

    // A reference in either table, while no object has one.
    let quiet = || elf("no references", &[0; 8]);
    refused("symbols", gnu_with(&[("a.o", quiet())], &[ROOT.into()]));
    let mut names = b"!<arch>\n".to_vec();
    let table = format!("a-rather-long-object-name.o/\n{ROOT}/\n");
    header(&mut names, "//", table.len());
    padded(&mut names, table.as_bytes());
    header(&mut names, "/0", quiet().len());
    padded(&mut names, &quiet());
    refused("names", names);
}

#[test]
fn gnu_archive_rejects_unsafe_objects_and_sections() {
    let one = |data: Vec<u8>| gnu(&[("bad.o", data)]);
    let code = format!("{ROOT}\0");
    refused("code", one(elf(ROOT, code.as_bytes())));

    let mut cases: Vec<Vec<u8>> = Vec::new();
    for (at, value, width) in [
        (5, 2, 1),        // big-endian
        (4, 1, 1),        // 32-bit
        (16, 2, 2),       // ET_EXEC
        (18, 3, 2),       // EM_386
        (56, 1, 2),       // program headers
        (40, 1 << 40, 8), // section table outside the object
    ] {
        let mut data = elf(ROOT, &[0; 8]);
        put(&mut data, at, value, width);
        cases.push(data);
    }
    for (field, value, width) in [
        (FLAGS, 0x33, 8),  // SHF_WRITE
        (FLAGS, 0x36, 8),  // SHF_EXECINSTR
        (FLAGS, 0x832, 8), // SHF_COMPRESSED
        (FLAGS, 0x12, 8),  // not strings
        (FLAGS, 0x22, 8),  // not mergeable
        (TYPE, 7, 4),      // SHT_NOTE
        (ENTSIZE, 2, 8),
    ] {
        let mut data = elf(ROOT, &[0; 8]);
        let at = sh(&data, STRINGS, field);
        put(&mut data, at, value, width);
        cases.push(data);
    }
    // Shrink the strings so the last literal is unterminated.
    let mut data = elf(ROOT, &[0; 8]);
    let at = sh(&data, STRINGS, SIZE);
    let size = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    put(&mut data, at, size - 1, 8);
    cases.push(data);
    // Code shares the strings' bytes.
    let mut data = elf(ROOT, &[0; 8]);
    let strings = sh(&data, STRINGS, OFFSET);
    let text = sh(&data, TEXT, OFFSET);
    data.copy_within(strings..strings + 8, text);
    cases.push(data);
    // Code starts inside the strings.
    let mut data = elf(ROOT, &[0; 8]);
    let strings = u64::from_le_bytes(data[sh(&data, STRINGS, OFFSET)..][..8].try_into().unwrap());
    for (field, value) in [(OFFSET, strings + 1), (SIZE, 1)] {
        let at = sh(&data, TEXT, field);
        put(&mut data, at, value, 8);
    }
    cases.push(data);
    // The strings begin inside the ELF header.
    let mut data = elf(ROOT, &[]);
    for (field, delta) in [(OFFSET, -4_i64), (SIZE, 4)] {
        let at = sh(&data, STRINGS, field);
        let value = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        put(&mut data, at, value.checked_add_signed(delta).unwrap(), 8);
    }
    cases.push(data);
    // The section names are a merged string section.
    let mut data = elf(ROOT, &[0; 8]);
    put(&mut data, 62, STRINGS as u64, 2);
    cases.push(data);
    // A relocation section writes into the strings.
    for kind in [4, 9, 0x4000_0014] {
        let mut data = elf(ROOT, &[0; 8]);
        let at = sh(&data, TEXT, TYPE);
        put(&mut data, at, kind, 4); // SHT_RELA, SHT_REL, SHT_CREL
        let at = sh(&data, TEXT, INFO);
        put(&mut data, at, STRINGS as u64, 4);
        cases.push(data);
    }
    // The strings run on through the section table, which ends in NUL. The
    // section names move into the code bytes, which become an empty `.text`,
    // so the table is the only other range the strings overlap.
    let mut data = elf(ROOT, SHSTRTAB);
    for (section, field, value) in [(3, OFFSET, 64), (TEXT, SIZE, 0)] {
        let at = sh(&data, section, field);
        put(&mut data, at, value, 8);
    }
    let at = sh(&data, STRINGS, OFFSET);
    let strings = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    let size = data.len() as u64 - strings;
    let at = sh(&data, STRINGS, SIZE);
    put(&mut data, at, size, 8);
    assert_eq!(data.last(), Some(&0));
    cases.push(data);
    for (i, data) in cases.into_iter().enumerate() {
        refused(i, one(data));
    }
    // Unsupported members fail even without references of their own.
    for other in [b"BC\xc0\xde".to_vec(), b"plain text\n".to_vec()] {
        refused(
            &other,
            gnu(&[("good.o", elf(ROOT, &[0; 8])), ("other.o", other.clone())]),
        );
    }
}
