//! The copy of the resource directory in `libclangDriver.a` of Clang 21, and
//! forms that differ from it.
use super::archive::{ROOT, source};
use super::gnu_archive::{elf, gnu, put, refused};
use super::{Paths, Report, binary, private};

const NAMES: &[u8] = b"\0.text\0.rodata.cst16\0.rela.text\0.symtab\0.data\0.strtab\0";
const MEMBER: &str = "Driver.cpp.o";
const FUNCTION: &str = "_ZN5clang6driver6Driver16GetResourcesPathB5cxx11EN4llvm9StringRefE";

/// An object with a function that copies texts from constants.
#[derive(Clone, Default)]
struct Object {
    code: Vec<u8>,
    constants: Vec<u8>,
    /// Each field in the code, the type of its relocation and the constant.
    uses: Vec<(usize, u64, usize)>,
    data: Vec<u8>,
    /// The function with the code, and how many bytes come after its end.
    function: &'static str,
    outside: usize,
    /// How many bytes of the constants come after the end of their section.
    beyond: usize,
    /// More symbols for the function, and how long the end of its name is.
    symbols: (usize, usize),
    /// The start and size of another function in the code.
    other: Option<(usize, usize)>,
    /// Headers for one more section: their type, flags and number, and what
    /// it holds.
    repeated: (u64, u64, usize, Vec<u8>),
}

impl Object {
    fn code(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// An instruction that uses the constant at `at`.
    fn constant(&mut self, instruction: &[u8], at: usize) {
        self.code(instruction);
        self.uses.push((self.code.len(), 2, at));
        self.code(&[0; 4]);
    }

    /// Copy `text` as GCC does.
    fn copy(&mut self, text: &str) {
        let mut starts: Vec<_> = (0..text.len() - 15).step_by(16).collect();
        if !text.len().is_multiple_of(16) {
            starts.push(text.len() - 16);
        }
        for at in starts {
            let constant = self.constants.len();
            self.constants
                .extend_from_slice(&text.as_bytes()[at..at + 16]);
            self.constant(&[0x66, 0x0f, 0x6f, 0x05], constant); // movdqa _(%rip),%xmm0
            if at == 0 {
                self.code(&[0x48, 0x03, 0x85, 0x30, 0xff, 0xff, 0xff]); // add -0xd0(%rbp),%rax
                self.code(&[0x0f, 0x11, 0x00]); // movups %xmm0,(%rax)
            } else {
                self.code(&[0x0f, 0x11, 0x40, u8::try_from(at).unwrap()]);
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut rela = Vec::new();
        for &(field, kind, constant) in &self.uses {
            rela.extend_from_slice(&(field as u64).to_le_bytes());
            rela.extend_from_slice(&(1 << 32 | kind).to_le_bytes());
            rela.extend_from_slice(&(constant as i64 - 4).to_le_bytes());
        }
        let mut names = NAMES.to_vec();
        names.extend_from_slice(self.function.as_bytes());
        names.resize(names.len() + self.symbols.1, b'x');
        names.push(0);
        let mut symbols = vec![0; 72];
        symbols[28] = 3; // STT_SECTION
        symbols[30] = 2; // of the constants
        put(&mut symbols, 48, NAMES.len() as u64, 4);
        symbols[52] = 0x12; // STB_GLOBAL and STT_FUNC
        symbols[54] = 1; // of the code
        put(&mut symbols, 64, (self.code.len() - self.outside) as u64, 8);
        symbols.extend(symbols[48..].repeat(self.symbols.0));
        if let Some((start, size)) = self.other {
            let mut other = symbols[48..72].to_vec();
            put(&mut other, 0, 0, 4); // no name
            put(&mut other, 8, start as u64, 8);
            put(&mut other, 16, size as u64, 8);
            symbols.extend(other);
        }
        let mut bytes = vec![0; 64];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        let mut table = vec![0; 64];
        for (i, (name, kind, flags, content, link, info, entry)) in [
            (1, 1, 6, &self.code[..], 0, 0, 0),
            (7, 1, 0x12, &self.constants, 0, 0, 16),
            (21, 4, 0x40, &rela, 4, 1, 24),
            (32, 2, 0, &symbols, 6, 2, 24),
            (40, 1, 3, &self.data, 0, 0, 0),
            (46, 3, 0, &names, 0, 0, 0),
        ]
        .into_iter()
        .enumerate()
        {
            bytes.resize(bytes.len().next_multiple_of(16), 0);
            table.resize(64 * (i + 2), 0);
            let header = &mut table[64 * (i + 1)..];
            put(header, 0, name, 4);
            put(header, 4, kind, 4);
            put(header, 8, flags, 8);
            put(header, 24, bytes.len() as u64, 8);
            let beyond = if i == 1 { self.beyond } else { 0 };
            put(header, 32, (content.len() - beyond) as u64, 8);
            put(header, 40, link, 4);
            put(header, 44, info, 4);
            put(header, 56, entry, 8);
            bytes.extend_from_slice(content);
        }
        bytes.resize(bytes.len().next_multiple_of(16), 0);
        let (kind, flags, count, content) = &self.repeated;
        for _ in 0..*count {
            let mut header = [0; 64];
            for (at, value, width) in [
                (0, 40, 4),
                (4, *kind, 4),
                (8, *flags, 8),
                (24, bytes.len() as u64, 8),
                (32, content.len() as u64, 8),
                (40, 4, 4),
                (44, 1, 4),
                (56, 24, 8),
            ] {
                put(&mut header, at, value, width);
            }
            table.extend_from_slice(&header);
        }
        bytes.extend_from_slice(content);
        bytes.resize(bytes.len().next_multiple_of(16), 0);
        for (at, value, width) in [
            (16, 1, 2),  // ET_REL
            (18, 62, 2), // EM_X86_64
            (20, 1, 4),
            (40, bytes.len() as u64, 8),
            (52, 64, 2),
            (58, 64, 2),
            (60, 7 + *count as u64, 2),
            (62, 6, 2),
        ] {
            put(&mut bytes, at, value, width);
        }
        bytes.extend_from_slice(&table);
        bytes
    }

    fn library(&self) -> Vec<u8> {
        gnu(&[(MEMBER, self.bytes())])
    }
}

fn with(text: &str) -> Object {
    let mut object = Object {
        function: FUNCTION,
        ..Object::default()
    };
    // Another text of the same function.
    object.constants.extend_from_slice(b"ignore_denormals");
    object.constant(&[0x66, 0x0f, 0x6f, 0x05], 0);
    object.code(&[0x4c, 0x89, 0xad, 0x30, 0xff, 0xff, 0xff]); // mov %r13,-0xd0(%rbp)
    object.copy(text);
    object
}

fn resource_dir(root: &str) -> String {
    format!("{root}/lib/clang/21")
}

/// Check that `make` of the old path becomes `make` of the new one.
#[track_caller]
fn accepted(make: impl Fn(&str) -> Vec<u8>) {
    let mut bytes = make(ROOT);
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let new = paths.by_source[ROOT].to_str().unwrap();
    let changed = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(!changed, "nothing is left to sign");
    assert!(bytes == make(new));
}

#[test]
fn the_resource_directory_of_clang_is_rewritten() {
    // The last constant starts at every place, also inside the store name.
    for digits in 1..=20 {
        let version = &"12345678901234567890"[..digits];
        accepted(|root| with(&format!("{root}/lib/clang/{version}")).library());
    }
    // Each function in its own member, after others with and without a path.
    accepted(|root| {
        let mut moved = with(&resource_dir(root));
        moved.function = "_ZN5clang16GetResourcesPathB5cxx11EN4llvm9StringRefE";
        let mut cold = with(&resource_dir(root));
        cold.function = "_ZN5clang6driver6Driver16GetResourcesPathEN4llvm9StringRefES3_.cold";
        gnu(&[
            ("Tool.cpp.o", with("no store path is in here").bytes()),
            ("Strings.cpp.o", elf(root, b"")),
            (MEMBER, cold.bytes()),
            ("OptionUtils.cpp.o", moved.bytes()),
            ("Last.cpp.o", elf(root, b"")),
        ])
    });
}

#[test]
fn any_other_function_or_member_is_refused() {
    let object = with(&resource_dir(ROOT));
    for function in [
        "",
        "main",
        "_ZN5clang6driver6Driver17GetResourcesPathsEv",
        "_ZN5other6driver6Driver16GetResourcesPathEv",
        "_ZN5clang16GetResourcesPathB5cxx11EN4llvm9StringRefE",
    ] {
        let object = Object {
            function,
            ..object.clone()
        };
        refused(function, object.library());
    }
    refused("another member", gnu(&[("Other.cpp.o", object.bytes())]));
    refused("no archive", object.bytes());
    let outside = Object {
        outside: object.code.len() - 20,
        ..object.clone()
    };
    refused("code after the function", outside.library());
}

#[test]
fn any_other_form_of_the_copy_is_refused() {
    let text = resource_dir(ROOT);
    let object = with(&text);
    let refuse = |case: &str, change: &dyn Fn(&mut Object)| {
        let mut object = object.clone();
        change(&mut object);
        refused(case, object.library());
    };
    // The uses of the text, after the one of the other text.
    refuse("a comparison", &|o| {
        o.constant(&[0x66, 0x0f, 0x74, 0x05], 32); // pcmpeqb
    });
    refuse("an address", &|o| o.constant(&[0x48, 0x8d, 0x05], 16)); // lea
    refuse("a second copy", &|o| {
        o.constant(&[0x66, 0x0f, 0x6f, 0x05], 16);
    });
    refuse("a constant from its middle", &|o| {
        o.constant(&[0x66, 0x0f, 0x6f, 0x05], 40);
    });
    refuse("another relocation", &|o| o.uses[2].1 = 9);
    refuse("another first constant", &|o| {
        o.uses[0].2 = 16;
        o.uses[1].2 = 0;
    });
    let second = object.uses[2].0;
    for (case, at) in [
        ("another load", second - 1),
        ("another store", second + 5),
        ("another register", second + 6),
        ("a gap", second + 7),
        ("another address", object.uses[1].0 + 6),
        ("a first store with a distance", object.uses[1].0 + 13),
    ] {
        refuse(case, &|o| o.code[at] += 1);
    }
    refuse("a last constant stored elsewhere", &|o| {
        let last = o.uses.last().unwrap().0 - 4;
        o.code.splice(last..last, [0x90]);
        o.uses.last_mut().unwrap().0 += 1;
    });
    refuse("other bytes where constants overlap", &|o| {
        let last = o.constants.len() - 16;
        o.constants[last] ^= 1;
    });
    refuse("a piece of the hash in the code", &|o| {
        o.code(&ROOT.as_bytes()[14..18]);
    });
    refuse("a piece of the store directory in data", &|o| {
        o.data = b"/sto".to_vec();
    });
    refuse("a constant that nothing uses", &|o| {
        o.constants.extend_from_slice(&ROOT.as_bytes()[16..32]);
    });
    for text in [
        format!("{ROOT}/lib/clang/"),
        format!("{ROOT}/lib/clang/21/include"),
        format!("{ROOT}/lib/clangs/21"),
        format!("-L{ROOT}/lib/clang/21"),
        format!("{ROOT}-{ROOT}/lib/clang/21"),
        format!("{ROOT}/lib/plugins"),
        ROOT.to_owned(),
    ] {
        refused(&text, with(&text).library());
    }
}

#[test]
fn a_constant_outside_an_entry_of_its_section_is_refused() {
    let object = with(&resource_dir(ROOT));
    for (padding, beyond) in [(15, 15), (1, 1), (8, 0)] {
        let mut object = object.clone();
        let last = object.constants.len() - 16;
        object.constants.splice(last..last, vec![0; padding]);
        if beyond == 0 {
            object.constants.resize(last + 32, 0);
        }
        object.uses.last_mut().unwrap().2 = last + padding;
        object.beyond = beyond;
        let case = format!("{padding} {beyond}");
        refused(&case, object.library());
    }
}

#[test]
fn a_path_that_leaves_the_section_is_refused() {
    for inside in 1..16 {
        let mut object = with(&resource_dir(ROOT));
        object
            .constants
            .resize(object.constants.len() + 16 - inside, 0);
        object.constants.extend_from_slice(ROOT.as_bytes());
        object.constants.push(0);
        object.beyond = ROOT.len() + 1 - inside;
        let case = format!("{inside} bytes");
        refused(&case, object.library());
    }
}

#[test]
fn work_that_grows_faster_than_the_object_is_refused() {
    let object = with(&resource_dir(ROOT));
    // What takes no more than one pass is no reason to refuse.
    for (symbols, repeated) in [
        ((1, 100), (4, 0x40, 1, vec![0; 2400])),
        ((0, 4096), (1, 2, 1, vec![0; 2400])),
    ] {
        let object = Object {
            symbols,
            repeated,
            ..object.clone()
        };
        let mut bytes = object.library();
        let prefix = private();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    }
    for (case, symbols, repeated) in [
        ("symbols that share a name", (20, 4096), (0, 0, 0, vec![])),
        ("headers of one table", (0, 0), (4, 0x40, 40, vec![0; 2400])),
        (
            "headers of the same data",
            (0, 0),
            (1, 2, 40, vec![0; 2400]),
        ),
    ] {
        let object = Object {
            symbols,
            repeated,
            ..object.clone()
        };
        refused(case, object.library());
    }
}

#[test]
fn a_copy_that_leaves_the_function_is_refused() {
    let object = with(&resource_dir(ROOT));
    let end = object.code.len();
    let start = object.uses[1].0 - 4;
    accepted(|root| {
        let mut object = with(&resource_dir(root));
        object.code.push(0xc3);
        object.outside = 1;
        object.other = Some((end, 1));
        object.library()
    });
    for outside in 1..=4 {
        let object = Object {
            outside,
            ..object.clone()
        };
        refused("the last store", object.library());
    }
    for other in [(end - 4, 4), (end - 1, 0), (0, start + 1), (start + 9, 1)] {
        let object = Object {
            other: Some(other),
            ..object.clone()
        };
        refused("another function", object.library());
    }
}

#[test]
fn another_relocation_of_the_copy_is_refused() {
    let object = with(&resource_dir(ROOT));
    let start = object.uses[1].0 - 4;
    // One without a symbol, which writes four bytes.
    let relocated = |root: &str, at: usize| {
        let mut entry = vec![0; 24];
        put(&mut entry, 0, at as u64, 8);
        put(&mut entry, 8, 2, 8);
        Object {
            repeated: (4, 0x40, 1, entry),
            ..with(&resource_dir(root))
        }
        .library()
    };
    let end = object.code.len();
    accepted(|root| relocated(root, start - 4));
    accepted(|root| relocated(root, end));
    for at in start - 3..end {
        refused("another relocation", relocated(ROOT, at));
    }
}
