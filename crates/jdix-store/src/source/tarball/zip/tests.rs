use super::*;
use crate::source::nar_from_tarball;
use crate::source::tarball::tests::{ANY_HASH, expected_nar, nar, sri};
use flate2::{Compression, Crc, write::DeflateEncoder};
use std::io::Write;

const FILE: u32 = 0o100_644 << 16;

/// One entry, with every field that a test may need to spoil.
#[derive(Clone)]
struct Item {
    name: Vec<u8>,
    local_name: Option<Vec<u8>>,
    host: u8,
    needed: u16,
    flags: u16,
    method: u16,
    external: u32,
    crc: u32,
    size: u32,
    data: Vec<u8>,
    /// Extra fields of the local and the central header.
    extra: [Vec<u8>; 2],
    descriptor: Descriptor,
}

#[derive(Clone, Copy, PartialEq)]
enum Descriptor {
    None,
    Bare,
    Signed,
}

fn crc(data: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(data);
    crc.sum()
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut out = DeflateEncoder::new(Vec::new(), Compression::default());
    out.write_all(data).unwrap();
    out.finish().unwrap()
}

fn stored(name: &str, mode: u32, data: &[u8]) -> Item {
    Item {
        name: name.into(),
        local_name: None,
        host: UNIX,
        needed: 10,
        flags: 0,
        method: STORED,
        external: mode << 16,
        crc: crc(data),
        size: data.len() as u32,
        data: data.to_vec(),
        extra: Default::default(),
        descriptor: Descriptor::None,
    }
}

fn deflated(name: &str, mode: u32, data: &[u8]) -> Item {
    Item {
        method: DEFLATED,
        needed: 20,
        data: deflate(data),
        ..stored(name, mode, data)
    }
}

fn put(out: &mut Vec<u8>, shorts: &[u16]) {
    for short in shorts {
        out.extend(short.to_le_bytes());
    }
}

fn put_wide(out: &mut Vec<u8>, longs: &[u32]) {
    for long in longs {
        out.extend(long.to_le_bytes());
    }
}

/// Local entries, the central directory and the entry count.
fn parts(items: &[Item]) -> (Vec<u8>, Vec<u8>) {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for item in items {
        let offset = out.len() as u32;
        let sizes = [item.crc, item.data.len() as u32, item.size];
        let deferred = item.descriptor != Descriptor::None;
        let flags = item.flags | if deferred { DESCRIPTOR } else { 0 };
        let local = item.local_name.as_ref().unwrap_or(&item.name);
        out.extend(b"PK\x03\x04");
        put(&mut out, &[item.needed, flags, item.method, 0, 0x21]);
        put_wide(&mut out, &if deferred { [0; 3] } else { sizes });
        put(&mut out, &[local.len() as u16, item.extra[0].len() as u16]);
        out.extend(local);
        out.extend(&item.extra[0]);
        out.extend(&item.data);
        if item.descriptor == Descriptor::Signed {
            out.extend(b"PK\x07\x08");
        }
        if deferred {
            put_wide(&mut out, &sizes);
        }

        central.extend(b"PK\x01\x02");
        central.extend([30, item.host]);
        put(&mut central, &[item.needed, flags, item.method, 0, 0x21]);
        put_wide(&mut central, &sizes);
        let lengths = [item.name.len() as u16, item.extra[1].len() as u16];
        put(&mut central, &lengths);
        put(&mut central, &[0, 0, 0]);
        put_wide(&mut central, &[item.external, offset]);
        central.extend(&item.name);
        central.extend(&item.extra[1]);
    }
    (out, central)
}

fn end(out: &mut Vec<u8>, count: u16, len: u32, start: u32, comment: &[u8]) {
    out.extend(b"PK\x05\x06");
    put(out, &[0, 0, count, count]);
    put_wide(out, &[len, start]);
    put(out, &[comment.len() as u16]);
    out.extend(comment);
}

fn zip(items: &[Item]) -> Vec<u8> {
    let (mut out, central) = parts(items);
    let start = out.len() as u32;
    out.extend(&central);
    // `git archive` stores the commit in the comment.
    end(
        &mut out,
        items.len() as u16,
        central.len() as u32,
        start,
        b"0123456789abcdef0123456789abcdef01234567",
    );
    out
}

/// The same archive with a ZIP64 end record, as for 65,535 entries or more.
fn zip64(items: &[Item], short: u16, disks: u32) -> Vec<u8> {
    let (mut out, central) = parts(items);
    let start = out.len() as u32;
    out.extend(&central);
    let record = out.len() as u64;
    out.extend(b"PK\x06\x06");
    out.extend(44u64.to_le_bytes());
    put(&mut out, &[45, 45]);
    put_wide(&mut out, &[0, 0]);
    let count = items.len() as u64;
    for value in [count, count, central.len() as u64, u64::from(start)] {
        out.extend(value.to_le_bytes());
    }
    out.extend(b"PK\x06\x07");
    put_wide(&mut out, &[0]);
    out.extend(record.to_le_bytes());
    put_wide(&mut out, &[disks]);
    end(&mut out, short, central.len() as u32, start, b"");
    out
}

fn dir(name: &str) -> Item {
    stored(name, 0o040_755, b"")
}

/// The tree of the tarball tests, as a GitHub ZIP describes it: plain files
/// and directories have DOS attributes, the others Unix modes.
fn github_style() -> Vec<Item> {
    let dos = |external, item| Item {
        host: 0,
        needed: 10,
        external,
        ..item
    };
    vec![
        dos(0x10, stored("repo-0123/", 0, b"")),
        dos(0, deflated("repo-0123/README", 0, b"hello\n")),
        deflated("repo-0123/bin/run", 0o100_755, b"#!/bin/sh\n"),
        stored("repo-0123/link", 0o120_000, b"README"),
        dos(0, stored("repo-0123/copy", 0, b"hello\n")),
        dos(0x10, stored("repo-0123/empty/", 0, b"")),
    ]
}

fn try_unpack(archive: &[u8]) -> io::Result<Vec<u8>> {
    unpack(archive, TarballLimits::default()).map(|(nar, ..)| nar)
}

fn error(archive: &[u8]) -> (io::ErrorKind, String) {
    let error = try_unpack(archive).unwrap_err();
    (error.kind(), error.to_string())
}

fn file(name: &[u8], executable: bool) -> Vec<u8> {
    let mut tokens: Vec<&[u8]> = vec![b"nix-archive-1", b"(", b"type", b"directory", b"entry"];
    tokens.extend([b"(".as_slice(), b"name", name, b"node", b"(", b"type"]);
    tokens.push(b"regular");
    if executable {
        tokens.extend([b"executable".as_slice(), b""]);
    }
    tokens.extend([b"contents".as_slice(), b"x", b")", b")", b")"]);
    nar(&tokens)
}

#[test]
fn unpacks_like_a_tarball() {
    let expected = expected_nar();
    let archive = zip(&github_style());
    let result = nar_from_zip(&archive, &sri(&expected), TarballLimits::default()).unwrap();
    assert_eq!(result.archive.nar().unwrap(), expected);
    assert_eq!(result.archive.entries(), 7);
    assert_eq!(result.top_level, 1);
    assert_eq!(result.last_modified, 0);

    let error = nar_from_zip(&archive, ANY_HASH, TarballLimits::default()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    // Flake inputs and other tarballs still refuse the format.
    let error = nar_from_tarball(&archive, ANY_HASH, TarballLimits::default()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
}

#[test]
fn keeps_several_top_level_entries() {
    let limits = TarballLimits::default();
    let items = [dir("a/"), stored("b", 0o100_644, b"x")];
    assert_eq!(unpack(&zip(&items), limits).unwrap().1, 2);
}

#[test]
fn reads_data_descriptors() {
    let expected = try_unpack(&zip(&github_style())).unwrap();
    for descriptor in [Descriptor::Bare, Descriptor::Signed] {
        let mut items = github_style();
        for item in &mut items {
            item.descriptor = descriptor;
        }
        assert_eq!(try_unpack(&zip(&items)).unwrap(), expected);
        // The descriptor must repeat the central directory.
        let mut archive = zip(&items[..1]);
        let at = 30
            + items[0].name.len()
            + if descriptor == Descriptor::Signed {
                4
            } else {
                0
            };
        archive[at] ^= 1;
        assert_eq!(error(&archive).1, "inconsistent ZIP headers");
    }
}

#[test]
fn reads_zip64_end_records() {
    let items = github_style();
    let expected = try_unpack(&zip(&items)).unwrap();
    for short in [items.len() as u16, u16::MAX] {
        assert_eq!(try_unpack(&zip64(&items, short, 1)).unwrap(), expected);
    }
    assert_eq!(error(&zip64(&items, 5, 1)).1, "malformed ZIP archive");
    let (kind, _) = error(&zip64(&items, u16::MAX, 2));
    assert_eq!(kind, io::ErrorKind::Unsupported);
}

#[test]
fn maps_attributes_to_modes() {
    let one = |host, external| {
        try_unpack(&zip(&[Item {
            host,
            external,
            ..stored("top/f", 0, b"x")
        }]))
    };
    let plain = file(b"f", false);
    for (host, external) in [(0, 0), (0, 0x21), (10, 0x20), (11, 0x20), (3, FILE)] {
        assert_eq!(one(host, external).unwrap(), plain, "{host} {external:#x}");
    }
    // Only the owner's bit counts, and DOS tools cannot set one.
    assert_eq!(one(3, 0o100_744 << 16).unwrap(), file(b"f", true));
    assert_eq!(one(3, 0o100_655 << 16).unwrap(), plain);
    assert_eq!(one(0, 0o100_755 << 16).unwrap(), plain);
    // Unreadable files, devices, other systems, a volume label.
    for (host, external) in [
        (3, 0o100_200 << 16),
        (3, 0o020_644 << 16),
        (3, 0o040_755 << 16),
        (19, FILE),
        (0, 0x08),
    ] {
        let error = one(host, external).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{host}");
    }
}

#[test]
fn rejects_names_that_would_change_or_escape() {
    for name in [
        "/top/f", "top/../f", "../f", "top/./f", "top//f", "./f", "top/a\nb", "top/f;1", "a\\b",
        "top/a\0b", "",
    ] {
        let error = try_unpack(&zip(&[stored(name, 0o100_644, b"x")])).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::Unsupported
            ),
            "{name:?}: {error}"
        );
    }
    // A backslash after a slash, and a `;` before other text, are kept.
    for name in ["a\\b", "a;1b"] {
        let archive = zip(&[stored(&format!("top/{name}"), 0o100_644, b"x")]);
        assert_eq!(try_unpack(&archive).unwrap(), file(name.as_bytes(), false));
    }
}

#[test]
fn keeps_utf8_names_only_where_unzip_does() {
    let time = [&0x5455u16.to_le_bytes()[..], &[5, 0, 1, 0, 0, 0, 0]].concat();
    let one = |host, flags, extra: [&[u8]; 2], name: &[u8]| {
        let mut item = stored("", 0o100_644, b"x");
        item.name = [b"top/", name].concat();
        (item.host, item.flags) = (host, flags);
        item.external &= if host == UNIX { u32::MAX } else { 0 };
        item.extra = extra.map(<[u8]>::to_vec);
        try_unpack(&zip(&[item]))
    };
    let name = "é漢".as_bytes();
    let expected = file(name, false);
    assert_eq!(one(UNIX, UTF8, [b"", b""], name).unwrap(), expected);
    // `git archive` stores the time in both headers of a DOS entry.
    assert_eq!(one(FAT, UTF8, [&time, &time], name).unwrap(), expected);
    for (host, flags, extra, name) in [
        (UNIX, 0, [&time[..], &time], name),
        (FAT, 0, [&time, &time], name),
        (FAT, UTF8, [&time, b""], name),
        (FAT, UTF8, [b"", &time], name),
        (11, UTF8, [&time, &time], name),
        (UNIX, UTF8, [b"", b""], b"\xe9"),
    ] {
        let error = one(host, flags, extra, name).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{host} {flags}");
    }
}

#[test]
fn rejects_duplicates_and_paths_through_links() {
    let f = stored("top/f", 0o100_644, b"x");
    for items in [
        vec![f.clone(), f.clone()],
        vec![f.clone(), stored("top/f/g", 0o100_644, b"x")],
        vec![
            stored("top/l", 0o120_777, b"/etc"),
            stored("top/l/g", 0o100_644, b"x"),
        ],
    ] {
        assert_eq!(error(&zip(&items)).0, io::ErrorKind::InvalidData);
    }
    // Two records for one local entry.
    let (mut out, mut central) = parts(&[f]);
    let start = out.len() as u32;
    central.extend(central.clone());
    out.extend(&central);
    end(&mut out, 2, central.len() as u32, start, b"");
    assert_eq!(error(&out).0, io::ErrorKind::InvalidData);
}

#[test]
fn rejects_overlapping_entries() {
    // The second entry is hidden in the stored data of the first.
    let inner = stored("top/b", 0o100_644, b"x");
    let (hidden, record) = parts(&[inner]);
    let outer = stored("top/a", 0o100_644, &hidden);
    let shift = 30 + outer.name.len() as u32;
    let (mut out, mut central) = parts(&[outer]);
    let start = out.len() as u32;
    let at = central.len() + 42;
    central.extend(record);
    central[at..at + 4].copy_from_slice(&shift.to_le_bytes());
    out.extend(&central);
    end(&mut out, 2, central.len() as u32, start, b"");
    assert_eq!(error(&out).1, "overlapping ZIP entries");
}

/// The same local entries, listed once for each of `offsets`.
fn listed_at(items: &[Item], offsets: &[u32]) -> Vec<u8> {
    let (mut out, _) = parts(items);
    let mut central = Vec::new();
    for (index, offset) in offsets.iter().enumerate() {
        let (_, mut record) = parts(&items[index.min(items.len() - 1)..][..1]);
        record[42..46].copy_from_slice(&offset.to_le_bytes());
        central.extend(record);
    }
    let start = out.len() as u32;
    out.extend(&central);
    let count = offsets.len() as u16;
    end(&mut out, count, central.len() as u32, start, b"");
    out
}

// Unpacking any of these entries fails with another error, so this one shows
// that none was unpacked.
#[test]
fn finds_overlaps_before_unpacking() {
    let mut damaged = deflated("top/d/", 0o040_755, b"");
    damaged.data = vec![0xff; 4];
    let items = [damaged];
    assert_eq!(error(&zip(&items)).1, "malformed ZIP archive");
    assert_eq!(
        error(&listed_at(&items, &[0; 1000])).1,
        "overlapping ZIP entries"
    );
    // Nor is a header read inside another entry. There is none at byte 1.
    assert_eq!(error(&listed_at(&items, &[1])).1, "malformed ZIP archive");
    assert_eq!(
        error(&listed_at(&items, &[1, 0])).1,
        "overlapping ZIP entries"
    );

    // An entry extends to the end of its data descriptor.
    let mut first = stored("top/a", 0o100_644, b"x");
    first.descriptor = Descriptor::Signed;
    first.crc ^= 1;
    let len = parts(std::slice::from_ref(&first)).0.len() as u32;
    let items = [first, stored("top/b", 0o100_644, b"y")];
    assert_eq!(
        error(&listed_at(&items, &[0, len])).1,
        "ZIP entry checksum mismatch"
    );
    assert_eq!(
        error(&listed_at(&items, &[0, len - 1])).1,
        "overlapping ZIP entries"
    );
}

#[test]
fn counts_the_bytes_that_are_really_read() {
    let text = [b'x'; 100];
    for item in [
        stored("top/f", 0o100_644, &text),
        deflated("top/f", 0o100_644, &text),
    ] {
        let (contents, central) = parts(std::slice::from_ref(&item));
        let unpack = |compressed, unpacked| {
            let mut entry = Entry::read(&mut Fields(&central)).unwrap();
            entry.locate(&contents).unwrap();
            let mut work = Work {
                compressed,
                unpacked,
            };
            entry.unpack(&mut Tree::new(TarballLimits::default()), &mut work)?;
            io::Result::Ok((work.compressed, work.unpacked))
        };
        let len = item.data.len();
        assert_eq!(unpack(len + 1, 102).unwrap(), (1, 2));
        for (compressed, unpacked) in [(len - 1, 100), (len, 99)] {
            let error = unpack(compressed, unpacked).unwrap_err();
            assert_eq!(error.to_string(), "ZIP contents exceed size limit");
        }
    }
    // A stream with no output still counts as read.
    let empty = deflated("top/d/", 0o040_755, b"");
    let (contents, central) = parts(&[empty]);
    let mut entry = Entry::read(&mut Fields(&central)).unwrap();
    entry.locate(&contents).unwrap();
    let mut work = Work {
        compressed: 0,
        unpacked: 0,
    };
    let mut tree = Tree::new(TarballLimits::default());
    let error = entry.unpack(&mut tree, &mut work).unwrap_err();
    assert_eq!(error.to_string(), "ZIP contents exceed size limit");
}

#[test]
fn accepts_any_order_and_gaps() {
    let expected = expected_nar();
    for method in [STORED, DEFLATED] {
        let mut items = github_style();
        for item in &mut items {
            if item.method != method {
                let mut stream = item.data.as_slice();
                item.data = if method == STORED {
                    let mut data = Vec::new();
                    flate2::read::DeflateDecoder::new(&mut stream)
                        .read_to_end(&mut data)
                        .unwrap();
                    data
                } else {
                    deflate(stream)
                };
                item.method = method;
                item.needed = 20;
            }
        }
        assert_eq!(try_unpack(&zip(&items)).unwrap(), expected);
        for gap in [0, 7] {
            // The local entries are in the opposite order of the directory.
            let (mut out, mut records) = (vec![0; gap], Vec::new());
            for item in items.iter().rev() {
                let (local, mut record) = parts(std::slice::from_ref(item));
                record[42..46].copy_from_slice(&(out.len() as u32).to_le_bytes());
                out.extend(local);
                out.extend(vec![0; gap]);
                records.insert(0, record);
            }
            let central = records.concat();
            let start = out.len() as u32;
            out.extend(&central);
            end(
                &mut out,
                items.len() as u16,
                central.len() as u32,
                start,
                b"",
            );
            assert_eq!(try_unpack(&out).unwrap(), expected, "{method} {gap}");
        }
    }
}

#[test]
fn rejects_unsupported_features() {
    let extra = |id: u16| [id.to_le_bytes(), 0u16.to_le_bytes()].concat();
    let spoil: [fn(&mut Item); 5] = [
        |item| item.flags = ENCRYPTED,
        |item| item.flags = 1 << 5,
        |item| item.flags = 1 << 13,
        |item| item.method = 12,
        |item| item.needed = 46,
    ];
    for change in spoil {
        let mut item = stored("top/f", 0o100_644, b"x");
        change(&mut item);
        assert_eq!(error(&zip(&[item])).0, io::ErrorKind::Unsupported);
    }
    for id in [0x0001, 0x7075, 0x756e] {
        for side in [0, 1] {
            let mut item = stored("top/f", 0o100_644, b"x");
            item.extra[side] = extra(id);
            assert_eq!(error(&zip(&[item])).0, io::ErrorKind::Unsupported);
        }
    }
    // Times and owners are ignored, but must be well formed.
    let mut item = stored("top/f", 0o100_644, b"x");
    item.extra = [extra(0x5455), extra(0x7875)];
    let archive = zip(std::slice::from_ref(&item));
    assert_eq!(try_unpack(&archive).unwrap(), file(b"f", false));
    item.extra[0].pop();
    assert_eq!(error(&zip(&[item])).0, io::ErrorKind::InvalidData);
}

#[test]
fn rejects_headers_that_disagree() {
    let mut renamed = stored("top/f", 0o100_644, b"x");
    renamed.local_name = Some(b"top/g".to_vec());
    assert_eq!(error(&zip(&[renamed])).1, "inconsistent ZIP headers");
    // Flags, method, CRC and both sizes of the local header.
    for at in [6, 8, 14, 18, 22] {
        let mut archive = zip(&[stored("top/f", 0o100_644, b"x")]);
        archive[at] ^= 2;
        assert_eq!(error(&archive).1, "inconsistent ZIP headers", "{at}");
    }
}

#[test]
fn checks_contents() {
    let good = deflated("top/f", 0o100_644, &b"x".repeat(100));
    let edit = |change: fn(&mut Item)| {
        let mut item = good.clone();
        change(&mut item);
        error(&zip(&[item])).0
    };
    let invalid = io::ErrorKind::InvalidData;
    let eof = io::ErrorKind::UnexpectedEof;
    assert!(try_unpack(&zip(std::slice::from_ref(&good))).is_ok());
    assert_eq!(edit(|item| item.crc ^= 1), invalid);
    // Longer and shorter than declared.
    assert_eq!(edit(|item| item.size -= 1), invalid);
    assert!(matches!(edit(|item| item.size += 1), k if k == invalid || k == eof));
    // Truncated, and followed by other data.
    assert_eq!(edit(|item| item.data.truncate(3)), invalid);
    assert_eq!(edit(|item| item.data.push(0)), invalid);
    assert_eq!(edit(|item| item.data = vec![0xff; 4]), invalid);
    // Stored data must have the declared size.
    let mut item = stored("top/f", 0o100_644, b"xy");
    item.size = 1;
    assert_eq!(error(&zip(&[item])).0, invalid);
    // Directories have none.
    assert_eq!(error(&zip(&[stored("d/", 0o040_755, b"x")])).0, invalid);
    assert_eq!(error(&zip(&[deflated("d/", 0o040_755, b"x")])).0, invalid);
}

// Python's zipfile writes these, and Info-ZIP's unzip 6.00 unpacks them.
#[test]
fn directories_may_be_deflated() {
    let file = stored("top/f", 0o100_644, b"x");
    let expected = try_unpack(&zip(&[dir("top/"), file.clone()])).unwrap();
    let directory = deflated("top/", 0o040_755, b"");
    assert!(!directory.data.is_empty());
    let with = |directory: &Item| try_unpack(&zip(&[directory.clone(), file.clone()]));
    assert_eq!(with(&directory).unwrap(), expected);
    // The stream must be complete, empty and followed by nothing.
    let changes: [fn(&mut Item); 5] = [
        |item| item.crc ^= 1,
        |item| item.data.clear(),
        |item| item.data.push(0),
        |item| item.data = deflate(b"x"),
        |item| item.method = STORED,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut directory = directory.clone();
        change(&mut directory);
        let kind = with(&directory).unwrap_err().kind();
        assert!(
            matches!(
                kind,
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ),
            "{index}: {kind:?}"
        );
    }
}

#[test]
fn checks_link_targets() {
    let link = |target: &[u8]| try_unpack(&zip(&[dir("top/"), stored("top/l", 0o120_777, target)]));
    assert!(link(&[b'a'; MAX_PATH - 1]).is_ok());
    for target in [&b""[..], b"a\0b", &[b'a'; MAX_PATH]] {
        let kind = link(target).unwrap_err().kind();
        assert_eq!(kind, io::ErrorKind::InvalidData);
    }
}

// Info-ZIP's unzip 6.00 unpacks the first two and misreads the third.
#[test]
fn comments_may_end_in_a_signature() {
    let archive = zip(&[stored("top/f", 0o100_644, b"x")]);
    let expected = try_unpack(&archive).unwrap();
    let with_comment = |comment: &[u8]| {
        let mut archive = archive[..archive.len() - 40 - 2].to_vec();
        put(&mut archive, &[comment.len() as u16]);
        archive.extend(comment);
        archive
    };
    let short = [b"PK\x05\x06", &[b'x'; 17][..]].concat();
    for comment in [b"see PK\x05\x06 here", &short[..]] {
        assert_eq!(try_unpack(&with_comment(comment)).unwrap(), expected);
    }
    let long = [b"PK\x05\x06", &[b'x'; 18][..]].concat();
    try_unpack(&with_comment(&long)).unwrap_err();
}

#[test]
fn rejects_bad_end_records() {
    let archive = zip(&[stored("top/f", 0o100_644, b"x")]);
    let invalid = io::ErrorKind::InvalidData;
    let mut longer = archive.clone();
    longer.push(0);
    assert_eq!(error(&longer).0, invalid);
    assert_eq!(error(&archive[..archive.len() - 1]).0, invalid);
    assert_eq!(error(b"").0, invalid);
    assert_eq!(error(&zip(&[])).1, "empty ZIP archive");
    // Data in front moves every offset.
    assert_eq!(error(&[b"#!", &archive[..]].concat()).0, invalid);
    let at = archive.len() - 40 - 22;
    // Another disk, another count, then a longer directory.
    for (field, kind) in [
        (4, io::ErrorKind::Unsupported),
        (8, io::ErrorKind::Unsupported),
        (12, invalid),
        (16, invalid),
    ] {
        let mut archive = archive.clone();
        archive[at + field] ^= 1;
        assert_eq!(error(&archive).0, kind, "{field}");
    }
    // Both counts are larger than the directory.
    let mut more = archive;
    more[at + 8] = 2;
    more[at + 10] = 2;
    assert_eq!(error(&more).0, invalid);
}

#[test]
fn enforces_limits() {
    let items: Vec<_> = (0..4)
        .map(|i| stored(&format!("top/{i}"), 0o100_644, b""))
        .collect();
    let limits = |nar_bytes, entries| TarballLimits { nar_bytes, entries };
    let failure = |items: &[Item], limits| unpack(&zip(items), limits).unwrap_err().to_string();
    assert!(failure(&items, limits(1 << 20, 3)).contains("entry limit"));
    // The directory "top" counts too.
    assert!(failure(&items, limits(1 << 20, 4)).contains("entry limit"));
    let zeros = [deflated("top/f", 0o100_644, &vec![0; 1 << 16])];
    assert!(unpack(&zip(&zeros), limits(1 << 17, 10)).is_ok());
    assert!(unpack(&zip(&zeros), limits(1 << 15, 10)).is_err());
}
