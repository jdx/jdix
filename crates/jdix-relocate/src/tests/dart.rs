//! Synthetic snapshots of Dart's VM, with the layout of Flutter's.

use super::*;

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REFUSED: &str =
    "store path in a Dart snapshot that is not the address of a package's source file";

fn address(rest: &str) -> String {
    format!("file:///nix/store/{HASH}-{rest}")
}

fn source() -> String {
    address("pub-args-2.7.0/lib/src/arg_parser.dart")
}

/// As Dart computes it.
fn hash(text: &[u8]) -> u32 {
    let mut hash = 0_u32;
    for byte in text {
        hash = hash.wrapping_add(u32::from(*byte));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash.wrapping_add(hash << 15) & 0x3fff_ffff
}

fn pad(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(16), 0);
}

fn heap_string(bytes: &mut Vec<u8>, text: &str) {
    pad(bytes);
    bytes.extend([0xb2, 0xf8, 5, 0]);
    bytes.extend(hash(text.as_bytes()).to_le_bytes());
    bytes.extend((2 * text.len() as u64).to_le_bytes());
    bytes.extend(text.as_bytes());
    pad(bytes);
}

/// A kernel with these source files and `contents` in another part.
fn kernel(sources: &[&str], contents: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x90, 0xab, 0xcd, 0xef, 0, 0, 0, 141];
    bytes.extend(b"some program");
    let table = bytes.len() as u32;
    bytes.extend((sources.len() as u32).to_be_bytes());
    let mut index = Vec::new();
    for text in sources {
        index.extend((bytes.len() as u32).to_be_bytes());
        match text.len() {
            len @ ..0x80 => bytes.push(len as u8),
            len => bytes.extend((0x8000 | len as u16).to_be_bytes()),
        }
        bytes.extend(text.as_bytes());
        // No text of the file, and where its lines start.
        bytes.extend([0, 3, 40, 1, 17]);
    }
    bytes.extend(index);
    let constants = bytes.len() as u32;
    bytes.extend(contents);
    let names = bytes.len() as u32;
    bytes.extend(b"names");
    let end = bytes.len() as u32;
    // The parts, two libraries and the end of the last one, their number.
    for number in [table, constants, names, 3, 8, 12, end, 2] {
        bytes.extend(number.to_be_bytes());
    }
    let size = bytes.len() as u32 + 4;
    bytes.extend(size.to_be_bytes());
    bytes
}

fn snapshot(kernels: &[Vec<u8>], strings: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0xdc, 0xdc, 0xf6, 0xf6, 0, 0, 0, 0];
    bytes.extend(b"\xff\xfe program \0\x01");
    for kernel in kernels {
        bytes.extend(kernel);
        bytes.extend([0; 5]);
    }
    for text in strings {
        heap_string(&mut bytes, text);
    }
    bytes
}

fn paths() -> Paths {
    let object = StoreObject {
        store_path: format!("/nix/store/{HASH}-pub-args-2.7.0"),
        nar_hash: "sha256:0000000000000000000000000000000000000000000000000000".into(),
    };
    Paths::new(Path::new("/tmp/p"), &[object]).unwrap()
}

/// Whether it is accepted. It stays as it is either way.
fn accepts(original: &[u8]) -> bool {
    let paths = paths();
    let mut bytes = original.to_vec();
    let result = binary::rewrite(&mut bytes, &paths, &mut Report::default());
    assert_eq!(bytes, original);
    match result {
        Ok(sign) => assert!(!sign),
        Err(error) => {
            assert_eq!(error.to_string(), REFUSED);
            return false;
        }
    }
    true
}

#[test]
fn addresses_of_source_files_stay() {
    let long = address(&format!("pub-a+b_c-1.0/lib/{}/x.dart", "y".repeat(100)));
    let sources = [
        "file:///build/source/bin/tool.dart",
        &source(),
        &long,
        "",
        "dart:core",
    ];
    let full = kernel(&sources, b"constants");
    assert!(accepts(&snapshot(
        &[full.clone(), kernel(&["dart:io"], b"")],
        &["text", &source(), &long]
    )));
    // Each place alone, and the second of two kernels.
    assert!(accepts(&snapshot(&[], &[&source()])));
    assert!(accepts(&snapshot(&[kernel(&["dart:io"], b""), full], &[])));
    assert!(accepts(&snapshot(&[], &["nothing"])));
}

#[test]
fn any_other_address_is_refused_in_both_places() {
    let good = "pub-args-2.7.0/lib/args.dart";
    for text in [
        // Another scheme, or none.
        source().replace("file://", "http://"),
        source().replace("file://", ""),
        source().replace("file://", "xfile://"),
        source().replace("file://", "file://host"),
        // Another package.
        address("dart-sdk-_macros/lib/src/executor.dart"),
        address("args-2.7.0/lib/args.dart"),
        address("pub-/lib/args.dart"),
        address("public-2.7.0/lib/args.dart"),
        // Another file, or a part of an address.
        address("pub-args-2.7.0/lib/args.so"),
        address("pub-args-2.7.0/lib/args.dart.js"),
        address("pub-args-2.7.0/lib/.dart"),
        address("pub-args-2.7.0/lib/"),
        address("pub-args-2.7.0/lib/args.da"),
        address("pub-args-2.7.0"),
        address("pub-args.dart"),
        // Ways to another place.
        address("pub-args-2.7.0/../args.dart"),
        address("pub-args-2.7.0/./args.dart"),
        address("pub-args-2.7.0//args.dart"),
        address("pub-args-2.7.0/%2e%2e/args.dart"),
        address("pub-args-2.7.0?x/lib/args.dart"),
        address("pub-args-2.7.0/lib/args.dart?x.dart"),
        address("pub-args-2.7.0/lib/args.dart#x.dart"),
        // More than an address.
        format!("{} ", address(good)),
        format!("{} {}", address(good), address(good)),
        format!("{}{}", address(good), address(good)),
        format!("{}/nix/store/{HASH}-x/a.dart", address("pub-args-2.7.0")),
        address("pub-args-2.7.0/lib/args\n.dart"),
        address("pub-args-2.7.0/lib/\u{e4}.dart"),
    ] {
        assert!(!accepts(&snapshot(&[], &[&text])), "{text}");
        assert!(!accepts(&snapshot(&[kernel(&[&text], b"")], &[])), "{text}");
        // Nor beside good ones.
        let all = snapshot(&[kernel(&[&source()], b"")], &[&source(), &text]);
        assert!(!accepts(&all), "{text}");
    }
}

#[test]
fn an_address_in_another_place_is_refused() {
    let text = source();
    let counted = [&[text.len() as u8][..], text.as_bytes()].concat();
    // In a kernel, but not that of a source file, whatever is in front of it.
    assert!(!accepts(&snapshot(
        &[kernel(&["dart:io"], &counted)],
        &[&text]
    )));
    assert!(!accepts(&snapshot(
        &[kernel(&["dart:io"], text.as_bytes())],
        &[]
    )));
    // In neither.
    let mut bytes = snapshot(&[kernel(&[&text], b"")], &[&text]);
    bytes.extend(&counted);
    assert!(!accepts(&bytes));
}

#[test]
fn an_address_with_wide_characters_is_refused() {
    let good = snapshot(&[], &[&source()]);
    for text in [source(), format!("/nix/store/{HASH}-openssl-3/bin/openssl")] {
        for bytes in [u16::to_le_bytes, u16::to_be_bytes] {
            let wide = text.encode_utf16().flat_map(bytes);
            assert!(!accepts(
                &good.iter().copied().chain(wide).collect::<Vec<_>>()
            ));
        }
    }
}

#[test]
fn the_number_of_source_files_has_a_limit() {
    let text = source();
    let mut sources = vec![""; 65_535];
    sources.push(&text);
    assert!(accepts(&snapshot(&[kernel(&sources, b"")], &[])));
    sources.push("");
    assert!(!accepts(&snapshot(&[kernel(&sources, b"")], &[])));
}

#[test]
fn a_changed_string_of_the_heap_is_refused() {
    let text = source();
    let good = snapshot(&[], &[&text]);
    let start = memchr::memmem::find(&good, text.as_bytes()).unwrap();
    assert!(accepts(&good));
    // The hash, the length and the zeros after it. The four bytes before are marks that
    // each version of Dart has its own of.
    for at in (start - 12..start).chain(start + text.len()..good.len()) {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        assert!(!accepts(&bytes), "{at}");
    }
    // The place, and the end of the file.
    let mut moved = good.clone();
    moved.insert(8, 0);
    assert!(!accepts(&moved));
    assert!(!accepts(&good[..good.len() - 1]));
}

#[test]
fn a_kernel_that_does_not_add_up_is_refused() {
    let text = source();
    let kernel = kernel(&["dart:io", &text], b"constants");
    let good = snapshot(std::slice::from_ref(&kernel), &[]);
    assert!(accepts(&good));
    let start = memchr::memmem::find(&good, &kernel).unwrap();
    let place = memchr::memmem::find(&good, text.as_bytes()).unwrap();
    let index = memchr::memmem::find(&good, b"constants").unwrap() - 8;
    let end = start + kernel.len();
    let first = place - b"\x07dart:io\0\x03\x28\x01\x11".len() - 5;
    let changed = (start..start + 4) // the mark
        .chain(first..first + 4) // the number of files
        .chain([place - 1]) // the length of the address
        .chain(index..index + 8) // where the files are
        .chain(end - 36..end - 28) // where the part starts and ends
        .chain(end - 8..end); // the number of libraries, and the size
    for at in changed {
        let mut bytes = good.clone();
        bytes[at] ^= 0x10;
        assert!(!accepts(&bytes), "{}", at - start);
    }
    // Cut off.
    assert!(!accepts(&good[..end - 1]));
}

#[test]
fn only_a_snapshot_keeps_addresses() {
    let mut bytes = snapshot(&[kernel(&[&source()], b"")], &[&source()]);
    bytes[0] ^= 1;
    let paths = paths();
    // Neither a file with another mark nor a kernel alone.
    for bytes in [&mut bytes, &mut kernel(&[&source()], b"")] {
        let error = binary::rewrite(bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "store reference in an unsupported binary format"
        );
    }
}
