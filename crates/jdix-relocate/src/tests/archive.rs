use super::{Paths, Report, StoreObject, binary, fs, private, relocate_trees};
use std::io::ErrorKind;

pub(super) const ROOT: &str = "/nix/store/00000000000000000000000000000000-test-lib";
const SECTION: usize = 32 + 72;
const SYMTAB: usize = SECTION + 80;
const STRINGS: usize = SYMTAB + 24;

pub(super) fn source() -> StoreObject {
    StoreObject {
        store_path: ROOT.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

fn put(data: &mut [u8], at: usize, n: u32) {
    data[at..at + 4].copy_from_slice(&n.to_le_bytes());
}

// An arm64 MH_OBJECT with one literal section followed by a string table.
pub(super) fn object(path: &str) -> Vec<u8> {
    let literals = format!("before\0{path}/lib\0{path}\0");
    let size = literals.len() as u32;
    let mut data = vec![0; STRINGS];
    put(&mut data, 0, 0xfeedfacf);
    put(&mut data, 4, 0x0100000c);
    put(&mut data, 12, 1);
    put(&mut data, 16, 2);
    put(&mut data, 20, (STRINGS - 32) as u32);
    put(&mut data, 32, 0x19);
    put(&mut data, 36, 72 + 80);
    put(&mut data, 64, size);
    put(&mut data, 72, STRINGS as u32);
    put(&mut data, 80, size);
    put(&mut data, 96, 1);
    data[SECTION..SECTION + 9].copy_from_slice(b"__cstring");
    data[SECTION + 16..SECTION + 22].copy_from_slice(b"__TEXT");
    put(&mut data, SECTION + 40, size);
    put(&mut data, SECTION + 48, STRINGS as u32);
    put(&mut data, SECTION + 64, 2);
    put(&mut data, SYMTAB, 2);
    put(&mut data, SYMTAB + 4, 24);
    put(&mut data, SYMTAB + 16, STRINGS as u32 + size);
    put(&mut data, SYMTAB + 20, 8);
    data.extend_from_slice(literals.as_bytes());
    data.extend_from_slice(b"\0symbol\0");
    data
}

pub(super) fn member(bytes: &mut Vec<u8>, name: &[u8], payload: &[u8]) {
    let n = (60 + name.len()).next_multiple_of(8) - 60;
    let size = n + payload.len().next_multiple_of(8);
    let extended = format!("#1/{n}");
    let header = format!(
        "{extended:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n",
        0, 0, 0, 100644
    );
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend_from_slice(name);
    bytes.resize(bytes.len() + n - name.len(), 0);
    bytes.extend_from_slice(payload);
    bytes.resize(bytes.len().next_multiple_of(8), b'\n');
}

pub(super) fn archive(path: &str) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, b"__.SYMDEF", &[0; 8]);
    member(&mut bytes, b"first.o", &object(path));
    member(&mut bytes, b"longer-second-object.o", &object(path));
    bytes
}

#[test]
fn macho_archive_only_changes_literal_references() {
    let input = private();
    let file = input.path().join("libtest.a");
    fs::write(&file, archive(ROOT)).unwrap();
    let output = private();
    let report = relocate_trees(&[(source(), file.clone())], output.path(), output.path()).unwrap();
    let path = &report.objects[0].path;
    assert_eq!(fs::read(path).unwrap(), archive(path.to_str().unwrap()));
    assert_eq!(fs::read(file).unwrap(), archive(ROOT));
    assert_eq!(report.archives_changed, 1);
    assert_eq!(report.macho_files_signed, 0);
    report.verify_at(output.path()).unwrap();
}

pub(super) fn rejected(mut bytes: Vec<u8>) {
    let original = bytes.clone();
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert_eq!(bytes, original);
}

#[test]
fn macho_archive_rejects_bad_framing_and_references_outside_members() {
    for (offset, replacement) in [
        (0, "!<thin>"),
        (8, "xxx"),
        (11, "99"),
        (56, "9999999999"),
        (66, "x"),
    ] {
        let mut bytes = archive(ROOT);
        bytes[offset..offset + replacement.len()].copy_from_slice(replacement.as_bytes());
        rejected(bytes);
    }
    let mut bytes = archive(ROOT);
    bytes.pop();
    rejected(bytes);
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, b"__.SYMDEF", ROOT.as_bytes());
    rejected(bytes);
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, format!("{ROOT}/x.o").as_bytes(), &object(ROOT));
    rejected(bytes);
}

#[test]
fn macho_archive_rejects_ambiguous_sections_metadata_and_signed_objects() {
    for (at, value) in [
        (4, 0x01000007), // x86_64
        (12, 2),         // MH_EXECUTE
        (20, u32::MAX),
        (72, 0),           // segment overlaps commands
        (96, 2),           // missing section
        (SECTION, 0),      // wrong section
        (SECTION + 16, 0), // wrong segment
        (SECTION + 44, u32::MAX),
        (SECTION + 48, 32),
        (SECTION + 60, 1),             // relocations
        (SECTION + 64, 0),             // regular data
        (SYMTAB, 0x1d),                // LC_CODE_SIGNATURE
        (SYMTAB + 16, STRINGS as u32), // aliased symbol strings
    ] {
        let mut data = object(ROOT);
        put(&mut data, at, value);
        let mut bytes = archive(ROOT);
        member(&mut bytes, b"last.o", &data);
        rejected(bytes);
    }
    let mut data = object(ROOT);
    data.extend_from_slice(ROOT.as_bytes());
    let mut bytes = b"!<arch>\n".to_vec();
    member(&mut bytes, b"last.o", &data);
    rejected(bytes);
}

#[test]
fn macho_archive_preserves_unreferenced_data_and_requires_mapped_inputs() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let mut report = Report::default();
    let original = archive("no references");
    let mut bytes = original.clone();
    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(bytes, original);
    // Another name with an object's hash part maps to the reserved dangling namespace.
    let missing = format!("{}-missing", &ROOT[..43]);
    let mut bytes = archive(&missing);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(report.archives_changed, 1);
    assert!(paths.dangling().contains(&missing));
    assert!(memchr::memmem::find(&bytes, missing.as_bytes()).is_none());
}

#[test]
fn macho_archive_rejects_mixed_members_and_unterminated_literals() {
    let mut data = object("no references");
    put(&mut data, 12, 2);
    let mut bytes = archive(ROOT);
    member(&mut bytes, b"other.o", &data);
    rejected(bytes);

    let mut data = object(ROOT);
    let last = data.len() - 8 - 1;
    data[last] = b' ';
    let mut bytes = archive(ROOT);
    member(&mut bytes, b"unterminated.o", &data);
    rejected(bytes);
}

// __bss can precede __cstring in the section table despite having no
// file range. Its virtual address is beyond all file-backed data.
fn with_bss(path: &str) -> Vec<u8> {
    let mut data = object(path);
    let size = (data.len() - STRINGS - 8) as u32;
    data.splice(SECTION..SECTION, [0; 80]);
    put(&mut data, 20, (STRINGS + 80 - 32) as u32);
    put(&mut data, 36, 72 + 160);
    put(&mut data, 64, size + 16);
    put(&mut data, 72, (STRINGS + 80) as u32);
    put(&mut data, 96, 2);
    data[SECTION..SECTION + 5].copy_from_slice(b"__bss");
    data[SECTION + 16..SECTION + 22].copy_from_slice(b"__DATA");
    put(&mut data, SECTION + 32, size);
    put(&mut data, SECTION + 40, 16);
    put(&mut data, SECTION + 64, 1);
    put(&mut data, SECTION + 80 + 48, (STRINGS + 80) as u32);
    put(&mut data, SYMTAB + 80 + 16, (STRINGS + 80) as u32 + size);
    data
}

#[test]
fn macho_archive_separates_zero_fill_from_file_ranges() {
    let wrap = |object: &[u8]| {
        let mut bytes = b"!<arch>\n".to_vec();
        member(&mut bytes, b"bss.o", object);
        bytes
    };
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let mut bytes = wrap(&with_bss(ROOT));
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(
        bytes,
        wrap(&with_bss(paths.by_source[ROOT].to_str().unwrap()))
    );

    for (offset, value) in [(32, 0), (40, 17), (48, 1), (60, 1), (64, 0)] {
        let mut data = with_bss(ROOT);
        put(&mut data, SECTION + offset, value);
        rejected(wrap(&data));
    }
}

#[test]
fn macho_archive_symbols_name_member_headers() {
    let with_names = |offset: u32, names: &[u8; 8]| {
        let mut index = 8_u32.to_le_bytes().to_vec();
        index.extend_from_slice(&0_u32.to_le_bytes());
        index.extend_from_slice(&offset.to_le_bytes());
        index.extend_from_slice(&8_u32.to_le_bytes());
        index.extend_from_slice(names);
        let mut bytes = b"!<arch>\n".to_vec();
        member(&mut bytes, b"__.SYMDEF SORTED", &index);
        let first = bytes.len() as u32;
        member(&mut bytes, b"first.o", &object(ROOT));
        (bytes, first)
    };
    let with_symbol = |offset| with_names(offset, b"_symbol\0");
    let (_, first) = with_symbol(0);
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let (mut bytes, _) = with_symbol(first);
    assert!(!binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    for offset in [first - 8, first + 8, 8] {
        rejected(with_symbol(offset).0);
    }
    // The only name runs off the end of the pool.
    rejected(with_names(first, b"_symbols").0);
}

/// [object] with `commands` before its symbol table command, as `ld -r`
/// writes them.
fn with_commands(path: &str, commands: &[&[u32]]) -> Vec<u8> {
    let mut data = object(path);
    let added: Vec<u8> = commands
        .iter()
        .flat_map(|command| command.iter().flat_map(|word| word.to_le_bytes()))
        .collect();
    let len = added.len() as u32;
    let size = (data.len() - STRINGS - 8) as u32;
    put(&mut data, 16, 2 + commands.len() as u32);
    put(&mut data, 20, (STRINGS - 32) as u32 + len);
    put(&mut data, 72, STRINGS as u32 + len);
    put(&mut data, SECTION + 48, STRINGS as u32 + len);
    put(&mut data, SYMTAB + 16, STRINGS as u32 + len + size);
    data.splice(SYMTAB..SYMTAB, added);
    data
}

/// GHC merges the objects of a Haskell module with `ld -r`, which names
/// itself in LC_BUILD_VERSION and adds an empty LC_DATA_IN_CODE.
#[test]
fn macho_archive_accepts_objects_merged_by_the_linker() {
    const VERSION: u32 = 0x32;
    const DATA_IN_CODE: u32 = 0x29;
    let merged = |path: &str, commands: &[&[u32]]| {
        let mut bytes = b"!<arch>\n".to_vec();
        member(&mut bytes, b"merged.o", &with_commands(path, commands));
        bytes
    };
    let end = with_commands(ROOT, &[&[0; 4]]).len() as u32;
    let accepted: [&[&[u32]]; 4] = [
        &[&[VERSION, 24, 1, 0xe0000, 0xe0000, 0]],
        &[
            &[VERSION, 32, 1, 0xe0000, 0xe0000, 1, 3, 0x1f50000],
            &[DATA_IN_CODE, 16, 0, 0],
        ],
        &[&[VERSION, 40, 1, 0xe0000, 0xe0000, 2, 3, 0x1f50000, 1, 2]],
        // Entries after the segment.
        &[&[DATA_IN_CODE, 16, end - 8, 8]],
    ];
    for commands in accepted {
        let input = private();
        let file = input.path().join("libmerged.a");
        fs::write(&file, merged(ROOT, commands)).unwrap();
        let output = private();
        let report = relocate_trees(&[(source(), file)], output.path(), output.path()).unwrap();
        let path = &report.objects[0].path;
        assert_eq!(
            fs::read(path).unwrap(),
            merged(path.to_str().unwrap(), commands)
        );
        report.verify_at(output.path()).unwrap();
    }
    let refused: [&[u32]; 6] = [
        // A tool count that does not fill the command.
        &[VERSION, 24, 1, 0xe0000, 0xe0000, 1],
        &[VERSION, 32, 1, 0xe0000, 0xe0000, 0, 3, 0x1f50000],
        &[VERSION, 32, 1, 0xe0000, 0xe0000, u32::MAX, 3, 0x1f50000],
        // Entries inside the segment, or past the file.
        &[DATA_IN_CODE, 16, STRINGS as u32 + 16, 8],
        &[DATA_IN_CODE, 16, end - 8, 16],
        &[DATA_IN_CODE, 24, 0, 0, 0, 0],
    ];
    for command in refused {
        rejected(merged(ROOT, &[command]));
    }
}
