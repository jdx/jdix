//! Static archives of objects written by OCaml's native compiler, which keeps
//! string literals in the writable data section.
use super::archive::{ROOT, rejected, source};
use super::gnu_archive::{gnu, put, refused};
use super::macho_archive::{self, ADDRESS, Section, Symbol};
use super::{Paths, Report, binary, private};

const DATA: usize = 1;
const RELOCATIONS: usize = 2;
const SYMBOLS: usize = 3;
const NAMES: usize = 4;
const SECOND: usize = 5;
// Section header fields.
const TYPE: usize = 4;
const FLAGS: usize = 8;
const OFFSET: usize = 24;
const SIZE: usize = 32;
const INFO: usize = 44;
const ALIGN: usize = 48;

const STRING: u64 = 252;
/// The offset of the address table in [Data::unit].
const TABLE: usize = 24;

/// The data section of an object, with what refers to it.
#[derive(Clone, Default)]
struct Data {
    bytes: Vec<u8>,
    /// Offsets of the words the linker fills in.
    filled: Vec<u64>,
    /// Offsets of the 32-bit words the linker fills in with a distance.
    distances: Vec<u64>,
    symbols: Vec<(String, u64)>,
}

impl Data {
    fn mark(&mut self, name: &str) {
        self.symbols.push((name.into(), self.bytes.len() as u64));
    }

    fn word(&mut self, word: u64) {
        self.bytes.extend_from_slice(&word.to_le_bytes());
    }

    fn address(&mut self) {
        self.filled.push(self.bytes.len() as u64);
        self.word(0);
    }

    fn distance(&mut self) {
        self.distances.push(self.bytes.len() as u64);
        self.bytes.extend_from_slice(&[0; 4]);
    }

    fn header(&mut self, words: usize, tag: u64) {
        self.word(((words as u64) << 10) | (3 << 8) | tag);
    }

    fn string(&mut self, text: &str) {
        let words = text.len() / 8 + 1;
        self.header(words, STRING);
        self.bytes.extend_from_slice(text.as_bytes());
        let padding = words * 8 - text.len() - 1;
        self.bytes.extend(std::iter::repeat_n(0, padding));
        self.bytes.push(padding as u8);
    }

    /// A unit as the compiler lays it out: a block of addresses, a table of
    /// addresses, strings and an empty block.
    fn unit(&mut self, name: &str, separator: &str, path: &str) {
        self.mark(&format!("caml{name}{separator}data_begin"));
        self.header(2, 0);
        self.address();
        self.address();
        self.mark(&format!("caml{name}{separator}gc_roots"));
        self.address();
        self.word(0);
        self.string("before");
        self.string(&format!("{path}/lib/ocaml"));
        self.string(&format!("-I {path}/include"));
        self.word(0);
        self.mark(&format!("caml{name}{separator}data_end"));
        // What follows the unit is not made of blocks.
        self.word(u64::MAX);
        self.address();
    }
}

/// The offset of the first file name's word in [framed], from the table's start.
const NAME_WORD: usize = 24;

/// A unit followed by its frame table: a count, one frame with the address of
/// its code, its size and an offset, then two records that point at file names.
/// The later format puts the names before the records and has no `flags`.
fn framed(name: &str, separator: &str, file: &str, flags: Option<u32>) -> Data {
    let mut data = Data::default();
    data.mark(&format!("caml{name}{separator}data_begin"));
    data.string("x");
    data.mark(&format!("caml{name}{separator}data_end"));
    data.word(0);
    frames(&mut data, name, separator, file, flags);
    data
}

fn frames(data: &mut Data, name: &str, separator: &str, file: &str, flags: Option<u32>) {
    data.mark(&format!("caml{name}{separator}frametable"));
    data.word(1);
    data.address();
    data.word(17);
    names(data, file, flags);
}

/// A frame table from OxCaml: a count, then for each of two frames the distance
/// to its code, two sizes and an offset, then the records and file names.
fn near_frames(data: &mut Data, name: &str, file: &str) {
    data.mark(&format!("caml{name}__frametable"));
    data.word(2);
    for _ in 0..2 {
        data.distance();
        data.bytes.extend_from_slice(&[17, 0, 0, 0, 8, 0, 0, 0]);
        data.bytes.extend_from_slice(&[0; 4]);
    }
    names(data, file, Some(0));
}

/// A unit from OxCaml with its frame table.
fn near(path: &str, file: &str) -> Data {
    let mut data = Data::default();
    data.mark("camlConfig__data_begin");
    data.mark("camlConfig__gc_roots");
    data.address();
    data.word(0);
    data.header(1, 0);
    data.address();
    data.string(&format!("{path}/lib/ocaml"));
    data.word(0);
    data.mark("camlConfig__data_end");
    data.word(0);
    near_frames(&mut data, "Config", file);
    data
}

fn names(data: &mut Data, file: &str, flags: Option<u32>) {
    let align = |bytes: &mut Vec<u8>| bytes.resize(bytes.len().next_multiple_of(8), 0);
    let texts = [file, "gen/par.ml"];
    let mut starts = [0; 2];
    let records = data.bytes.len();
    if flags.is_some() {
        data.bytes.extend_from_slice(&[0; 32]);
    }
    for (start, text) in starts.iter_mut().zip(texts) {
        *start = data.bytes.len();
        data.bytes.extend_from_slice(text.as_bytes());
        data.bytes.push(0);
        align(&mut data.bytes);
    }
    let records = if flags.is_some() {
        records
    } else {
        let at = data.bytes.len();
        data.bytes.extend_from_slice(&[0; 32]);
        at
    };
    for (i, start) in starts.into_iter().enumerate() {
        let at = records + 16 * i;
        let offset = (start as i64 - at as i64) as u32;
        put(&mut data.bytes, at, (offset | flags.unwrap_or(0)).into(), 4);
        put(&mut data.bytes, at + 4, 33_601, 4);
    }
}

/// A unit of OCaml 5.5, which ends with the addresses of `primitives` and a
/// zero word.
fn with_primitives(path: &str, primitives: usize) -> Data {
    let mut data = Data::default();
    data.mark("camlConfig.data_begin");
    data.string(&format!("{path}/bin"));
    for _ in 0..primitives {
        data.address();
    }
    data.word(0);
    data.mark("camlConfig.data_end");
    data.word(0);
    data
}

/// A unit in the layout of OCaml 5.1 and later.
fn unit(path: &str) -> Data {
    let mut data = Data::default();
    data.unit("Config", ".", path);
    data
}

/// An object with one unit of `count` strings, the first of them `path`.
pub(super) fn strings(path: &str, count: usize) -> Vec<u8> {
    let mut data = Data::default();
    data.mark("camlConfig.data_begin");
    data.string(path);
    for _ in 1..count {
        data.string("");
    }
    data.mark("camlConfig.data_end");
    object(&data, 62)
}

/// An object with one unit of a table of `count` addresses and `path`.
pub(super) fn addresses(path: &str, count: usize) -> Vec<u8> {
    let mut data = Data::default();
    data.mark("camlConfig.data_begin");
    data.mark("camlConfig.gc_roots");
    for _ in 0..count {
        data.address();
    }
    data.word(0);
    data.string(path);
    data.mark("camlConfig.data_end");
    object(&data, 62)
}

/// An object with `count` units, the first of them with `path`.
pub(super) fn units(path: &str, count: usize) -> Vec<u8> {
    let mut data = Data::default();
    for unit in 0..count {
        data.mark(&format!("camlU{unit}.data_begin"));
        data.string(if unit == 0 { path } else { "" });
        data.mark(&format!("camlU{unit}.data_end"));
    }
    object(&data, 62)
}

/// Offset of a field in a section header of an object from [object].
fn sh(object: &[u8], index: usize, field: usize) -> usize {
    let table = u64::from_le_bytes(object[40..48].try_into().unwrap()) as usize;
    table + 64 * index + field
}

/// An ET_REL with the data, its relocations, its symbols and both name tables.
fn object(data: &Data, machine: u64) -> Vec<u8> {
    object_with(data, &Data::default(), machine)
}

/// An [object] with a second data section, unless that is empty.
fn object_with(data: &Data, second: &Data, machine: u64) -> Vec<u8> {
    // R_X86_64_64 and R_X86_64_PC32, or R_AARCH64_ABS64 and R_AARCH64_PREL32.
    let (address, distance) = if machine == 62 { (1, 2) } else { (257, 261) };
    let relocations = |data: &Data| -> Vec<u8> {
        let addresses = data.filled.iter().map(|&at| (at, address));
        let distances = data.distances.iter().map(|&at| (at, distance));
        addresses
            .chain(distances)
            .flat_map(|(at, kind)| [at, (1 << 32) | kind, 0])
            .flat_map(u64::to_le_bytes)
            .collect()
    };
    let (first, other) = (relocations(data), relocations(second));
    let mut names = vec![0];
    let mut symbols = vec![0; 24];
    let in_first = data.symbols.iter().map(|symbol| (DATA, symbol));
    let in_second = second.symbols.iter().map(|symbol| (SECOND, symbol));
    for (section, (name, at)) in in_first.chain(in_second) {
        symbols.extend_from_slice(&(names.len() as u32).to_le_bytes());
        symbols.extend_from_slice(&[0x10, 0]); // STB_GLOBAL
        symbols.extend_from_slice(&(section as u16).to_le_bytes());
        symbols.extend_from_slice(&at.to_le_bytes());
        symbols.extend_from_slice(&[0; 8]);
        names.extend_from_slice(name.as_bytes());
        names.push(0);
    }
    names.resize(names.len().next_multiple_of(8), 0);
    let mut bytes = vec![0; 64];
    bytes[..8].copy_from_slice(b"\x7fELF\x02\x01\x01\0");
    let mut headers = vec![0; 64];
    for (kind, flags, part, link, info, entry) in [
        (1, 3, &data.bytes, 0, 0, 0),         // .data: SHF_WRITE | SHF_ALLOC
        (4, 0x40, &first, SYMBOLS, DATA, 24), // SHT_RELA
        (2, 0, &symbols, NAMES, 1, 24),       // SHT_SYMTAB
        (3, 0, &names, 0, 0, 0),              // SHT_STRTAB
        (1, 3, &second.bytes, 0, 0, 0),
        (4, 0x40, &other, SYMBOLS, SECOND, 24),
    ] {
        if headers.len() / 64 >= SECOND && second.bytes.is_empty() {
            break;
        }
        let mut header = [0; 64];
        put(&mut header, TYPE, kind, 4);
        put(&mut header, FLAGS, flags, 8);
        put(&mut header, OFFSET, bytes.len() as u64, 8);
        put(&mut header, SIZE, part.len() as u64, 8);
        put(&mut header, 40, link as u64, 4);
        put(&mut header, INFO, info as u64, 4);
        put(&mut header, ALIGN, 8, 8);
        put(&mut header, 56, entry, 8);
        headers.extend_from_slice(&header);
        bytes.extend_from_slice(part);
    }
    let table = bytes.len() as u64;
    bytes.extend_from_slice(&headers);
    for (at, value, width) in [
        (16, 1, 2), // ET_REL
        (18, machine, 2),
        (20, 1, 4),
        (40, table, 8),
        (52, 64, 2),
        (58, 64, 2),
        (60, headers.len() as u64 / 64, 2),
        (62, NAMES as u64, 2),
    ] {
        put(&mut bytes, at, value, width);
    }
    bytes
}

fn library(data: &Data) -> Vec<u8> {
    gnu(&[("config.o", object(data, 62))])
}

#[track_caller]
fn accepted(case: &str, make: impl Fn(&str) -> Vec<u8>) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let relocated = paths.by_source[ROOT].to_str().unwrap();
    let mut bytes = make(ROOT);
    let mut report = Report::default();
    binary::rewrite(&mut bytes, &paths, &mut report).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert!(bytes == make(relocated), "{case}");
    assert_eq!(report.archives_changed, 1, "{case}");
}

#[test]
fn ocaml_archive_changes_strings_in_unit_data() {
    accepted("5.1 and later", |path| library(&unit(path)));
    for primitives in 1..=3 {
        accepted("5.5", |path| library(&with_primitives(path, primitives)));
    }
    accepted("before 5.1", |path| {
        let mut data = Data::default();
        data.unit("Config", "__", path);
        library(&data)
    });
    accepted("aarch64", |path| {
        gnu(&[("config.o", object(&unit(path), 183))])
    });
    accepted("no address table", |path| {
        let mut data = Data::default();
        data.mark("camlConfig.data_begin");
        data.string(path);
        data.mark("camlConfig.data_end");
        library(&data)
    });
    // `ocamlopt -pack` links several units into one object. Only those with a
    // reference have to read as blocks.
    accepted("packed", |path| {
        let mut data = Data::default();
        data.unit("Pack__A", "__", path);
        data.mark("camlPack__B__data_begin");
        data.address();
        data.word(u64::MAX);
        data.mark("camlPack__B__data_end");
        data.unit("Pack__C", "__", path);
        library(&data)
    });
}

#[test]
fn ocaml_archive_changes_file_names_in_frame_tables() {
    let file = |path: &str| format!("{path}/lib/grammar.mly");
    accepted("plain offsets", |path| {
        library(&framed("Par", ".", &file(path), None))
    });
    for flags in [0, 0x0c00_0001, 0x9c00_0002, 0xfc00_0003] {
        accepted(&format!("flags {flags:x}"), |path| {
            library(&framed("Par", "__", &file(path), Some(flags)))
        });
    }
    accepted("aarch64", |path| {
        let data = framed("Par", ".", &file(path), None);
        gnu(&[("par.o", object(&data, 183))])
    });
    accepted("with a string of the unit", |path| {
        let mut data = Data::default();
        data.unit("Par", ".", path);
        frames(&mut data, "Par", ".", &file(path), None);
        library(&data)
    });
    accepted("packed", |path| {
        let mut data = Data::default();
        for name in ["Pack__A", "Pack__B"] {
            data.unit(name, "__", path);
            frames(&mut data, name, "__", &file(path), Some(1 << 26));
        }
        library(&data)
    });
}

#[test]
fn ocaml_archive_changes_units_with_distances_to_code() {
    let one = |data: &Data| gnu(&[("config.o", object(data, 183))]);
    accepted("string", |path| one(&near(path, "config.ml")));
    accepted("string and file name", |path| {
        one(&near(path, &format!("{path}/lib/config.ml")))
    });
    accepted("packed", |path| {
        let mut data = near(path, "config.ml");
        data.mark("camlB__data_begin");
        data.string(path);
        data.mark("camlB__data_end");
        near_frames(&mut data, "B", "b.ml");
        one(&data)
    });
    // A distance right before a file name writes to none of its bytes.
    accepted("next to a name", |path| {
        let mut data = near(path, &format!("{path}/lib/config.ml"));
        let name = memchr::memmem::rfind(&data.bytes, path.as_bytes()).unwrap();
        data.distances.push(name as u64 - 4);
        one(&data)
    });
}

#[test]
fn ocaml_archive_refuses_distances_outside_frame_tables() {
    let file = format!("{ROOT}/lib/config.ml");
    let good = near(ROOT, &file);
    let table = good.symbols[3].1;
    let end = good.bytes.len() as u64;
    let text = memchr::memmem::find(&good.bytes, ROOT.as_bytes()).unwrap() as u64;
    let name = memchr::memmem::rfind(&good.bytes, ROOT.as_bytes()).unwrap() as u64;
    assert!(text < table && table < name);
    let at = |at: u64| {
        let mut data = good.clone();
        data.distances.push(at);
        data
    };
    let change = |f: &dyn Fn(&mut Data)| {
        let mut data = good.clone();
        f(&mut data);
        data
    };
    for (case, data) in [
        ("address table", at(0)),
        ("block header", at(text - 8)),
        ("string", at(text + 8)),
        ("block of addresses", at(24)),
        ("between the unit and its table", at(table - 8)),
        ("across the start of the table", at(table - 1)),
        ("across the end of the table", at(end - 3)),
        ("past the section", at(end)),
        ("past memory", at(u64::MAX)),
        ("file name", at(name + 8)),
        ("start of a file name", at(name - 3)),
        ("end of a file name", at(name + file.len() as u64)),
        ("no table", change(&|d| drop(d.symbols.pop()))),
        (
            "another unit's table",
            change(&|d| d.symbols[3].0 = "camlOther__frametable".into()),
        ),
        ("another unit after the table's start", {
            let mut data = near(ROOT, "config.ml");
            data.mark("camlB__data_begin");
            data.string("x");
            data.distance();
            data.bytes.extend_from_slice(&[0; 4]);
            data.mark("camlB__data_end");
            data
        }),
        ("table without a reference, of another unit", {
            let mut data = near(ROOT, "config.ml");
            data.symbols[3].0 = "camlOther__frametable".into();
            data
        }),
    ] {
        refused(case, gnu(&[("config.o", object(&data, 183))]));
    }
    // No compiler is known to write them for x86-64.
    refused("x86-64", gnu(&[("config.o", object(&good, 62))]));
    // The distance in a frame relates to code, not to a name.
    let mut data = good.clone();
    let word = memchr::memmem::find(&data.bytes, &33_601u32.to_le_bytes()).unwrap() as u64 - 4;
    data.distances.push(word);
    refused(
        "word of a file name",
        gnu(&[("config.o", object(&data, 183))]),
    );
}

#[test]
fn ocaml_archive_refuses_other_references_in_frame_tables() {
    let file = format!("{ROOT}/lib/grammar.mly");
    let good = framed("Par", "__", &file, Some(1));
    let table = good.symbols[2].1 as usize;
    let word = table + NAME_WORD;
    let text = memchr::memmem::find(&good.bytes, ROOT.as_bytes()).unwrap();
    let offset = (text - word) as u64;
    let change = |f: &dyn Fn(&mut Data)| {
        let mut data = good.clone();
        f(&mut data);
        library(&data)
    };
    accepted("unchanged", |path| {
        library(&framed(
            "Par",
            "__",
            &format!("{path}/lib/grammar.mly"),
            Some(1),
        ))
    });
    for (case, bytes) in [
        (
            "nothing points at it",
            change(&|d| put(&mut d.bytes, word, 0, 4)),
        ),
        (
            "a word points into it",
            change(&|d| put(&mut d.bytes, word, offset + 4, 4)),
        ),
        (
            "a word points before it",
            change(&|d| put(&mut d.bytes, word, offset - 4, 4)),
        ),
        (
            "the linker fills in the word",
            change(&|d| d.filled.push(word as u64)),
        ),
        (
            "the linker fills in the name",
            change(&|d| d.filled.push(text as u64 + 8)),
        ),
        (
            "the linker fills in the end of the name",
            change(&|d| d.filled.push((text + file.len()) as u64)),
        ),
        ("not text", change(&|d| d.bytes[text + file.len() - 1] = 1)),
        (
            "no end",
            change(&|d| {
                let end = text + file.len();
                d.bytes.truncate(end);
            }),
        ),
        (
            "text before the reference",
            library(&framed("Par", "__", &format!("-I {file}"), Some(1))),
        ),
        (
            "another unit's table",
            change(&|d| d.symbols[2].0 = "camlOther__frametable".into()),
        ),
        (
            "no table",
            change(&|d| {
                d.symbols.pop();
            }),
        ),
        (
            "no unit",
            change(&|d| {
                d.symbols.drain(..2);
            }),
        ),
        (
            "after the name",
            change(&|d| d.symbols[2].1 = text as u64 + 8),
        ),
        (
            "past the section",
            change(&|d| d.symbols[2].1 = d.bytes.len() as u64 + 8),
        ),
        ("past memory", change(&|d| d.symbols[2].1 = u64::MAX)),
        (
            "another table between",
            change(&|d| {
                d.symbols.push(("camlZ__frametable".into(), text as u64));
            }),
        ),
    ] {
        refused(case, bytes);
    }
}

#[test]
fn ocaml_archive_refuses_addresses_that_do_not_end_a_unit() {
    let good = with_primitives(ROOT, 2);
    let end = good.bytes.len() - 8;
    let case = |name: &str, change: &dyn Fn(&mut Data)| {
        let mut data = good.clone();
        change(&mut data);
        refused(name, library(&data));
    };
    case("no zero word", &|data| data.symbols[1].1 -= 8);
    case("a word after them", &|data| data.symbols[1].1 += 8);
    case("another last word", &|data| data.bytes[end - 8] = 1);
    case("a last word the linker fills in", &|data| {
        data.filled.push(end as u64 - 8);
    });
    case("an address over other bytes", &|data| {
        data.bytes[end - 16] = 1;
    });
    case("an address across two words", &|data| {
        data.filled[1] -= 4;
    });
    // A reference after the addresses would not be in a string.
    let mut data = with_primitives("/usr", 1);
    data.symbols.pop();
    data.string(ROOT);
    data.mark("camlConfig.data_end");
    refused("a string after them", library(&data));
}

#[test]
fn ocaml_archive_refuses_frame_tables_inside_a_unit() {
    let mut data = Data::default();
    data.mark("camlPar.data_begin");
    let words = ROOT.len() / 8 + 2;
    data.header(words, 251); // Not a string.
    data.mark("camlPar.frametable");
    data.word(8);
    data.bytes.extend_from_slice(ROOT.as_bytes());
    data.bytes.resize(8 + words * 8, 0);
    data.mark("camlPar.data_end");
    refused("inside its unit", library(&data));
}

#[test]
fn ocaml_archive_refuses_references_outside_whole_strings() {
    let good = unit(ROOT);
    let text = memchr::memmem::find(&good.bytes, ROOT.as_bytes()).unwrap();
    let header = text - 8;
    let words = (format!("{ROOT}/lib/ocaml").len() / 8 + 1) as u64;
    let last = text + words as usize * 8 - 1;
    let change = |f: &dyn Fn(&mut Data)| {
        let mut data = good.clone();
        f(&mut data);
        data
    };
    let set = |at: usize, word: u64| change(&|d| put(&mut d.bytes, at, word, 8));
    let rename = |from: &str, to: &str| {
        change(&|d| {
            let symbol = d.symbols.iter_mut().find(|s| s.0 == from).unwrap();
            symbol.0 = to.into();
        })
    };
    let begin = "camlConfig.data_begin";
    let end = "camlConfig.data_end";
    let cases = [
        ("another tag", set(header, (words << 10) | 251)),
        ("size past the unit", set(header, (1 << 30) | STRING)),
        ("size past memory", set(header, u64::MAX << 10 | STRING)),
        ("size inside the text", set(header, (1 << 10) | STRING)),
        ("empty string block", set(header, STRING)),
        ("padding", change(&|d| d.bytes[last] = 8)),
        (
            "padding that is not zero",
            change(&|d| d.bytes[last - 1] = 1),
        ),
        (
            "relocated header",
            change(&|d| d.filled.push(header as u64)),
        ),
        (
            "relocated text",
            change(&|d| d.filled.push(text as u64 + 8)),
        ),
        (
            "relocation across the header",
            change(&|d| d.filled.push(header as u64 - 7)),
        ),
        (
            "relocation across the end",
            change(&|d| d.filled.push(last as u64)),
        ),
        ("unterminated address table", set(TABLE + 8, 1)),
        (
            "relocation into the table's terminator",
            change(&|d| d.filled.push(TABLE as u64 + 7)),
        ),
        ("relocated block", change(&|d| d.filled.push(0))),
        (
            "address table inside a block",
            change(&|d| d.symbols[1].1 -= 8),
        ),
        (
            "address table inside a string",
            change(&|d| d.symbols[1].1 = text as u64),
        ),
        (
            "no address table symbol",
            rename("camlConfig.gc_roots", "other"),
        ),
        (
            "another unit's address table",
            rename("camlConfig.gc_roots", "camlOther.gc_roots"),
        ),
        ("address table inside the only string", {
            let mut data = Data::default();
            data.mark(begin);
            data.string(ROOT);
            data.symbols.push(("camlConfig.gc_roots".into(), 16));
            data.mark(end);
            data
        }),
        ("address table past the end", {
            let mut data = Data::default();
            data.mark(begin);
            data.string(ROOT);
            data.mark("camlConfig.gc_roots");
            data.address();
            data.mark(end);
            data.word(0);
            data
        }),
        ("two ends", rename(begin, end)),
        ("two begins", rename(end, begin)),
        ("unaligned unit", {
            let mut data = Data::default();
            data.bytes.extend_from_slice(&[0; 4]);
            data.unit("Config", ".", ROOT);
            data
        }),
        ("no symbols", change(&|d| d.symbols.clear())),
        ("no begin", rename(begin, "other")),
        ("no end", rename(end, "other")),
        ("not a unit", rename(begin, "Config.data_begin")),
        ("another unit's end", rename(end, "camlOther.data_end")),
        (
            "end before begin",
            change(&|d| d.symbols[0].1 = d.bytes.len() as u64),
        ),
        (
            "end past the section",
            change(&|d| d.symbols[2].1 += 1 << 20),
        ),
        ("end past memory", change(&|d| d.symbols[2].1 = u64::MAX)),
        (
            "end inside a block",
            change(&|d| d.symbols[2].1 = last as u64),
        ),
        ("begin inside a block", change(&|d| d.symbols[0].1 = 4)),
        (
            "nested units",
            change(&|d| {
                d.symbols.push(("camlB.data_begin".into(), header as u64));
                d.symbols.push(("camlB.data_end".into(), last as u64 + 1));
            }),
        ),
        ("after the unit", change(&|d| d.string(ROOT))),
        ("before the unit", {
            let mut data = Data::default();
            data.string(ROOT);
            data.unit("Config", ".", "none");
            data
        }),
    ];
    for (case, data) in cases {
        refused(case, library(&data));
    }

    let patch = |index: usize, field: usize, value: u64, width: usize| {
        let mut bytes = object(&good, 62);
        let at = sh(&bytes, index, field);
        put(&mut bytes, at, value, width);
        gnu(&[("config.o", bytes)])
    };
    for (case, bytes) in [
        ("executable", patch(DATA, FLAGS, 7, 8)),
        ("read-only", patch(DATA, FLAGS, 2, 8)),
        ("compressed", patch(DATA, FLAGS, 0x803, 8)),
        ("thread-local", patch(DATA, FLAGS, 0x403, 8)),
        ("note", patch(DATA, TYPE, 7, 4)),
        ("alignment", patch(DATA, ALIGN, 4, 8)),
        ("no alignment", patch(DATA, ALIGN, 0, 8)),
        ("implicit addends", patch(RELOCATIONS, TYPE, 9, 4)),
        (
            "compact relocations",
            patch(RELOCATIONS, TYPE, 0x4000_0014, 4),
        ),
        ("symbols elsewhere", patch(SYMBOLS, TYPE, 1, 4)),
        ("shared bytes", patch(NAMES, OFFSET, 64, 8)),
    ] {
        refused(case, bytes);
    }
    // Symbols that share one long name take many times the object to read.
    let mut long = good.clone();
    let count = 40;
    for _ in 0..count {
        long.mark("x");
    }
    long.mark(&"y".repeat(4096));
    let mut bytes = object(&long, 62);
    accepted("long name", |path| {
        let mut data = unit(path);
        data.symbols
            .extend_from_slice(&long.symbols[good.symbols.len()..]);
        library(&data)
    });
    let at = sh(&bytes, SYMBOLS, OFFSET);
    let symbols = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
    let last = symbols + 24 * long.symbols.len();
    let name = u32::from_le_bytes(bytes[last..last + 4].try_into().unwrap());
    for symbol in 1..=count {
        put(&mut bytes, last - 24 * symbol, u64::from(name), 4);
    }
    refused("shared long name", gnu(&[("config.o", bytes)]));
    // Each section is well formed, but the compiler writes only one.
    let mut other = Data::default();
    other.unit("Other", ".", ROOT);
    let both = object_with(&good, &other, 62);
    refused("two data sections", gnu(&[("config.o", both)]));
    // A relocation type that does not fill in one whole word.
    let mut bytes = object(&good, 62);
    let at = sh(&bytes, RELOCATIONS, OFFSET);
    let first = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
    put(&mut bytes, first + 8, 2, 4); // R_X86_64_PC32
    refused("relocation type", gnu(&[("config.o", bytes)]));
}

/// The sections and symbols of an arm64 Mach-O object from OCaml 5.5, which has
/// names of C symbols and puts a `$` before the name of a part.
fn macho(data: &Data) -> (Vec<Section>, Vec<Symbol>) {
    let mut section = macho_archive::section("__DATA", "__data", &data.bytes);
    section.align = 3;
    section.relocations = data.filled.iter().map(|&at| (at as u32, ADDRESS)).collect();
    let symbol = |name: &str, offset| Symbol {
        name: name.into(),
        kind: 0xf,
        section: 2,
        offset,
    };
    let mut symbols = vec![symbol("ltmp1", 0)];
    symbols.extend((data.symbols.iter()).map(|(name, at)| symbol(&format!("_{name}"), *at)));
    let code = macho_archive::section("__TEXT", "__text", &[0x1f; 8]);
    (vec![code, section], symbols)
}

fn macho_unit(path: &str) -> Data {
    let mut data = Data::default();
    data.unit("Config", "$", path);
    let file = format!("{path}/lib/config.ml");
    frames(&mut data, "Config", "$", &file, None);
    data
}

fn macho_library((sections, symbols): (Vec<Section>, Vec<Symbol>)) -> Vec<u8> {
    macho_archive::archive(&macho_archive::object(&sections, &[symbols]))
}

#[test]
fn ocaml_archive_changes_strings_in_macho_objects() {
    macho_archive::accepted(|path| macho_library(macho(&macho_unit(path))));
    // The linker adds an address to what a word of the frame table holds.
    macho_archive::accepted(|path| {
        let mut data = macho_unit(path);
        let word = *data.filled.last().unwrap() as usize;
        data.bytes[word] = 64;
        macho_library(macho(&data))
    });
    macho_archive::survives_damage(&macho_library(macho(&macho_unit(ROOT))));
}

#[test]
fn ocaml_archive_refuses_unknown_data_in_macho_objects() {
    type Change = fn(&mut Vec<Section>, &mut Vec<Symbol>);
    let changes: [Change; 18] = [
        // Relocations: another type, a shorter one, a relative one, one for a
        // section, one past the end, one before the start and one in a string.
        |s, _| s[1].relocations[0].1 |= 1 << 28,
        |s, _| s[1].relocations[0].1 = 1 << 27 | 2 << 25,
        |s, _| s[1].relocations[0].1 |= 1 << 24,
        |s, _| s[1].relocations[0].1 = 3 << 25,
        |s, _| s[1].relocations[0].0 = s[1].bytes.len() as u32 - 7,
        |s, _| s[1].relocations[0].0 = u32::MAX,
        |s, _| {
            let at = memchr::memmem::find(&s[1].bytes, ROOT.as_bytes()).unwrap();
            s[1].relocations.push((at as u32 + 8, ADDRESS));
        },
        // The section.
        |s, _| s[1].align = 2,
        |s, _| s[1].flags = 5,
        |s, _| s[1].name = "__const",
        |s, _| s[1].segment = "__TEXT",
        |s, _| {
            let copy = macho(&macho_unit(ROOT)).0.pop().unwrap();
            s.push(copy);
        },
        // Symbols: names of another system, of another section, for a debugger
        // and one missing.
        |_, names| {
            for symbol in names {
                symbol.name = symbol.name.replace('$', ".");
            }
        },
        |_, names| {
            for symbol in names {
                // The same address, after the eight bytes of code.
                (symbol.section, symbol.offset) = (1, symbol.offset + 8);
            }
        },
        |_, names| names.iter_mut().for_each(|symbol| symbol.kind = 0x24),
        |_, names| names.iter_mut().for_each(|symbol| symbol.kind = 0x2e),
        |_, names| names.iter_mut().for_each(|symbol| symbol.kind = 0x2),
        |_, names| names.retain(|symbol| !symbol.name.ends_with("data_end")),
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let (mut sections, mut symbols) = macho(&macho_unit(ROOT));
        change(&mut sections, &mut symbols);
        println!("change {i}");
        rejected(macho_library((sections, symbols)));
    }
    // The first block says that it is longer.
    let mut data = macho_unit(ROOT);
    data.bytes[1] += 4;
    rejected(macho_library(macho(&data)));
    // A path between a unit and its frame table.
    let mut data = Data::default();
    data.unit("Config", "$", ROOT);
    data.bytes.extend_from_slice(format!("{ROOT}\0").as_bytes());
    rejected(macho_library(macho(&data)));
    // A name of another symbol that nothing ends.
    let (sections, mut symbols) = macho(&macho_unit(ROOT));
    symbols.rotate_left(1);
    let mut object = macho_archive::object(&sections, &[symbols]);
    *object.last_mut().unwrap() = b'x';
    rejected(macho_archive::archive(&object));
    // Without symbols, or with two tables of them.
    let (sections, symbols) = macho(&macho_unit(ROOT));
    for tables in [vec![], vec![symbols.clone(), symbols]] {
        rejected(macho_archive::archive(&macho_archive::object(
            &sections, &tables,
        )));
    }
}

/// Without a `_` at its start, a name can't be one of OCaml's. Reading this one to its
/// end for every symbol would be 12.8 TB.
#[test]
fn ocaml_archive_reads_no_shared_long_name_in_macho_objects() {
    const COUNT: usize = 200_000;
    let (sections, mut symbols) = macho(&macho_unit(ROOT));
    let symbol = |name| Symbol {
        name,
        ..symbols[0].clone()
    };
    let mut shared = vec![symbol("x".repeat(64_000_000))];
    shared.resize(COUNT, symbol(String::new()));
    shared.append(&mut symbols);
    let mut object = macho_archive::object(&sections, &[shared]);
    // The command after the sections says where the symbols are. The first name
    // is at one.
    let command = 32 + 72 + 80 * sections.len();
    let table = u32::from_le_bytes(object[command + 8..command + 12].try_into().unwrap());
    for i in 0..COUNT {
        put(&mut object, table as usize + 16 * i, 1, 4);
    }
    let mut bytes = macho_archive::archive(&object);
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(memchr::memmem::find(&bytes, ROOT.as_bytes()).is_none());
}

pub(super) fn macho_strings(path: &str) -> Vec<u8> {
    macho_library(macho(&macho_unit(path)))
}

pub(super) fn macho_object(path: &str) -> Vec<u8> {
    let (sections, symbols) = macho(&macho_unit(path));
    macho_archive::object(&sections, &[symbols])
}

/// C code in a library of OCaml has line tables too.
#[test]
fn ocaml_archive_removes_the_hashes_of_split_paths_in_macho_objects() {
    macho_archive::accepted(|path| {
        macho_archive::with_line_tables(macho_strings(path), &macho_archive::header(path))
    });
}
