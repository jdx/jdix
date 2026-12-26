//! The compiled packages of Go 1.16 to 1.19, built from the layout of their
//! object files, with no compiler output.
use super::archive::{ROOT, member, source};
use super::bitcode;
use super::gnu_archive::{elf, gnu, refused};
use super::large::{object_with, relocated};
use super::{Paths, Report, binary, private};
use crate::tree;
use proptest::prelude::*;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

/// Numbers of packages that stand for a table of the object itself.
const OWN: u32 = i32::MAX as u32 - 4;
const HASHED: u32 = OWN + 2;
/// The tables of symbols with data, in their order.
const SYMBOLS: usize = 0;
const SHORT: usize = 1;
const CONSTANTS: usize = 2;
const OTHERS: usize = 3;

#[derive(Clone, Debug)]
struct Symbol {
    name: Vec<u8>,
    kind: u8,
    size: usize,
    data: Vec<u8>,
    /// Offset, addend, package and symbol.
    relocations: Vec<(u32, u64, u32, u32)>,
}

/// An archive of the package `mime`, `net` or the like.
#[derive(Clone, Debug)]
struct Package {
    /// The minor version of Go.
    go: u8,
    exports: Vec<u8>,
    directives: String,
    symbols: [Vec<Symbol>; 4],
    /// Of the constants, if not the right ones.
    hashes: Option<Vec<u8>>,
    /// More names of referenced symbols.
    names: Vec<Vec<u8>>,
    /// Names that are ranges of the strings: start and length.
    ranges: Vec<(usize, usize)>,
    /// Further members.
    members: Vec<(&'static str, Vec<u8>)>,
}

fn constant(text: &str) -> Symbol {
    Symbol {
        name: format!("go.string.\"{text}\"").into_bytes(),
        kind: 2,
        size: text.len(),
        data: text.into(),
        relocations: Vec::new(),
    }
}

fn hash(go: u8, symbol: &Symbol) -> Vec<u8> {
    let mut bytes = (symbol.size as u64).to_le_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(&symbol.data);
    if go < 19 {
        Sha1::digest(&bytes).to_vec()
    } else {
        Sha256::digest(&bytes)[..16].iter().map(|b| !b).collect()
    }
}

impl Package {
    /// Constants with `texts` after one without a path, each used once.
    fn new(go: u8, texts: &[String]) -> Self {
        let mut constants = vec![constant("/etc/mime.types")];
        constants.extend(texts.iter().map(|text| constant(text)));
        let users = (0..constants.len()).map(|i| Symbol {
            name: format!("mime..stmp_{i}").into_bytes(),
            kind: 3,
            size: 16,
            data: vec![i as u8; 16],
            relocations: vec![(0, 0, HASHED, i as u32)],
        });
        let other = Symbol {
            name: b"runtime.gcbits.01".to_vec(),
            kind: 2,
            size: 1,
            data: vec![1],
            relocations: Vec::new(),
        };
        Self {
            go,
            exports: b"go object linux amd64\n\n$$B\nexports\n$$\n".to_vec(),
            directives: String::new(),
            symbols: [users.collect(), vec![other.clone()], constants, vec![other]],
            hashes: None,
            names: Vec::new(),
            ranges: Vec::new(),
            members: Vec::new(),
        }
    }

    fn mime(go: u8) -> Self {
        Self::new(go, &[format!("{ROOT}/etc/mime.types")])
    }

    fn object(&self) -> Vec<u8> {
        let more = usize::from(self.go < 18);
        let mut out = format!("\0go1{}ld", self.go.min(18)).into_bytes();
        out.extend_from_slice(b"finger!!\0\0\0\0");
        let header = out.len();
        out.resize(header + 4 * (19 + more), 0);
        let string = |out: &mut Vec<u8>, text: &[u8]| {
            let entry = [text.len() as u32, out.len() as u32];
            out.extend_from_slice(text);
            entry.map(u32::to_le_bytes).concat()
        };
        let file = string(&mut out, b"$GOROOT/src/mime/type.go");
        let entries = |symbol: &Symbol, name: Vec<u8>| {
            let mut entry = name;
            entry.extend_from_slice(&[0, 0, symbol.kind, 3, 0]);
            entry.extend_from_slice(&(symbol.size as u32).to_le_bytes());
            entry.extend_from_slice(&1u32.to_le_bytes());
            entry
        };
        let mut symbols: [Vec<u8>; 4] = Default::default();
        for (table, list) in symbols.iter_mut().zip(&self.symbols) {
            for symbol in list {
                let name = string(&mut out, &symbol.name);
                table.extend(entries(symbol, name));
            }
        }
        let mut names = Vec::new();
        for name in &self.names {
            names.extend_from_slice(&[0; 8]);
            names.extend(string(&mut out, name));
        }
        for &(start, len) in &self.ranges {
            names.extend_from_slice(&[0; 8]);
            names.extend([len as u32, start as u32].map(u32::to_le_bytes).concat());
        }
        let (mut data, mut relocations) = (Vec::new(), Vec::new());
        let (mut starts, mut owners, mut count) = (vec![0; 4], vec![0; 4], 0u32);
        for symbol in self.symbols.iter().flatten() {
            data.extend_from_slice(&symbol.data);
            starts.extend((data.len() as u32).to_le_bytes());
            for &(at, addend, package, index) in &symbol.relocations {
                relocations.extend(at.to_le_bytes());
                relocations.extend_from_slice(&[8, 1, 0][..3 - usize::from(self.go == 16)]);
                relocations.extend(addend.to_le_bytes());
                relocations.extend([package, index].map(u32::to_le_bytes).concat());
                count += 1;
            }
            owners.extend(count.to_le_bytes());
        }
        let hashes = self.hashes.clone().unwrap_or_else(|| {
            let constants = self.symbols[CONSTANTS].iter();
            constants.flat_map(|c| hash(self.go, c)).collect()
        });
        let [own, short, constants, others] = symbols;
        let mut tables = vec![
            Vec::new(),
            Vec::new(),
            file,
            own,
            short,
            constants,
            others,
            Vec::new(),
            Vec::new(),
            vec![1; 8],
            hashes,
            owners.clone(),
            vec![0; owners.len()],
            starts,
            relocations,
            Vec::new(),
            data,
        ];
        tables.resize(17 + more, b"pc".to_vec());
        tables.push(names);
        for (i, table) in tables.iter().enumerate() {
            let start = out.len() as u32;
            out[header + 4 * i..header + 4 * (i + 1)].copy_from_slice(&start.to_le_bytes());
            out.extend_from_slice(table);
        }
        let (at, end) = (header + 4 * tables.len(), out.len() as u32);
        out[at..at + 4].copy_from_slice(&end.to_le_bytes());
        out
    }

    fn bytes(&self) -> Vec<u8> {
        let mut code = format!("go object linux amd64 go1.{}.1\nbuild id \"x\"\n", self.go);
        code += &self.directives;
        code += "\n!\n";
        let code = [code.into_bytes(), self.object()].concat();
        let mut out = b"!<arch>\n".to_vec();
        let mut member = |name: &str, data: &[u8]| {
            let size = data.len();
            let header = format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n", 0, 0, 0, 644);
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(data);
            out.resize(out.len().next_multiple_of(2), 0);
        };
        member("__.PKGDEF", &self.exports);
        member("_go_.o", &code);
        for (name, data) in &self.members {
            member(name, data);
        }
        out
    }
}

fn directives(path: &str) -> String {
    format!(
        "\n$$  // cgo\n[[\"cgo_ldflag\",\"-g\"],[\"cgo_dynamic_linker\",\"{path}\"],[\"cgo_import_dynamic\",\"free\"]]\n$$\n"
    )
}

/// Relocate `package`, and expect what Go would write for the new paths.
fn accepted(package: &Package) {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let new = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        paths.rewrite(&mut bytes).unwrap();
        bytes
    };
    let mut expected = package.clone();
    expected.directives = String::from_utf8(new(package.directives.as_bytes())).unwrap();
    for symbol in expected.symbols.iter_mut().flatten() {
        symbol.name = new(&symbol.name);
        symbol.data = new(&symbol.data);
    }
    for (_, data) in &mut expected.members {
        *data = new(data);
    }
    let mut bytes = package.bytes();
    let old = bytes.clone();
    let mut report = Report::default();
    binary::rewrite(&mut bytes, &paths, &mut report).unwrap();
    assert!(bytes == expected.bytes(), "{package:?}");
    assert!(bytes != old);
    assert!(!String::from_utf8_lossy(&bytes).contains(ROOT));
    assert_eq!(report.archives_changed, 1);
}

#[test]
fn go_packages_relocate_with_their_hashes() {
    for go in 16..=19 {
        for file in [
            "/etc/mime.types",
            "/share/zoneinfo/",
            "/lib/ld-linux-x86-64.so.2",
            "/lib/ld-linux-aarch64.so.1",
            "/lib/ld-musl-x86_64.so.1",
        ] {
            accepted(&Package::new(go, &[format!("{ROOT}{file}")]));
        }
        let net = ["protocols", "services"].map(|file| format!("{ROOT}/etc/{file}"));
        accepted(&Package::new(go, &net));

        let mut cgo = Package::new(go, &[]);
        cgo.directives = directives(&format!("{ROOT}/lib/ld-linux-x86-64.so.2"));
        cgo.members = vec![("_x001.o", elf(ROOT, b"code")), ("asm_amd64.o", vec![1; 7])];
        accepted(&cgo);

        // Names that share no byte with those of the constants.
        let mut package = Package::mime(go);
        package.names = vec![b"mime.init".to_vec(), Vec::new()];
        accepted(&package);
    }
}

#[test]
fn go_packages_without_a_store_path_stay_the_same() {
    for go in 16..=19 {
        let mut bytes = Package::new(go, &[]).bytes();
        // Nothing of the archive is checked.
        bytes.truncate(300);
        let original = bytes.clone();
        let prefix = private();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
        assert!(bytes == original);
    }
}

#[test]
fn go_packages_refuse_any_other_use_of_a_path() {
    for go in 16..=19 {
        let case = |name: &str, change: &dyn Fn(&mut Package)| {
            let mut package = Package::mime(go);
            change(&mut package);
            refused((go, name), package.bytes());
        };
        for text in [
            ROOT.to_string(),
            format!("{ROOT}/etc/mime.types.gz"),
            format!("{ROOT}/etc"),
            format!("{ROOT}/lib/ld-linux.so.2/x"),
            format!("{ROOT}/lib/ld-linux"),
            format!("x{ROOT}/etc/mime.types"),
            format!("{ROOT}/etc/mime.types{ROOT}/etc/mime.types"),
        ] {
            refused(
                (go, &text),
                Package::new(go, std::slice::from_ref(&text)).bytes(),
            );
        }

        // Its uses.
        case("unused", &|p| p.symbols[SYMBOLS][1].relocations.clear());
        case("not from the start", &|p| {
            p.symbols[SYMBOLS][1].relocations[0].1 = 1;
        });
        case("twice in one symbol", &|p| {
            p.symbols[SYMBOLS][1].relocations.push((8, 0, HASHED, 1));
        });
        case("twice", &|p| {
            p.symbols[SYMBOLS][0].relocations.push((8, 16, HASHED, 1));
        });
        for table in [SHORT, CONSTANTS, OTHERS] {
            case("by a symbol that others name by its contents", &|p| {
                let used = std::mem::take(&mut p.symbols[SYMBOLS][1].relocations);
                p.symbols[table][0].relocations = used;
            });
        }

        // The constant itself.
        case("a relocation in it", &|p| {
            p.symbols[CONSTANTS][1].relocations.push((0, 0, OWN, 0));
        });
        case("other name", &|p| p.symbols[CONSTANTS][1].name[60] ^= 1);
        case("shorter name", &|p| {
            p.symbols[CONSTANTS][1].name = b"go.string.\"/etc/mime.types\"".to_vec();
        });
        case("other type", &|p| p.symbols[CONSTANTS][1].kind = 3);
        case("other size", &|p| p.symbols[CONSTANTS][1].size += 1);
        case("other hash", &|p| {
            let hashes = p.symbols[CONSTANTS].iter().flat_map(|c| hash(go, c));
            let mut hashes: Vec<_> = hashes.collect();
            *hashes.last_mut().unwrap() ^= 1;
            p.hashes = Some(hashes);
        });

        // Elsewhere.
        case("exports", &|p| p.exports.extend_from_slice(ROOT.as_bytes()));
        for table in [SYMBOLS, SHORT, OTHERS] {
            case("other data", &|p| {
                p.symbols[table][0].data = format!("{ROOT}/etc/mime.types").into();
            });
        }
        case("a name", &|p| p.names.push(ROOT.into()));
        for piece in [&ROOT[11..16], &ROOT[38..43]] {
            case("a piece of the hash", &|p| {
                p.symbols[SYMBOLS][0].data = piece.into();
            });
        }
        // Another member can hold a piece, before and after the Go code.
        for piece in [&ROOT[11..43], &ROOT[11..16]] {
            case("a piece in the exports", &|p| {
                p.exports.extend(piece.bytes())
            });
            case("a piece in another member", &|p| {
                p.members = vec![("notes.o", piece.into())];
            });
            case("a piece in a C object", &|p| {
                p.members = vec![("_x001.o", elf(ROOT, piece.as_bytes()))];
            });
        }
        case("a name inside the constant's", &|p| {
            let object = p.object();
            let name = &p.symbols[CONSTANTS][1].name;
            let at = object.windows(name.len()).position(|w| w == name).unwrap();
            p.ranges = vec![(at + 11, 20)];
        });

        // The directives and the C objects.
        for text in [
            directives(ROOT),
            directives(&format!("{ROOT}/lib/libc.so.6")),
            directives(&format!("-I{ROOT}/lib/ld-linux.so.2")),
            directives(&format!("{ROOT}/lib/ld-linux.so.2")).replace("dynamic_linker", "ldflag"),
            format!("[\"cgo_dynamic_linker\",\"{ROOT}/lib/ld-linux.so.2\",\"x\"]\n"),
            format!("[\"cgo_dynamic_linker\",\"{ROOT}/lib/ld-linux.so.2\n"),
        ] {
            case(&text, &|p| p.directives.clone_from(&text));
        }
        case("code of a C object", &|p| {
            p.members = vec![("_x001.o", elf("/usr", ROOT.as_bytes()))];
        });
        case("other member", &|p| {
            p.members = vec![("notes.o", ROOT.into())];
        });

        case("many directives", &|p| {
            p.directives = directives(&format!("{ROOT}/lib/ld-linux.so.2")).repeat(9);
        });
        case("many hashes", &|p| {
            let paths: Vec<_> = (0..65).map(|i| format!("/nix/store/{i:032}-x")).collect();
            p.members = vec![("_x001.o", elf(&paths.join(":"), b""))];
        });
        case("many constants", &|p| {
            let texts = vec![format!("{ROOT}/etc/mime.types"); 9];
            *p = Package::new(go, &texts);
        });
    }
}

#[test]
fn go_packages_refuse_a_layout_go_does_not_write() {
    let package = Package::mime(17);
    let good = package.bytes();
    let find = |text: &[u8]| good.windows(text.len()).position(|w| w == text).unwrap();
    let code = find(b"_go_.o");
    let object = find(b"\0go117ld");
    let case = |name: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = good.clone();
        change(&mut bytes);
        refused(name, bytes);
    };
    for version in [b"15", b"20", b"xx"] {
        case("version", &|b| {
            b[object + 4..object + 6].copy_from_slice(version)
        });
    }
    case("name", &|b| b[code] = b'/');
    case("other second member", &|b| b[code] = b'-');
    case("date", &|b| b[code + 16] = b'1');
    case("end of the header", &|b| b[code + 58] = b'\'');
    case("cut off", &|b| b.truncate(b.len() - 2));
    case("rest", &|b| b.extend_from_slice(b"\0\0"));
    case("kind of member", &|b| b[code + 60] = b'G');
    // One table after the other, up to the end.
    for table in 0..20 {
        let at = object + 20 + 4 * table;
        case("table", &|b| b[at + 3] = 0x7f);
        case("table at the start", &|b| b[at..at + 4].fill(0));
        if table != 0 {
            case("table a byte earlier", &|b| {
                let old = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
                b[at..at + 4].copy_from_slice(&(old - 1).to_le_bytes());
            });
        }
    }
}

#[test]
fn an_empty_go_name_can_start_anywhere() {
    for go in 16..=19 {
        let package = Package::mime(go);
        let object = package.object();
        let name = &package.symbols[CONSTANTS][1].name;
        let at = object.windows(name.len()).position(|w| w == name).unwrap();
        let entry = [name.len() as u32, at as u32]
            .map(u32::to_le_bytes)
            .concat();
        let bytes = package.bytes();
        let at = bytes.windows(8).position(|w| w == entry).unwrap();
        for start in [0, 1, bytes.len() as u32, u32::MAX] {
            let mut bytes = bytes.clone();
            bytes[at..at + 4].fill(0);
            bytes[at + 4..at + 8].copy_from_slice(&start.to_le_bytes());
            refused((go, start), bytes);
        }

        // That of a referenced symbol is no reason to refuse.
        let mut package = Package::mime(go);
        package.ranges = vec![(u32::MAX as usize, 0)];
        accepted(&package);
    }
}

#[test]
fn each_kind_of_archive_has_its_own_reader() {
    let package = Package::mime(19);
    accepted(&package);
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let mut library = gnu(&[("a.o", bitcode::object()), ("b.o", elf(ROOT, b"code"))]);
    let mut report = Report::default();
    binary::rewrite(&mut library, &paths, &mut report).unwrap();
    assert_eq!(report.archives_changed, 1);
    for width in [7, 8] {
        assert!(!bitcode::holds(&library, &ROOT[11..], width));
    }

    // Neither reader takes what belongs to the other one.
    let mut mixed = package.clone();
    mixed.members = vec![("_x001.o", bitcode::object())];
    refused("bitcode in a Go package", mixed.bytes());
    refused(
        "a Go package in a library",
        gnu(&[("a.o", bitcode::object()), ("mime.o", package.bytes())]),
    );
    let go = package.bytes();
    let start = go.windows(10).rposition(|w| w == b"go object ").unwrap();
    refused(
        "a Go object in a library",
        gnu(&[("a.o", bitcode::object()), ("_go_.o", go[start..].to_vec())]),
    );
    let mut bsd = b"!<arch>\n".to_vec();
    member(&mut bsd, b"a.o", &bitcode::object());
    refused("bitcode without a wrapper in a BSD archive", bsd);
}

#[test]
fn a_go_package_too_large_to_read_whole_is_refused() {
    for package in [Package::mime(18), Package::new(18, &[])] {
        let bytes = package.bytes();
        let dir = private();
        let trees = object_with(dir.path(), "pkg/linux_amd64/mime.a", &bytes);
        let prefix = private();
        let (whole, _) = relocated(tree::INPUT_LIMIT, &trees, prefix.path()).unwrap();
        let streamed = relocated(bytes.len() as u64 - 1, &trees, prefix.path());
        if whole == bytes {
            assert!(streamed.unwrap().0 == bytes);
        } else {
            assert_eq!(streamed.unwrap_err().kind(), ErrorKind::Unsupported);
        }
    }
}

proptest! {
    #[test]
    fn damaged_go_packages_never_keep_a_path(
        go in 16u8..=19,
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..4),
        cut in prop::option::weighted(0.1, any::<prop::sample::Index>()),
    ) {
        let mut package = Package::mime(go);
        package.directives = directives(&format!("{ROOT}/lib/ld-linux-x86-64.so.2"));
        package.members = vec![("_x001.o", elf(ROOT, b"code"))];
        let mut bytes = package.bytes();
        for (at, byte) in edits {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        if let Some(cut) = cut {
            bytes.truncate(cut.index(bytes.len()));
        }
        let original = bytes.clone();
        let prefix = private();
        let paths = Paths::new(prefix.path(), &[source()]).unwrap();
        if binary::rewrite(&mut bytes, &paths, &mut Report::default()).is_ok() {
            prop_assert_eq!(bytes.len(), original.len());
            prop_assert!(!String::from_utf8_lossy(&bytes).contains(ROOT));
        } else if original.starts_with(b"!<arch>\n__.PKGDEF       ") {
            prop_assert!(bytes == original);
        }
    }
}
