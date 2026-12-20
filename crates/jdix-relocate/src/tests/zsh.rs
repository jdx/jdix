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
    // None of these is a dump whose headers parse, so each is read as any
    // other file: a store reference in binary data is refused.
    for mut data in cases {
        check(&mut data, ErrorKind::Unsupported);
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
        // string table over exactly that wordcode.
        let mut one = function("one", b"print\0");
        one.code.extend(path.as_bytes().chunks(4).map(|c| {
            let mut word = [0; 4];
            word[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(word)
        }));
        let mut data = zwc(&[one, function("two", b"print\0")]);
        // `one`'s header is 7 words, so `two`'s starts at word 19.
        let word = |data: &[u8], at: usize| data[at * 4..at * 4 + 4].to_vec();
        let (start, code) = (word(&data, 12), word(&data, 15));
        data[76..80].copy_from_slice(&start);
        data[80..84].copy_from_slice(&code);
        data[88..92].copy_from_slice(&[0; 4]);
        let original = data.clone();
        let error = rewrite(&mut data).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("instructions"), "{error}");
        assert_eq!(&data[..], &original[..]);

        // A prefixed ZIP's checksums would go stale.
        let mut zip = super::then_zip(zwc(&functions(path)));
        let error = rewrite(&mut zip).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("ZIP"), "{error}");
        // One with nothing to rewrite copies unchanged.
        let plain = super::then_zip(zwc(&[function("one", b"echo /nix/store\0")]));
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

/// `one` declares its string table inside `two`'s, which holds `long`,
/// ending `cut` bytes into it: a shorter reference of its own.
fn nested(long: &str, cut: usize) -> Vec<u8> {
    let mut strings = b"echo\0".to_vec();
    strings.extend(long.as_bytes());
    strings.extend(b"/bin\0");
    let mut data = zwc(&[function("one", b"print\0"), function("two", &strings)]);
    // Both copies, in their byte orders.
    let half = data.len() / 2;
    for (base, big) in [(0, false), (half, true)] {
        let at = |word: usize| base + word * 4..base + word * 4 + 4;
        let word = |data: &[u8], index: usize| {
            let bytes = data[at(index)].try_into().unwrap();
            if big {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
            }
        };
        // `one`'s header is 7 words, so `two`'s starts at word 19. `one`'s
        // code start also counts the headers, so it stays, and its string
        // offset reaches `two`'s table instead.
        let table = word(&data, 19) * 4 + word(&data, 22);
        let strs = table - word(&data, 12) * 4;
        let len = strs + 5 + u32::try_from(cut).unwrap();
        for (index, value) in [(13, len), (15, strs)] {
            let value = if big {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            data[at(index)].copy_from_slice(&value);
        }
    }
    data
}

/// Each string is rewritten on its own, so two that share bytes are refused.
/// A file with the magic whose headers don't parse is not a dump and is
/// read literally, as any other file.
#[test]
fn zsh_wordcode_refuses_overlapping_strings_and_reads_other_files_literally() {
    let objects = jq();
    let path = &objects[0].store_path;
    let renaming = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    for paths in [paths(), renaming] {
        let rewrite = |data: &mut Vec<u8>| binary::rewrite(data, &paths, &mut Report::default());
        let refused = |data: &mut Vec<u8>| {
            let original = data.clone();
            let error = rewrite(data).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
            assert!(error.to_string().contains("strings overlap"), "{error}");
            assert_eq!(*data, original);
        };
        // Two bytes into the object name.
        refused(&mut nested(path, "/nix/store/".len() + 32 + 3));

        // The magic, then a path written only with zsh's Dash tokens, in no
        // dump. The literal scan finds no reference, so it copies unchanged.
        let mut other = 0x0405_0607_u32.to_le_bytes().to_vec();
        other.extend(b"\0\0\0\0x ");
        other.extend(tokenized(&format!("{path}/bin")));
        other.extend(b"\0\0\0");
        let mut data = other.clone();
        assert!(!rewrite(&mut data).unwrap());
        assert_eq!(data, other);
    }
    // When renaming the store, `two` holds a case alias of a closure object,
    // which its whole name refuses, and `one` ends at another object's name.
    // Rewritten first, `one` would hide the alias from `two`'s check.
    let short = crate::StoreObject {
        store_path: path.clone(),
        nar_hash: objects[0].nar_hash.clone(),
    };
    let long = crate::StoreObject {
        store_path: format!("{path}n"),
        nar_hash: objects[0].nar_hash.clone(),
    };
    let paths = Paths::store(Path::new("/tmp/abcde"), &[short, long]).unwrap();
    let mut data = nested(&format!("{path}N"), path.len());
    let original = data.clone();
    let error = binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("strings overlap"), "{error}");
    assert_eq!(data, original);
}

/// The streamed scan finds a tokenized reference that overlaps an earlier
/// mention of the store directory, wherever a read chunk ends.
#[test]
fn streamed_scan_finds_tokenized_references_after_overlapping_mentions() {
    let hash = "1".repeat(32);
    let reference = |dash: u8| {
        let mut bytes = format!("/nix/store/nix/store/{hash}").into_bytes();
        bytes.push(dash);
        bytes.extend_from_slice(b"demo");
        bytes
    };
    let boundary = 1 << 20;
    let scan = |bytes: &[u8]| {
        binary::zsh::tokenized_reference(bytes.len() as u64, |at, buffer| {
            let at = at as usize;
            buffer.copy_from_slice(&bytes[at..at + buffer.len()]);
            Ok(())
        })
        .unwrap()
    };
    for at in (64..80).chain(boundary - 70..boundary + 5) {
        for (dash, found) in [(0x9b, true), (b'-', false)] {
            let mut bytes = vec![0; 2 * boundary];
            let mention = reference(dash);
            bytes[at..at + mention.len()].copy_from_slice(&mention);
            assert_eq!(scan(&bytes), found, "{at} {dash:x}");
        }
    }
}

/// Match `next_reference`: a Dash-tokenized hash requires a detokenized name
/// byte after it, including across a 1 MiB read boundary.
#[test]
fn streamed_scan_requires_name_byte_after_dash_token() {
    let hash = "1".repeat(32);
    let boundary = 1 << 20;
    let scan = |bytes: &[u8]| {
        binary::zsh::tokenized_reference(bytes.len() as u64, |at, buffer| {
            let at = at as usize;
            buffer.copy_from_slice(&bytes[at..at + buffer.len()]);
            Ok(())
        })
        .unwrap()
    };
    let mention = |next: u8| {
        let mut bytes = format!("/nix/store/{hash}").into_bytes();
        bytes.push(0x9b); // DASH
        bytes.push(next);
        bytes
    };
    // Test positions where the name byte falls before, at, and after the 1 MiB boundary.
    for at in boundary - 50..boundary + 2 {
        // No name byte (NUL) after the Dash token: accepted (scan returns false).
        let mut bytes = vec![0; 2 * boundary];
        let m = mention(0);
        bytes[at..at + m.len()].copy_from_slice(&m);
        assert!(!scan(&bytes), "no name byte at {at}");
        // Tokenized name bytes (Dash 0x9b, Equals 0x8d, Quest 0x97): refused (scan returns true).
        for next in [0x9b, 0x8d, 0x97] {
            let mut bytes = vec![0; 2 * boundary];
            let m = mention(next);
            bytes[at..at + m.len()].copy_from_slice(&m);
            assert!(scan(&bytes), "tokenized byte {next:#x} at {at}");
        }
    }
    // Also check when the Dash token is the very last byte of the file.
    let mut eof = vec![0; boundary - 44];
    eof.extend_from_slice(format!("/nix/store/{hash}").as_bytes());
    eof.push(0x9b);
    assert_eq!(eof.len(), boundary);
    assert!(!scan(&eof));
}
