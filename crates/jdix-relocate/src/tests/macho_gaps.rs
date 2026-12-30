//! Mach-O objects with gaps between the addresses of their sections, as nixpkgs'
//! `strip` leaves them where debug information was. The file has no gap there.
use super::archive::{ROOT, rejected};
use super::macho_archive::{ADDRESS, Section, Symbol, accepted, archive, object, section};
use super::macho_archive::{survives_damage, with_debug_strings};
use super::ocaml_archive;

const HEADER: usize = 32;
const SEGMENT: usize = 72;
const SECTION: usize = 80;
/// Fields of a section's header.
const ADDR: usize = 32;
const SIZE: usize = 40;
const OFFSET: usize = 48;
const FLAGS: usize = 64;

const CODE: u32 = 0x8000_0400;
/// The same for the start of a section with this number, in the object itself.
const fn pointer(section: u32) -> u32 {
    3 << 25 | section
}

fn get(object: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(object[at..at + 8].try_into().unwrap())
}

fn add(object: &mut [u8], at: usize, by: i64) {
    let value = get(object, at).checked_add_signed(by).unwrap();
    object[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn word(object: &[u8], at: usize) -> usize {
    get(object, at) as u32 as usize
}

fn put(object: &mut [u8], at: usize, value: usize) {
    object[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
}

fn count(object: &[u8]) -> usize {
    word(object, HEADER + 64)
}

/// Where the header of a section is, counted from one as symbols do.
fn header(number: usize) -> usize {
    HEADER + SEGMENT + SECTION * (number - 1)
}

/// Moves the addresses of the sections from this number on, with their symbols.
pub(super) fn shift(object: &mut [u8], from: usize, by: i64) {
    let count = count(object);
    add(object, HEADER + 32, by);
    for number in from..=count {
        add(object, header(number) + ADDR, by);
    }
    let table = header(count + 1);
    let (symbols, names) = (word(object, table + 8), word(object, table + 12));
    for symbol in (0..names).map(|i| symbols + 16 * i) {
        if usize::from(object[symbol + 5]) >= from {
            add(object, symbol + 8, by);
        }
    }
}

/// Adds a load command with a table at the end of the file.
fn with_table(mut object: Vec<u8>, command: usize, table: &[u8]) -> Vec<u8> {
    const LEN: usize = 16;
    let count = count(&object);
    let mut fields = vec![HEADER + 40];
    fields.extend((1..=count).flat_map(|n| [header(n) + OFFSET, header(n) + 56]));
    let symbols = header(count + 1);
    fields.extend([symbols + 8, symbols + 16]);
    for at in fields {
        let value = word(&object, at) + LEN;
        put(&mut object, at, value);
    }
    let commands = word(&object, 16) + 1;
    let size = word(&object, 20);
    put(&mut object, 16, commands);
    put(&mut object, 20, size + LEN);
    let mut added = vec![0; LEN];
    put(&mut added, 0, command);
    put(&mut added, 4, LEN);
    put(&mut added, 8, object.len() + LEN);
    put(&mut added, 12, table.len());
    object.splice(HEADER + size..HEADER + size, added);
    object.extend_from_slice(table);
    object
}

fn symbol(section: u8, offset: u64) -> Symbol {
    Symbol {
        name: "_name".into(),
        kind: 0xf,
        section,
        offset,
    }
}

const TEXT: usize = 1;
const CONST: usize = 2;
const STRINGS: usize = 3;
const UNWIND: usize = 4;

/// What Clang writes for a function that uses a path, without debug information.
fn sections(path: &str) -> Vec<Section> {
    let mut code = section("__TEXT", "__text", &[0x1f; 16]);
    code.flags = CODE;
    code.relocations = vec![(4, 1 << 27 | 1 << 24 | 2 << 25 | 3 << 28)];
    let mut strings = section("__TEXT", "__cstring", format!("in {path}\0").as_bytes());
    strings.flags = 2;
    let mut unwind = section("__LD", "__compact_unwind", &[0; 32]);
    unwind.align = 3;
    // The function is the first section, at address zero.
    unwind.relocations = vec![(0, pointer(TEXT as u32)), (16, ADDRESS)];
    let numbers = section("__TEXT", "__const", &[3; 8]);
    vec![code, numbers, strings, unwind]
}

fn symbols() -> Vec<Symbol> {
    // The strings of `sections` have 56 bytes and more.
    [(TEXT, 0), (TEXT, 15), (CONST, 0), (STRINGS, 3), (UNWIND, 0)]
        .map(|(section, offset)| symbol(section as u8, offset))
        .to_vec()
}

fn stripped(path: &str, gaps: &[(usize, i64)]) -> Vec<u8> {
    let mut object = object(&sections(path), &[symbols()]);
    for &(from, by) in gaps {
        shift(&mut object, from, by);
    }
    object
}

const GAP: i64 = 0x1_2340;

#[test]
fn macho_archive_relocates_with_gaps_between_addresses() {
    let gaps: [&[(usize, i64)]; 6] = [
        &[],
        &[(CONST, GAP)],
        &[(STRINGS, 8)],
        &[(UNWIND, GAP)],
        &[(STRINGS, 1), (UNWIND, 7)],
        &[(CONST, 8), (STRINGS, GAP), (UNWIND, GAP << 24)],
    ];
    for gaps in gaps {
        accepted(|path| archive(&stripped(path, gaps)));
    }
    // After the last section.
    accepted(|path| {
        let mut object = stripped(path, &[(UNWIND, GAP)]);
        add(&mut object, HEADER + 32, GAP);
        archive(&object)
    });
    // Between the strings of debug information and the rest.
    accepted(|path| {
        // Without the header of the archive and the member's, with its name.
        let mut object = with_debug_strings(path)[8 + 60 + 12..].to_vec();
        let last = count(&object);
        shift(&mut object, last, GAP);
        archive(&object)
    });
    survives_damage(&archive(&stripped(ROOT, &[(STRINGS, 8), (UNWIND, GAP)])));
}

#[test]
fn macho_archive_refuses_other_addresses_of_sections() {
    type Change = fn(&mut Vec<u8>);
    let changes: [(&str, Change); 8] = [
        ("overlap", |o| add(o, header(UNWIND) + ADDR, -GAP - 1)),
        ("overlap of one byte in a gap", |o| {
            shift(o, STRINGS, 8);
            add(o, header(STRINGS) + ADDR, -9);
        }),
        ("falling", |o| add(o, header(CONST) + ADDR, 2 * GAP)),
        ("the same address", |o| {
            let at = get(o, header(STRINGS) + ADDR);
            o[header(UNWIND) + ADDR..][..8].copy_from_slice(&at.to_le_bytes());
        }),
        ("behind the segment", |o| add(o, HEADER + 32, -1)),
        ("far behind the segment", |o| {
            add(o, header(UNWIND) + ADDR, i64::MAX);
        }),
        ("the same place in the file", |o| {
            let at = word(o, header(STRINGS) + OFFSET);
            put(o, header(UNWIND) + OFFSET, at);
        }),
        ("contents behind the segment", |o| add(o, HEADER + 48, -1)),
    ];
    for (name, change) in changes {
        // Without symbols, which would be in no section then.
        let mut object = object(&sections(ROOT), &[Vec::new()]);
        shift(&mut object, UNWIND, GAP);
        change(&mut object);
        eprintln!("{name}");
        rejected(archive(&object));
    }
}

#[test]
fn macho_archive_refuses_symbols_outside_their_section() {
    let with = |symbol: Symbol| {
        let mut all = symbols();
        all.push(symbol);
        let mut object = object(&sections(ROOT), &[all]);
        shift(&mut object, STRINGS, 0x40);
        shift(&mut object, UNWIND, GAP);
        archive(&object)
    };
    let len = sections(ROOT)[STRINGS - 1].bytes.len() as u64;
    accepted(|path| archive(&stripped(path, &[(UNWIND, GAP)])));
    // The first byte of a gap, one further on, and the next section.
    for (section, offset) in [
        (STRINGS, len),
        (STRINGS, len + 0x100),
        (STRINGS, len + GAP as u64),
        (CONST, 8),
        (CONST, 0x20),
        (UNWIND, 32),
        (UNWIND, u64::MAX / 2),
    ] {
        rejected(with(symbol(section as u8, offset)));
    }
    // Before its section, and in none.
    let last = |change: fn(&mut [u8])| {
        let mut object = stripped(ROOT, &[(STRINGS, 0x40), (UNWIND, GAP)]);
        let table = header(count(&object) + 1);
        let at = word(&object, table + 8) + 16 * (word(&object, table + 12) - 1);
        change(&mut object[at..at + 16]);
        rejected(archive(&object));
    };
    last(|symbol| add(symbol, 8, -1));
    last(|symbol| symbol[5] = 0);
    last(|symbol| symbol[5] = 5);
    // A symbol that names no place can have any value, and so can one for debuggers.
    for kind in [0, 2, 0x24] {
        accepted(|path| {
            let mut all = symbols();
            all[4].kind = kind;
            all[4].offset = 0x4000;
            let mut object = object(&sections(path), &[all]);
            shift(&mut object, UNWIND, GAP);
            archive(&object)
        });
    }
    // One of an empty section.
    accepted(|path| {
        let mut sections = sections(path);
        sections[CONST - 1].bytes.clear();
        let mut object = object(&sections, &[symbols()]);
        shift(&mut object, UNWIND, GAP);
        archive(&object)
    });
}

#[test]
fn macho_archive_refuses_relocations_outside_sections() {
    let with = |change: &dyn Fn(&mut Vec<Section>)| {
        let mut sections = sections(ROOT);
        change(&mut sections);
        let mut object = object(&sections, &[symbols()]);
        shift(&mut object, UNWIND, GAP);
        archive(&object)
    };
    // Where one writes: past the end, partly, and in no section at all.
    for at in [32, 25, 0x100, 0x8000_0000, u32::MAX] {
        rejected(with(&|s| s[UNWIND - 1].relocations[0].0 = at));
        rejected(with(&|s| s[UNWIND - 1].relocations[1].0 = at));
    }
    // What an address in the object is of: the end of the code, the gap, another
    // section than the one named, and none.
    let address = |to: u64, number: usize| {
        with(&move |s| {
            let unwind = &mut s[UNWIND - 1];
            unwind.bytes[..8].copy_from_slice(&to.to_le_bytes());
            unwind.relocations[0].1 = pointer(number as u32);
        })
    };
    accepted(|path| {
        let mut sections = sections(path);
        sections[UNWIND - 1].bytes[0] = 15;
        let mut object = object(&sections, &[symbols()]);
        shift(&mut object, UNWIND, GAP);
        archive(&object)
    });
    for (to, number) in [
        (16, TEXT),
        (0x1000, TEXT),
        (0x1000, STRINGS),
        (0, CONST),
        (0, UNWIND),
        (0, 0),
        (0, 5),
    ] {
        rejected(address(to, number));
    }
    // Kinds that only come with a symbol: a difference, one relative to the code, half
    // an address.
    for info in [1 << 28, 1 << 24, 1 << 25] {
        rejected(with(&|s| {
            s[UNWIND - 1].relocations[0].1 = pointer(TEXT as u32) ^ info;
        }));
    }
}

#[test]
fn macho_archive_checks_tables_of_addresses_in_code() {
    const HINTS: usize = 0x2e;
    const DATA: usize = 0x29;
    let gaps = [(CONST, 0x40), (UNWIND, GAP)];
    let with = |path: &str, command, table: &[u8]| {
        archive(&with_table(stripped(path, &gaps), command, table))
    };
    let data = |offset: u32, len: u16| {
        let mut entry = offset.to_le_bytes().to_vec();
        entry.extend_from_slice(&len.to_le_bytes());
        entry.extend_from_slice(&[1, 0]);
        entry
    };
    let good: [(usize, &[u8]); 6] = [
        (HINTS, &[]),
        (HINTS, &[7, 2, 0, 12, 1, 1, 8, 0, 0, 0]),
        (HINTS, &[0; 8]),
        (DATA, &[]),
        (DATA, &data(0, 16)),
        (DATA, &data(12, 4)),
    ];
    for (command, table) in good {
        accepted(|path| with(path, command, table));
    }
    let bad: [(usize, &[u8]); 9] = [
        // The end of the code, the gap, and constants.
        (HINTS, &[7, 2, 0, 13]),
        (HINTS, &[7, 1, 0x20]),
        (HINTS, &[7, 1, 0x50]),
        // Cut off.
        (HINTS, &[7, 2, 0]),
        (HINTS, &[7]),
        (DATA, &data(12, 5)),
        (DATA, &data(0x20, 1)),
        (DATA, &data(0x50, 1)),
        (DATA, &data(0, 4)[..7]),
    ];
    for (command, table) in bad {
        rejected(with(ROOT, command, table));
    }
}

/// Memory without contents comes after everything else.
#[test]
fn macho_archive_refuses_zero_fill_in_a_gap() {
    let with = |path: &str, after: i64| {
        let mut all = sections(path);
        all.insert(STRINGS, section("__DATA", "__bss", &[]));
        all[STRINGS].flags = 1;
        let mut symbols = symbols();
        symbols.pop();
        let mut object = object(&all, &[symbols]);
        let bss = STRINGS + 1;
        shift(&mut object, bss + 1, GAP);
        let end = get(&object, HEADER + 32) as i64;
        let old = get(&object, header(bss) + ADDR) as i64;
        add(&mut object, header(bss) + ADDR, end + after - old);
        add(&mut object, header(bss) + SIZE, 0x100);
        add(&mut object, HEADER + 32, 0x100);
        put(&mut object, header(bss) + OFFSET, 0);
        assert_eq!(word(&object, header(bss) + FLAGS), 1);
        archive(&object)
    };
    accepted(|path| with(path, 0));
    rejected(with(ROOT, -1));
    rejected(with(ROOT, -GAP / 2));
}

/// The symbols of OCaml say where its strings are.
#[test]
fn macho_archive_refuses_strings_of_ocaml_with_a_gap() {
    let object = ocaml_archive::macho_object(ROOT);
    let mut bytes = archive(&object);
    let paths = super::private();
    let paths = super::Paths::new(paths.path(), &[super::archive::source()]).unwrap();
    super::binary::rewrite(&mut bytes, &paths, &mut super::Report::default()).unwrap();
    for from in [1, 2] {
        let mut object = object.clone();
        shift(&mut object, from, 0x40);
        rejected(archive(&object));
    }
}

/// Load commands can share a table, and each of them reads it.
#[test]
fn macho_archive_limits_what_it_reads_twice() {
    let mut object = stripped(ROOT, &[(UNWIND, GAP)]);
    object.resize(object.len() + 64, 0);
    let table = vec![0; object.len()];
    let once = with_table(object.clone(), 0x2e, &table);
    let mut paths = once.clone();
    let prefix = super::private();
    let mapped = super::Paths::new(prefix.path(), &[super::archive::source()]).unwrap();
    paths = archive(&paths);
    super::binary::rewrite(&mut paths, &mapped, &mut super::Report::default()).unwrap();
    let mut thrice = with_table(with_table(once, 0x2e, &[]), 0x2e, &[]);
    // The first is the last one added.
    let commands = header(count(&thrice) + 1) + 24;
    let (at, len) = (word(&thrice, commands + 8), word(&thrice, commands + 12));
    assert_eq!(len, table.len());
    for other in [commands + 16, commands + 32] {
        put(&mut thrice, other + 8, at);
        put(&mut thrice, other + 12, len);
    }
    rejected(archive(&thrice));
}
