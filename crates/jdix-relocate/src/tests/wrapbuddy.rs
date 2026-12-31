//! Synthetic programs and files with the layout that wrap-buddy gives them.
use super::*;
use crate::binary::wrapbuddy;

const ENTRY: u64 = 0x40_1040;
const STUB: usize = 416;
const CODE: usize = 0x1040;
const LOADER: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-wrap-buddy-1.0.0";
const LIBC: &str = "/nix/store/cccccccccccccccccccccccccccccccc-glibc-2.44";
const PROGRAM: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-agent-1.0";

/// A program with the stub at its entry address, and without a dynamic linker.
fn program(machine: u16) -> Vec<u8> {
    let mut bytes = b"\x7fELF\x02\x01\x01".to_vec();
    bytes.resize(16, 0);
    for half in [2, machine] {
        bytes.extend(half.to_le_bytes());
    }
    bytes.extend(1_u32.to_le_bytes());
    for word in [ENTRY, 64, 0] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(0_u32.to_le_bytes());
    for half in [64_u16, 56, 3, 0, 0, 0] {
        bytes.extend(half.to_le_bytes());
    }
    // PT_PHDR, PT_NULL where the dynamic linker was, and PT_LOAD.
    let size = 0x1000;
    for (kind, flags, words) in [
        (6_u32, 4_u32, [64, 0x40_0040, 0x40_0040, 168, 168, 8]),
        (0, 4, [0x200, 0x40_0200, 0x40_0200, 28, 28, 1]),
        (1, 5, [0x1000, 0x40_1000, 0x40_1000, size, size, 0x1000]),
    ] {
        bytes.extend(kind.to_le_bytes());
        bytes.extend(flags.to_le_bytes());
        for word in words {
            bytes.extend((word as u64).to_le_bytes());
        }
    }
    bytes.resize(CODE, 0);
    bytes.resize(CODE + 320, 0x90);
    bytes.extend(format!("{LOADER}/lib/wrap-buddy/loader.bin").bytes());
    bytes.resize(CODE + STUB, 0);
    bytes.resize(0x2000, 0xcc);
    bytes
}

#[derive(Clone)]
struct Config {
    entry: u64,
    linker: String,
    libraries: String,
    code: Vec<u8>,
    needed: Vec<u8>,
}

impl Config {
    fn new() -> Self {
        Self {
            entry: ENTRY,
            linker: format!("{LIBC}/lib/ld-linux-x86-64.so.2"),
            libraries: format!("{LIBC}/lib:$ORIGIN/../lib:{PROGRAM}/lib"),
            code: (0..STUB).map(|n| n as u8).collect(),
            needed: b"libstdc++.so.6\0libm.so.6\0".to_vec(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = self.entry.to_le_bytes().to_vec();
        bytes.extend((self.code.len() as u64).to_le_bytes());
        for len in [self.linker.len() + 1, self.libraries.len() + 1] {
            bytes.extend((len as u16).to_le_bytes());
        }
        bytes.extend((self.needed.len() as u16).to_le_bytes());
        for text in [&self.linker, &self.libraries] {
            bytes.extend(text.bytes());
            bytes.push(0);
        }
        bytes.extend(&self.code);
        bytes.extend(&self.needed);
        bytes
    }
}

fn objects() -> Vec<StoreObject> {
    [PROGRAM, LOADER, LIBC]
        .map(|path| StoreObject {
            store_path: path.into(),
            nar_hash: format!("sha256:{}", "0".repeat(52)),
        })
        .into()
}

/// The three objects, with `program` and `config` under these names.
fn extracted(files: &[(&str, &[u8])]) -> Temp {
    let source = private();
    for object in &objects() {
        let root = input(source.path(), object);
        fs::create_dir_all(root.join("bin")).unwrap();
        if object.store_path == PROGRAM {
            for (name, bytes) in files {
                fs::write(root.join("bin").join(name), bytes).unwrap();
            }
        }
    }
    source
}

fn relocated(files: &[(&str, &[u8])]) -> std::io::Result<(Temp, PathBuf)> {
    let source = extracted(files);
    let prefix = private();
    let objects = objects();
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
    report.verify_at(prefix.path()).unwrap();
    let verified = crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap();
    assert_eq!(verified, report);
    let bin = report.objects[0].path.join("bin");
    Ok((prefix, bin))
}

fn assert_refused(files: &[(&str, &[u8])], what: &str) {
    match relocated(files) {
        Ok(_) => panic!("{what} was accepted"),
        Err(error) => {
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
            let text = "store reference in an unsupported binary format";
            assert!(error.to_string().contains(text), "{what}: {error}");
        }
    }
}

#[test]
fn both_paths_are_rewritten_and_nothing_else() {
    for (machine, name) in [(62, "agent"), (183, ".agent-wrapped")] {
        let config = Config::new();
        let file = format!(".{name}.wrapbuddy");
        let before = config.bytes();
        let files: [(&str, &[u8]); 2] = [(name, &program(machine)), (&file, &before)];
        let (prefix, bin) = relocated(&files).unwrap();
        let after = fs::read(bin.join(&file)).unwrap();
        assert_eq!(after.len(), before.len());
        let texts = 22..22 + config.linker.len() + config.libraries.len() + 2;
        assert_eq!(after[..texts.start], before[..texts.start]);
        assert_eq!(after[texts.end..], before[texts.end..]);

        let texts = std::str::from_utf8(&after[texts]).unwrap();
        let root = prefix.path().to_str().unwrap();
        let mut texts = texts.split_terminator('\0');
        let linker = texts.next().unwrap();
        assert!(linker.starts_with(root) && linker.ends_with("/lib/ld-linux-x86-64.so.2"));
        let libraries: Vec<_> = texts.next().unwrap().split(':').collect();
        assert_eq!(libraries.len(), 3);
        assert_eq!(libraries[1], "$ORIGIN/../lib");
        // They lead to the objects.
        for (path, object) in [(libraries[0], LIBC), (libraries[2], PROGRAM)] {
            let real = Path::new(path).parent().unwrap().canonicalize().unwrap();
            let name = real.file_name().unwrap().to_str().unwrap();
            assert!(name.ends_with(&object[object.len() - 4..]), "{path} {name}");
        }

        let program = fs::read(bin.join(name)).unwrap();
        let stub = &program[CODE..CODE + STUB];
        let path = stub[320..].split(|b| *b == 0).next().unwrap();
        assert!(path.starts_with(root.as_bytes()) && path.ends_with(b"/loader.bin"));
    }
}

/// What wrap-buddy writes without other libraries to load, and by hand without any.
#[test]
fn texts_can_be_empty() {
    let mut config = Config::new();
    config.needed.clear();
    let agent = program(62);
    relocated(&[("agent", &agent), (".agent.wrapbuddy", &config.bytes())]).unwrap();
    config.libraries.clear();
    relocated(&[("agent", &agent), (".agent.wrapbuddy", &config.bytes())]).unwrap();
}

#[test]
fn a_file_with_another_layout_is_refused() {
    let agent = program(62);
    let refused = |bytes: &[u8], what: &str| {
        assert_refused(&[("agent", &agent), (".agent.wrapbuddy", bytes)], what);
    };
    type Change = fn(&mut Config);
    let changes: [(&str, Change); 14] = [
        ("another entry", |c| c.entry += 16),
        ("no code", |c| c.code.clear()),
        ("an odd size", |c| c.code.push(0)),
        ("too much code", |c| c.code.resize(4112, 0)),
        ("a store path in the code", |c| {
            c.code[16..16 + LIBC.len()].copy_from_slice(LIBC.as_bytes());
        }),
        ("a relative linker", |c| c.linker = format!("x{}", c.linker)),
        ("two linkers", |c| c.linker = format!("{LIBC}/a:{LIBC}/b")),
        ("a NUL in the linker", |c| c.linker.push('\0')),
        ("a store path within a path", |c| {
            c.libraries = format!("/opt{LIBC}/lib");
        }),
        ("two store paths in one", |c| {
            c.libraries = format!("{LIBC}{LIBC}");
        }),
        ("an empty directory", |c| c.libraries.push(':')),
        ("a control character", |c| c.libraries.push('\n')),
        ("a name without an end", |c| c.needed.push(b'x')),
        ("a store path as a name", |c| {
            c.needed.extend(format!("{LIBC}/lib/libm.so.6\0").bytes());
        }),
    ];
    for (what, change) in changes {
        let mut config = Config::new();
        change(&mut config);
        refused(&config.bytes(), what);
    }
    let bytes = Config::new().bytes();
    refused(&bytes[..bytes.len() - 1], "a cut file");
    refused(&[&bytes[..], b"\0"].concat(), "a longer file");
    // Each size in the header.
    for at in [8, 16, 18, 20] {
        let mut bytes = bytes.clone();
        bytes[at] ^= 16;
        refused(&bytes, &format!("another size at {at}"));
    }
    refused(&then_zip(bytes), "an archive");
}

/// Each part is sound alone, and a store path goes over the border of two.
#[test]
fn a_store_path_across_two_parts_is_refused() {
    let agent = program(62);
    let refused = |config: &Config, what: &str| {
        let bytes = config.bytes();
        assert!(crate::paths::next_reference(&bytes, 0).is_some());
        assert_refused(&[("agent", &agent), (".agent.wrapbuddy", &bytes)], what);
    };
    let (store, name) = LIBC.split_at("/nix/store/".len());

    let mut config = Config::new();
    config.code[STUB - store.len()..].copy_from_slice(store.as_bytes());
    config.needed = format!("{name}\0").into_bytes();
    refused(&config, "a path from the code to the names");

    // The last two sizes of the header are the text `/nix`.
    let mut config = Config::new();
    let [libraries, needed] = [*b"/n", *b"ix"].map(|size| usize::from(u16::from_le_bytes(size)));
    config.linker = LIBC["/nix".len()..].into();
    config.libraries = format!("{LIBC}/");
    let rest = libraries - 1 - config.libraries.len();
    config.libraries.push_str(&"x".repeat(rest));
    config.needed = [&vec![b'x'; needed - 1][..], b"\0"].concat();
    assert!(config.bytes()[18..].starts_with(LIBC.as_bytes()));
    refused(&config, "a path from the header to the linker");
}

/// The loader puts the original code back, and only then is there a whole store path. The
/// program and the file have a part of it each.
#[test]
fn a_store_path_across_the_original_code_is_refused() {
    let path = LIBC.as_bytes();
    let whole = |bytes: &[u8]| crate::paths::next_reference(bytes, 0).is_some();
    let files = |cut: usize, starts_in_code: bool| {
        let (mut agent, mut config) = (program(62), Config::new());
        let (first, last) = path.split_at(cut);
        if starts_in_code {
            config.code[STUB - cut..].copy_from_slice(first);
            agent[CODE + STUB..CODE + STUB + last.len()].copy_from_slice(last);
        } else {
            agent[CODE - cut..CODE].copy_from_slice(first);
            config.code[..last.len()].copy_from_slice(last);
        }
        (agent, config)
    };
    for starts_in_code in [false, true] {
        for cut in [1, 5, 11, 20, 43, 44, path.len() - 1] {
            let (agent, config) = files(cut, starts_in_code);
            let what = format!("{cut} bytes first, in the code: {starts_in_code}");
            // Up to here no file has a path, so no other check could find it.
            if cut < 45 {
                assert!(!whole(&config.code) && !whole(&agent[CODE - 64..CODE]));
                assert!(!whole(&agent[CODE + STUB..]), "{what}");
            }
            let config = config.bytes();
            let files: [(&str, &[u8]); 2] = [("agent", &agent), (".agent.wrapbuddy", &config)];
            match relocated(&files) {
                Ok(_) => panic!("{what} was accepted"),
                Err(e) => assert_eq!(e.kind(), ErrorKind::Unsupported, "{what}: {e}"),
            }
        }
    }

    // One that ends right before the code, or starts right after it, is the program's own.
    let mut agent = program(62);
    let end = format!("{LIBC}/lib\0");
    agent[CODE - end.len()..CODE].copy_from_slice(end.as_bytes());
    agent[CODE + STUB..CODE + STUB + end.len()].copy_from_slice(end.as_bytes());
    let config = Config::new().bytes();
    let (prefix, bin) = relocated(&[("agent", &agent), (".agent.wrapbuddy", &config)]).unwrap();
    let agent = fs::read(bin.join("agent")).unwrap();
    let root = prefix.path().to_str().unwrap().as_bytes();
    assert!(agent[CODE - end.len()..].starts_with(root));
    assert!(agent[CODE + STUB..].starts_with(root));

    // A program that ends with the stub has nothing after it.
    let mut agent = program(62);
    agent.truncate(CODE + STUB);
    for at in [208, 216] {
        agent[at..at + 8].copy_from_slice(&(0x40 + STUB as u64).to_le_bytes());
    }
    relocated(&[("agent", &agent), (".agent.wrapbuddy", &config)]).unwrap();
}

#[test]
fn a_file_without_its_program_is_refused() {
    let config = Config::new().bytes();
    let good = program(62);
    let file = (".agent.wrapbuddy", &config[..]);
    assert_refused(&[file], "a missing program");
    assert_refused(&[("other", &good), file], "a program with another name");
    for name in [
        "agent.wrapbuddy",
        "..wrapbuddy.x",
        ".wrapbuddy",
        ".agent.conf",
    ] {
        assert_refused(&[("agent", &good), (name, &config)], name);
    }
    let refused = |what: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let mut agent = good.clone();
        change(&mut agent);
        assert_refused(&[("agent", &agent), file], what);
    };
    refused("a cut program", &|p| p.truncate(CODE + 100));
    refused("a cut header", &|p| p.truncate(40));
    refused("no program", &|p| p[0] = b'#');
    refused("another machine", &|p| p[18] = 243);
    refused("a dynamic linker", &|p| p[120] = 3);
    refused("code that does not run", &|p| p[180] = 4);
    refused("code that is not loaded", &|p| p[176] = 4);
    refused("a segment that ends in the stub", &|p| {
        p[208..216].copy_from_slice(&0x100_u64.to_le_bytes());
    });
    refused("a stub without a loader", &|p| {
        p[CODE + 320..CODE + STUB].fill(0);
    });
    refused("a stub with another path", &|p| {
        let end = CODE + 320 + LOADER.len() + "/lib/wrap-buddy/loader".len();
        p[end] = b'-';
    });
}

/// Not followed, as it can lead anywhere.
#[test]
fn a_link_is_not_the_program() {
    let source = extracted(&[
        ("real", &program(62)),
        (".agent.wrapbuddy", &Config::new().bytes()),
    ]);
    let bin = input(source.path(), &objects()[0]).join("bin");
    symlink("real", bin.join("agent")).unwrap();
    let prefix = private();
    let error = relocate(source.path(), prefix.path(), prefix.path(), &objects()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

/// Text stays text, whatever its name.
#[test]
fn a_text_with_the_name_is_rewritten_as_before() {
    let text = format!("see {LIBC}/lib\n");
    let (prefix, bin) = relocated(&[(".agent.wrapbuddy", text.as_bytes())]).unwrap();
    let text = fs::read_to_string(bin.join(".agent.wrapbuddy")).unwrap();
    assert!(text.contains(prefix.path().to_str().unwrap()));
}

/// Nothing to change, so nothing is checked: what the file can be with relative paths.
#[test]
fn a_file_without_store_paths_stays() {
    let mut config = Config::new();
    config.linker = "../lib/ld-linux-x86-64.so.2".into();
    config.libraries = "$ORIGIN/../lib".into();
    let bytes = config.bytes();
    let (_prefix, bin) = relocated(&[(".agent.wrapbuddy", &bytes)]).unwrap();
    assert_eq!(fs::read(bin.join(".agent.wrapbuddy")).unwrap(), bytes);
}

#[test]
fn any_bytes_are_read_without_a_panic() {
    let source = extracted(&[("agent", &program(62))]);
    let file = input(source.path(), &objects()[0]).join("bin/.agent.wrapbuddy");
    let paths = Paths::new(Path::new("/tmp/prefix-for-a-test"), &objects()).unwrap();
    let good = Config::new().bytes();
    for at in 0..good.len() {
        for value in [0, 1, 0x7f, 0xff] {
            let mut bytes = good.clone();
            bytes[at] = value;
            let _ = wrapbuddy::rewrite(&file, &mut bytes, &paths).unwrap();
            assert_eq!(bytes.len(), good.len());
        }
        let _ = wrapbuddy::rewrite(&file, &mut good[..at].to_vec(), &paths).unwrap();
    }
}

/// The code that wrap-buddy makes the stubs from, in its own object.
#[test]
fn only_the_template_of_the_stub_is_rewritten() {
    let relocated = |path: &str, bytes: &[u8], loader: &str| {
        let source = private();
        let objects = objects();
        for object in &objects {
            let folder = input(source.path(), object).join("lib/wrap-buddy");
            fs::create_dir_all(folder.join("lib/wrap-buddy")).unwrap();
        }
        let own = input(source.path(), &objects[1]);
        for folder in ["lib/wrap-buddy", "lib/wrap-buddy/lib/wrap-buddy"] {
            fs::write(own.join(folder).join(loader), "").unwrap();
        }
        fs::write(own.join(path), bytes).unwrap();
        let prefix = private();
        let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
        report.verify_at(prefix.path()).unwrap();
        fs::read(report.objects[1].path.join(path))
    };
    let code = [&[0x90; 319][..], b"\0"].concat();
    let file = |end: &str| [&code, end.as_bytes()].concat();
    let own = |name: &str| file(&format!("{LOADER}/lib/wrap-buddy/{name}\0"));
    for (name, loader) in [("stub.bin", "loader.bin"), ("stub32.bin", "loader32.bin")] {
        let (before, path) = (own(loader), format!("lib/wrap-buddy/{name}"));
        let after = relocated(&path, &before, loader).unwrap();
        assert_eq!(after.len(), before.len());
        assert!(after.starts_with(&code) && !after[code.len()..].starts_with(b"/nix/store/"));
        assert!(after.ends_with(format!("/lib/wrap-buddy/{loader}\0").as_bytes()));
    }
    let (stub, good) = ("lib/wrap-buddy/stub.bin", own("loader.bin"));
    let programs = [
        *b"\x7fELF\x02\x01\x01\0",
        // Mach-O in 64 and 32 bits, and universal files, in both byte orders.
        *b"\xcf\xfa\xed\xfe\x07\0\0\x01",
        *b"\xfe\xed\xfa\xcf\x01\0\0\x07",
        *b"\xce\xfa\xed\xfe\x07\0\0\0",
        *b"\xfe\xed\xfa\xce\0\0\0\x07",
        *b"\xca\xfe\xba\xbe\0\0\0\x01",
        *b"\xbe\xba\xfe\xca\x01\0\0\0",
        *b"\xca\xfe\xba\xbf\0\0\0\x01",
        *b"\xbf\xba\xfe\xca\x01\0\0\0",
    ]
    .map(|head| [&head[..], &good].concat());
    let second = [LIBC.as_bytes(), b"\0", &good].concat();
    // The limit is for the whole file.
    let most = [&vec![0x90; 4096 - good.len()][..], &good].concat();
    assert_eq!(relocated(stub, &most, "loader.bin").unwrap().len(), 4096);
    let long = [&[0x90][..], &most].concat();
    for (what, path, bytes, loader) in [
        (
            "another name",
            "lib/wrap-buddy/stub2.bin",
            good.clone(),
            "loader.bin",
        ),
        (
            "another directory",
            "lib/stub.bin",
            good.clone(),
            "loader.bin",
        ),
        ("no loader", stub, good.clone(), "other.bin"),
        ("another loader", stub, own("loader32.bin"), "loader.bin"),
        (
            "a deeper directory",
            "lib/wrap-buddy/lib/wrap-buddy/stub.bin",
            good.clone(),
            "loader.bin",
        ),
        (
            "a loader elsewhere",
            stub,
            file(&format!("{LIBC}/lib/wrap-buddy/loader.bin\0")),
            "loader.bin",
        ),
        (
            "no end",
            stub,
            good[..good.len() - 1].to_vec(),
            "loader.bin",
        ),
        (
            "more after it",
            stub,
            [&good[..], b"\0"].concat(),
            "loader.bin",
        ),
        ("two paths", stub, second, "loader.bin"),
        ("too much code", stub, long, "loader.bin"),
    ] {
        let error = relocated(path, &bytes, loader).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
    }
    // Their own checks refuse them, with the same error whatever the name of the file.
    for bytes in programs {
        let [error, other] = [stub, "lib/wrap-buddy/other.bin"]
            .map(|path| relocated(path, &bytes, "loader.bin").unwrap_err());
        assert_eq!(error.kind(), other.kind());
        let [error, other] = [error, other].map(|e| e.to_string());
        let end = |text: &str| text.rsplit(".bin: ").next().unwrap().to_owned();
        assert_eq!(end(&error), end(&other));
    }
}

/// Not followed, as it can lead anywhere.
#[test]
fn a_link_is_not_the_loader_of_the_stub() {
    let source = private();
    let objects = objects();
    for object in &objects {
        fs::create_dir_all(input(source.path(), object).join("lib/wrap-buddy")).unwrap();
    }
    let folder = input(source.path(), &objects[1]).join("lib/wrap-buddy");
    let stub = format!("\u{1}\0{LOADER}/lib/wrap-buddy/loader.bin\0");
    fs::write(folder.join("stub.bin"), stub).unwrap();
    fs::write(folder.join("real.bin"), "").unwrap();
    symlink("real.bin", folder.join("loader.bin")).unwrap();
    let prefix = private();
    let error = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}
