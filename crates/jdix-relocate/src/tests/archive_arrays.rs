//! Named character arrays in the read-only data of static archives, laid out
//! as GCC and Clang write `static const char x[] = "/nix/store/..."`.
use super::archive::{ROOT, source};
use super::gnu_archive::{gnu, put, refused};
use super::{fs, private, relocate_trees};
use std::ops::Range;

const OBJECT: u8 = 1;
const FUNC: u8 = 2;
const SECTION: u8 = 3;

/// An object with one read-only data section and the symbols that name parts
/// of it.
#[derive(Clone)]
pub(super) struct Object {
    wide: bool,
    flags: u64,
    data: Vec<u8>,
    /// Start, size, type and section.
    pub(super) symbols: Vec<(usize, usize, u8, u16)>,
    /// 62 for x86-64 or 183 for AArch64 if `wide`.
    machine: u64,
    /// The type of the relocations.
    kind: u64,
    pub(super) relocations: Vec<usize>,
    /// The name of the array with the text.
    pub(super) name: &'static [u8],
}

impl Object {
    /// Number tables around an array that holds `text`.
    pub(super) fn new(text: &str) -> Self {
        Self::with(text.as_bytes())
    }

    pub(super) fn with(text: &[u8]) -> Self {
        let mut object = Self {
            wide: true,
            flags: 2, // SHF_ALLOC
            data: Vec::new(),
            symbols: vec![(0, 0, SECTION, 1)],
            machine: 62,
            kind: 1, // R_X86_64_64 or R_386_32
            relocations: Vec::new(),
            name: b"tzdirslash",
        };
        object.add(&[0x6d, 1, 0, 0, 0x6e, 1, 0, 0]);
        object.add(text);
        object.add(b"-00\0");
        object
    }

    /// Add an array at the next aligned offset.
    fn add(&mut self, bytes: &[u8]) {
        self.data.resize(self.data.len().next_multiple_of(32), 0);
        let start = self.data.len();
        self.data.extend_from_slice(bytes);
        self.symbols.push((start, bytes.len(), OBJECT, 1));
    }

    /// Where the array with the text lies.
    pub(super) fn text(&self) -> Range<usize> {
        let (start, size, ..) = self.symbols[2];
        start..start + size
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        let (word, header, section) = if self.wide { (8, 64, 64) } else { (4, 52, 40) };
        let mut names = b"\0.rodata\0.rel\0.symtab\0.strtab\0".to_vec();
        let name = names.len() as u64;
        names.extend_from_slice(self.name);
        names.push(0);
        let mut data = vec![0; header];
        data[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1 + u8::from(self.wide), 1, 1]);
        put(&mut data, 16, 1, 2); // ET_REL
        put(&mut data, 18, if self.wide { self.machine } else { 3 }, 2);
        put(&mut data, 20, 1, 4);
        let mut parts = vec![(data.len(), self.data.len())];
        data.extend_from_slice(&self.data);

        // SHT_RELA with an addend, or SHT_REL without one.
        let entry = if self.wide { 24 } else { 8 };
        let start = data.len();
        data.resize(start + entry * self.relocations.len(), 0);
        for (i, &at) in self.relocations.iter().enumerate() {
            put(&mut data, start + entry * i, at as u64, word);
            put(&mut data, start + entry * i + word, self.kind, word);
        }
        parts.push((start, data.len() - start));

        let symbol = if self.wide { 24 } else { 16 };
        let start = data.len();
        data.resize(start + symbol * (1 + self.symbols.len()), 0);
        for (i, &(value, size, kind, section)) in self.symbols.iter().enumerate() {
            let at = start + symbol * (i + 1);
            let (value_at, size_at, info, index) = if self.wide {
                (8, 16, 4, 6)
            } else {
                (4, 8, 12, 14)
            };
            put(&mut data, at + value_at, value as u64, word);
            put(&mut data, at + size_at, size as u64, word);
            if i == 2 {
                put(&mut data, at, name, 4);
            }
            data[at + info] = kind;
            put(&mut data, at + index, section.into(), 2);
        }
        parts.push((start, data.len() - start));
        parts.push((data.len(), names.len()));
        data.extend_from_slice(&names);

        let table = data.len().next_multiple_of(8);
        data.resize(table + section * 5, 0);
        put(&mut data, 16 + 8 + 2 * word, table as u64, word);
        put(&mut data, header - 6, section as u64, 2);
        put(&mut data, header - 4, 5, 2);
        put(&mut data, header - 2, 4, 2);
        let (rel, rel_size) = if self.wide { (4, 24) } else { (9, 8) };
        for (i, (name, kind, flags, link, info, entry)) in [
            (1, 1, self.flags, 0, 0, 0),
            (9, rel, 0, 3, 1, rel_size),
            (14, 2, 0, 4, 1, symbol as u64),
            (22, 3, 0, 0, 0, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let at = table + section * (i + 1);
            put(&mut data, at, name, 4);
            put(&mut data, at + 4, kind, 4);
            put(&mut data, at + 8, flags, word);
            put(&mut data, at + 8 + 2 * word, parts[i].0 as u64, word);
            put(&mut data, at + 8 + 3 * word, parts[i].1 as u64, word);
            put(&mut data, at + 8 + 4 * word, link, 4);
            put(&mut data, at + 12 + 4 * word, info, 4);
            put(&mut data, at + 16 + 5 * word, entry, word);
        }
        data
    }

    pub(super) fn library(&self) -> Vec<u8> {
        gnu(&[("localtime.o", self.bytes())])
    }
}

#[track_caller]
pub(super) fn accepted(case: &str, make: impl Fn(&str) -> Object) {
    let input = private();
    let file = input.path().join("libtz.a");
    fs::write(&file, make(ROOT).library()).unwrap();
    let output = private();
    let report = relocate_trees(&[(source(), file)], output.path(), output.path())
        .unwrap_or_else(|error| panic!("{case}: {error}"));
    let path = &report.objects[0].path;
    // The same object with the new path, which has the same length.
    let expected = make(path.to_str().unwrap()).library();
    assert!(fs::read(path).unwrap() == expected, "{case}");
    report.verify_at(output.path()).unwrap();
}

#[test]
fn archive_arrays_are_rewritten_in_place() {
    accepted("ends in NUL", |path| {
        Object::new(&format!("{path}/share\0"))
    });
    accepted("no final NUL", |path| {
        Object::new(&format!("{path}/share/"))
    });
    accepted("ends with the name", Object::new);
    accepted("padded with NULs", |path| {
        Object::new(&format!("{path}\0\0\0\0\0\0\0\0"))
    });
    accepted("a list of paths", |path| {
        Object::new(&format!("{path}/lib/\0/usr/lib/\0{path}/libgcc/\0"))
    });
    accepted("32-bit", |path| Object {
        wide: false,
        ..Object::new(&format!("{path}/share\0"))
    });
    accepted("two names for one array", |path| {
        let mut object = Object::new(path);
        object.symbols.push(object.symbols[2]);
        object
    });
    accepted("two arrays", |path| {
        let mut object = Object::new(path);
        object.add(format!("{path}/lib:{path}/bin\0").as_bytes());
        object
    });
    for wide in [true, false] {
        accepted("a relocation in another table", |path| {
            let mut object = Object::new(path);
            object.wide = wide;
            object.relocations = vec![0, object.data.len() - 4];
            object
        });
    }
    // The bits, machine and types of relocations that write four bytes.
    for (wide, machine, kinds) in [
        (false, 3, &[1, 2, 9][..]),
        (true, 62, &[2, 4, 10, 11]),
        (true, 183, &[258, 261]),
    ] {
        for &kind in kinds {
            let make = |path: &str, before| {
                let mut object = Object::new(path);
                (object.wide, object.machine, object.kind) = (wide, machine, kind);
                object.relocations = vec![object.text().start - before];
                object
            };
            accepted("a four-byte relocation right before", |path| make(path, 4));
            refused("a four-byte relocation", make(ROOT, 3).library());
        }
    }
    accepted("symbols elsewhere", |path| {
        let mut object = Object::new(path);
        let text = object.text();
        object.symbols.push((text.start + 1, 8, FUNC, 2));
        object.symbols.push((text.start + 1, 8, OBJECT, 0));
        // SHN_ABS
        object.symbols.push((text.start + 1, 8, OBJECT, 0xfff1));
        object
    });
}

#[test]
fn archive_arrays_with_anything_else_are_refused() {
    let base = Object::new(&format!("{ROOT}/share\0"));
    let text = base.text();
    let case = |name: &str, change: &dyn Fn(&mut Object)| {
        let mut object = base.clone();
        change(&mut object);
        refused(name, object.library());
    };
    case("no symbol", &|o| {
        o.symbols.remove(2);
    });
    case("not an object", &|o| o.symbols[2].2 = FUNC);
    case("no type", &|o| o.symbols[2].2 = 0);
    case("no size", &|o| o.symbols[2].1 = 0);
    case("starts inside the path", &|o| {
        o.symbols[2].0 += 1;
        o.symbols[2].1 -= 1;
    });
    case("ends inside the name", &|o| o.symbols[2].1 = ROOT.len() - 1);
    case("past the section", &|o| o.symbols[2].1 = o.data.len());
    case("past any file", &|o| o.symbols[2].1 = usize::MAX);
    case("crosses two symbols", &|o| {
        o.symbols[2].1 = 20;
        o.symbols
            .push((text.start + 20, text.len() - 20, OBJECT, 1));
    });
    case("overlaps before", &|o| {
        o.symbols.push((text.start - 4, 8, OBJECT, 1));
    });
    case("overlaps after", &|o| {
        o.symbols.push((text.end - 4, 8, OBJECT, 1));
    });
    case("overlaps inside", &|o| {
        o.symbols.push((text.start + 4, 8, OBJECT, 1));
    });
    case("inside a larger one", &|o| {
        o.symbols.push((0, text.end, OBJECT, 1));
    });
    case("overlaps one that leaves the section", &|o| {
        o.symbols.push((text.start + 4, o.data.len(), OBJECT, 1));
    });
    case("overlaps one of any size", &|o| {
        o.symbols.push((text.start + 4, usize::MAX, OBJECT, 1));
    });
    case("a symbol of a missing section", &|o| {
        o.symbols.push((text.start + 4, 8, OBJECT, 99));
    });
    case("overlaps a function", &|o| {
        o.symbols.push((text.end - 4, 8, FUNC, 1));
    });
    for byte in [0, 1, 0x7f, 0xff] {
        case("not text", &|o| o.data[text.end - 3] = byte);
    }
    for (wide, before) in [(true, 7), (false, 3)] {
        for at in [
            text.start - before,
            text.start,
            text.start + 9,
            text.end - 1,
        ] {
            case("relocated", &|o| {
                o.wide = wide;
                o.relocations = vec![0, at];
            });
        }
    }
    // An eight-byte type, and one that is not known.
    for kind in [1, 0xfff] {
        case("relocated right before", &|o| {
            o.kind = kind;
            o.relocations = vec![text.start - 4];
        });
    }
    for flags in [0, 3, 6, 0x12, 0x22, 0x402, 0x802] {
        case("section flags", &|o| o.flags = flags);
    }
    case("a local array's first value", &|o| {
        o.name = b".L__const.open.name"
    });
    case("one of two", &|o| {
        o.add(ROOT.as_bytes());
        o.symbols.pop();
    });

    for list in [
        format!("{ROOT}/lib\0lib\0"),
        format!("lib\0{ROOT}/lib\0"),
        format!("{ROOT}/lib\0\0/usr/lib\0"),
        format!("{ROOT}/lib\0/usr/lib"),
        format!("{ROOT}/lib\0/\x01\0"),
        format!("{ROOT}/lib\0/usr/lib\0\x08\0"),
    ] {
        refused("not a list of paths", Object::new(&list).library());
    }

    // The next array continues a name that has no final NUL.
    let mut object = Object::new(ROOT);
    object.data.truncate(object.text().end);
    object.symbols.pop();
    object.symbols.push((object.data.len(), 4, OBJECT, 1));
    object.data.extend_from_slice(b"more");
    refused("the name goes on", object.library());
}

#[test]
fn archive_arrays_are_read_once() {
    const SECTIONS: usize = 30_000;
    let mut object = Object::new(&format!("{ROOT}{}\0", "/x".repeat(2 << 20)));
    object.relocations = vec![0; 1 << 17];
    let bytes = object.bytes();
    let field = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let table = field(40) as usize;
    let many = |kind: usize| {
        let mut data = bytes.clone();
        let header = &bytes[table + 64 * kind..table + 64 * (kind + 1)];
        data.extend_from_slice(&header.repeat(SECTIONS));
        put(&mut data, 60, 5 + SECTIONS as u64, 2);
        data
    };

    // Sections over the same bytes, each with a symbol for the array.
    let mut data = many(1);
    let symbols = table + 64 * 3;
    let array = field(symbols + 24) as usize + 24 * 3;
    let start = data.len();
    data.extend_from_slice(&bytes[array..array + 24].repeat(SECTIONS));
    for index in 0..SECTIONS {
        put(&mut data, start + 24 * index + 6, 5 + index as u64, 2);
    }
    put(&mut data, symbols + 24, start as u64, 8);
    put(&mut data, symbols + 32, 24 * SECTIONS as u64, 8);
    // Reading the text once per section would take over 100 GB of reads.
    refused("shared text", gnu(&[("many.o", data)]));

    // So would reading a table of relocations once per section.
    refused("shared relocations", gnu(&[("many.o", many(2))]));
}
