//! zsh wordcode (`.zwc`) from `zcompile`, built here byte for byte: zsh's
//! etc/zshenv.zwc in nixpkgs names its source by store path, and unquoted
//! words store `-` as a token.

use super::jq;
use crate::{Report, binary, paths::Paths};
use std::io::ErrorKind;
use std::path::Path;

const DASH: u8 = 0x9b;
const EQUALS: u8 = 0x8d;
const DNULL: u8 = 0x9e;

/// A function: its name, code words and string table.
struct Function {
    name: Vec<u8>,
    code: Vec<u32>,
    strings: Vec<u8>,
}

fn function(name: &str, strings: &[u8]) -> Function {
    Function {
        name: name.as_bytes().to_vec(),
        // Wordcode for a simple command, as zsh writes it.
        code: vec![0x41, 0x1802, 0x83],
        strings: strings.to_vec(),
    }
}

/// One copy of the dump in a byte order, `other` bytes long.
fn copy(functions: &[Function], big: bool, other: usize) -> Vec<u8> {
    let word = |value: u32| {
        if big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        }
    };
    let padded = |len: usize| len.div_ceil(4);
    let sizes: Vec<usize> = functions
        .iter()
        .map(|f| 6 + (f.name.len() + 4) / 4)
        .collect();
    let headers = 12 + sizes.iter().sum::<usize>();
    let mut out = word(0x0405_0607).to_vec();
    // The first copy is mapped, the second is the other byte order.
    out.push(if other == 0 { 1 } else { 3 });
    out.extend(&u32::try_from(other).unwrap().to_le_bytes()[..3]);
    let mut version = b"5.9".to_vec();
    version.resize(40, 0);
    out.extend(version);
    let mut start = headers;
    for (f, size) in functions.iter().zip(&sizes) {
        let code = f.code.len() * 4;
        let tail = f
            .name
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(0, |at| at + 1);
        for value in [start, code + f.strings.len(), 0, code, *size, tail << 2] {
            out.extend(word(u32::try_from(value).unwrap()));
        }
        let mut name = f.name.clone();
        name.resize((size - 6) * 4, 0);
        out.extend(name);
        start += padded(code + f.strings.len());
    }
    assert_eq!(out.len(), headers * 4);
    for f in functions {
        for &value in &f.code {
            out.extend(word(value));
        }
        out.extend(&f.strings);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// A dump as `zcompile` writes it on a little-endian host: this byte order,
/// then the other.
fn zwc(functions: &[Function]) -> Vec<u8> {
    let len = copy(functions, false, 0).len();
    let mut out = copy(functions, false, len);
    // The writer's copy is mapped and points at the other.
    out[4] = 1;
    out.extend(copy(functions, true, len));
    out
}

fn detokenized(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .map(|&b| match b {
            DASH => b'-',
            EQUALS => b'=',
            b => b,
        })
        .collect()
}

/// An unquoted word, as the lexer stores it.
fn tokenized(text: &str) -> Vec<u8> {
    text.bytes()
        .map(|b| if b == b'-' { DASH } else { b })
        .collect()
}

fn functions(path: &str) -> Vec<Function> {
    let mut strings = b"echo\0".to_vec();
    // `echo $path/bin x=$path "$path/q"`, unquoted, assigned and quoted.
    strings.extend(tokenized(&format!("{path}/bin")));
    strings.extend(b"\0x");
    strings.push(EQUALS);
    strings.extend(tokenized(path));
    strings.extend([0, DNULL]);
    strings.extend(format!("{path}/q").as_bytes());
    strings.extend([DNULL, 0]);
    vec![
        function(&format!("{path}/etc/zshenv"), &strings),
        function("two", b"print\0"),
    ]
}

#[test]
fn zsh_wordcode_rewrites_names_and_tokenized_strings_in_both_byte_orders() {
    let objects = jq();
    let path = &objects[0].store_path;
    let hash = &path["/nix/store/".len()..][..32];
    for prefix in ["/home/user/.p", "/tmp/r"] {
        let paths = Paths::new(Path::new(prefix), &objects).unwrap();
        let local = paths.by_source[path].display().to_string();
        let original = zwc(&functions(path));
        let mut data = original.clone();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
        assert_eq!(report.zsh_wordcode_changed, 1);
        assert_eq!(data.len(), original.len());
        // Every reference, literal or tokenized, now names the alias, in
        // both copies. Everything else, tokens included, is as it was.
        assert!(!data.windows(32).any(|w| w == hash.as_bytes()));
        let expected =
            String::from_utf8_lossy(&detokenized(&original)).replace(path.as_str(), &local);
        assert_eq!(String::from_utf8_lossy(&detokenized(&data)), expected);
        assert_eq!(expected.matches(&*local).count(), 8);
        for (at, (&new, &old)) in data.iter().zip(&original).enumerate() {
            if new != old {
                assert!(new.is_ascii_graphic() && old != DNULL, "byte {at}");
            }
        }
        // The function name, after the last slash, stays.
        assert!(String::from_utf8_lossy(&data).contains("/etc/zshenv\0"));
    }
    // A store rename for a build sandbox relocates it the same way.
    let store = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let mut data = zwc(&functions(path));
    let mut report = Report::default();
    binary::rewrite(&mut data, &store, &mut report).unwrap();
    assert_eq!(report.zsh_wordcode_changed, 1);
    assert!(!String::from_utf8_lossy(&data).contains("/nix/store"));
    // A dump without store references is left alone.
    let plain = zwc(&[function("one", b"print\0")]);
    let mut data = plain.clone();
    binary::rewrite(&mut data, &paths(), &mut Report::default()).unwrap();
    assert_eq!(data, plain);
}

fn paths() -> Paths {
    Paths::new(Path::new("/home/user/.p"), &jq()).unwrap()
}

#[test]
fn zsh_wordcode_refuses_references_it_cannot_place() {
    let objects = jq();
    let path = &objects[0].store_path;
    let check = |data: &mut Vec<u8>, kind| {
        let error = binary::rewrite(data, &paths(), &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), kind, "{error}");
    };
    // A reference in the wordcode itself, outside any string.
    let mut f = function("one", b"print\0");
    f.code.extend(path.as_bytes().chunks(4).map(|c| {
        let mut word = [0; 4];
        word[..c.len()].copy_from_slice(c);
        u32::from_le_bytes(word)
    }));
    check(&mut zwc(&[f]), ErrorKind::Unsupported);
    // A function named by an object's root would change its name.
    check(
        &mut zwc(&[function(path, b"print\0")]),
        ErrorKind::Unsupported,
    );
    // zsh metafies non-ASCII bytes, which would change the width.
    let unicode = Paths::new(Path::new("/home/é/.p"), &objects).unwrap();
    let mut data = zwc(&functions(path));
    let error = binary::rewrite(&mut data, &unicode, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    // Malformed dumps: truncated, an unaligned length, a header that runs
    // past the copy, two copies in one byte order, and the other copy first.
    let good = zwc(&functions(path));
    let half = good.len() / 2;
    let mut cases = vec![good[..half - 4].to_vec(), [&good[..], &[0]].concat()];
    let mut overrun = good.clone();
    overrun[48..52].copy_from_slice(&u32::try_from(half).unwrap().to_le_bytes());
    cases.push(overrun);
    let mut same = good[..half].to_vec();
    same.extend(&good[..half]);
    same[half + 4] = 3;
    cases.push(same);
    let mut swapped = good.clone();
    swapped[4] = 3;
    cases.push(swapped);
    // Two preludes in opposite byte orders, the other copy starting inside
    // the first one's prelude, so the first copy is shorter than its own
    // prelude and headers. The first is from review.
    // A whole reference makes the parse necessary.
    let reference = format!("/nix/store/{}-x", "0".repeat(32));
    for (other, flags) in [(8, [1, 3]), (12, [0, 2])] {
        let mut overlapping = vec![0; 68];
        overlapping[..4].copy_from_slice(&0x0405_0607_u32.to_le_bytes());
        overlapping[4] = flags[0];
        overlapping[5] = other;
        let other = usize::from(other);
        overlapping[other..other + 4].copy_from_slice(&0x0405_0607_u32.to_be_bytes());
        overlapping[other + 4] = flags[1];
        overlapping[other + 8..other + 8 + reference.len()].copy_from_slice(reference.as_bytes());
        cases.push(overlapping);
    }
    for mut data in cases {
        check(&mut data, ErrorKind::InvalidData);
    }
    // A string table that ends inside its last store path: the rewrite would
    // see only part of the reference and leave the rest in place.
    let mut split = good.clone();
    let word = |at: usize| u32::from_le_bytes(good[at * 4..at * 4 + 4].try_into().unwrap());
    let (code, len, strs) = (word(12) as usize * 4, word(13) as usize, word(15) as usize);
    let table = code + strs..code + len;
    let last = table.start + memchr::memmem::rfind(&good[table], b"/nix/store").unwrap();
    let cut = u32::try_from(last + 20 - code).unwrap();
    split[52..56].copy_from_slice(&cut.to_le_bytes());
    check(&mut split, ErrorKind::Unsupported);
}

/// The dump followed by a ZIP entry, its central directory and an end
/// record with a two-byte comment, which keeps the length a whole number
/// of words: a prefixed ZIP whose leading bytes are wordcode.
fn behind_zip(dump: Vec<u8>) -> Vec<u8> {
    let mut zip = dump;
    zip.extend(b"PK\x03\x04");
    zip.extend([0; 26]);
    let central = zip.len();
    zip.extend(b"PK\x01\x02");
    zip.extend([0; 42]);
    let size = u32::try_from(zip.len() - central).unwrap();
    zip.extend(b"PK\x05\x06");
    zip.extend([0; 8]);
    zip.extend(size.to_le_bytes());
    zip.extend(u32::try_from(central).unwrap().to_le_bytes());
    zip.extend(2u16.to_le_bytes());
    zip.extend(b"ok");
    assert_eq!(zip.len() % 4, 0);
    zip
}

/// A rewrite never changes instructions or a checksummed archive, and a
/// file that only names the store directory stays as it is, whether
/// relocating or renaming the store.
#[test]
fn zsh_wordcode_keeps_instructions_checksums_and_bare_mentions() {
    let objects = jq();
    let path = &objects[0].store_path;
    let renaming = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    for paths in [paths(), renaming] {
        let rewrite = |data: &mut Vec<u8>| binary::rewrite(data, &paths, &mut Report::default());

        // `one` holds a store path in its wordcode, and `two` declares a
        // string table over all of it.
        let mut one = function("one", b"print\0");
        one.code.extend(path.as_bytes().chunks(4).map(|c| {
            let mut word = [0; 4];
            word[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(word)
        }));
        let mut data = zwc(&[one, function("two", b"print\0")]);
        // `one`'s header is 7 words, so `two`'s starts at word 19.
        let word = |data: &[u8], at: usize| data[at * 4..at * 4 + 4].to_vec();
        let (start, len) = (word(&data, 12), word(&data, 13));
        data[76..80].copy_from_slice(&start);
        data[80..84].copy_from_slice(&len);
        data[88..92].copy_from_slice(&[0; 4]);
        let original = data.clone();
        let error = rewrite(&mut data).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("instructions"), "{error}");
        assert_eq!(&data[..], &original[..]);

        // A prefixed ZIP's checksums would go stale.
        let mut zip = behind_zip(zwc(&functions(path)));
        let error = rewrite(&mut zip).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("ZIP"), "{error}");
        // One with nothing to rewrite copies unchanged.
        let plain = behind_zip(zwc(&[function("one", b"echo /nix/store\0")]));
        let mut data = plain.clone();
        assert!(!rewrite(&mut data).unwrap());
        assert_eq!(data, plain);

        // Wordcode magic, then only the store directory, in no valid dump.
        let mut bare = 0x0405_0607_u32.to_le_bytes().to_vec();
        bare.extend(b"\0\0\0\0see /nix/store and /nix/store/\0\0\0\0");
        let mut data = bare.clone();
        assert!(!rewrite(&mut data).unwrap());
        assert_eq!(data, bare);
    }
}
