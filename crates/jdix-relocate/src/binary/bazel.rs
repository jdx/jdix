//! Bazel's program on Linux: an ELF launcher with a ZIP archive behind it,
//! read as PKWARE's published APPNOTE describes ZIP files. The archive has
//! what the launcher unpacks to the user's cache and runs from there: Bazel's
//! server, a JAR file, and tools: C++ programs, scripts and rules. Nixpkgs
//! builds them, so they name their loader, libraries and shell in the store.
//!
//! Every member is read, also those in archives in it, and changed as the
//! file it is. A changed member is compressed again, with its new CRC-32, and
//! everything behind it moves. Nothing follows the archive.
//!
//! The launcher unpacks into a directory named after the text in the member
//! `install_base_key`, and doesn't unpack again if it is there. Runs of
//! nixpkgs' Bazel showed this. So changed members need another key: with the
//! old one, two prefixes, or one and a Bazel in `/nix/store`, would run each
//! other's files. The new one is a digest of all members.
//!
//! Which bytes a compressor writes depends on its version, which a program
//! that uses this library chooses. So an existing file is right if its members
//! have the right contents, however they are compressed.

use super::zipapp::{self, Archive, Member};
use super::{
    digests::{Digests, Search},
    qcow2,
};
use crate::tree::input_limit;
use crate::{Report, paths, paths::Paths, unsupported};
use flate2::{Compression, Crc, Decompress, FlushDecompress, Status, write::DeflateEncoder};
use memchr::memmem;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Write};

/// The start of a file that is an archive.
const ARCHIVE: &[u8] = b"PK\x03\x04";
const KEY: &[u8] = b"install_base_key";
/// The key is an MD5 digest as text.
const KEY_LEN: usize = 32;
/// How deep archives can be in each other. The server has one with Bazel's
/// built-in rules.
const DEPTH: usize = 4;

/// The new contents of members, by their place in the archive.
type Changes = BTreeMap<usize, Vec<u8>>;

/// Bazel's program with every store reference rewritten. `None` for any other
/// file, and for one that [zipapp::in_elf] accepts or that has no reference in
/// plain text.
///
/// `existing` is an earlier result to verify.
pub(crate) fn rewrite(
    bytes: &[u8],
    paths: &Paths,
    report: &mut Report,
    existing: impl FnOnce() -> Option<Vec<u8>>,
) -> io::Result<Option<Vec<u8>>> {
    if !bytes.starts_with(b"\x7fELF") {
        return Ok(None);
    }
    let Some(archive) = Archive::find(bytes) else {
        return Ok(None);
    };
    let mut keys = (archive.members.iter().enumerate()).filter(|(_, member)| member.name == KEY);
    let (Some((key, member)), None) = (keys.next(), keys.next()) else {
        return Ok(None);
    };
    let is_key = |text: &[u8]| {
        let digit = |byte: &u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        text.len() == KEY_LEN && text.iter().all(digit)
    };
    if member.deflated
        || !is_key(member.data)
        || archive.range.end != bytes.len()
        || paths::next_reference(bytes, 0).is_none()
        || zipapp::in_elf(bytes).is_some()
    {
        return Ok(None);
    }

    let mut file = bytes[..archive.range.start].to_vec();
    if zipapp::has_archive(&file) {
        return Err(unsupported("another ZIP archive in Bazel's program"));
    }
    let rewritten = super::rewrite_file(&mut file, paths, report, || Ok(None))?;
    if !rewritten.checksums.is_empty() {
        return Err(unsupported("V8 startup snapshot in Bazel's program"));
    }
    if !rewritten.changed {
        report.elf_files_changed += 1;
    }
    let mut seen = Seen {
        left: input_limit(),
        digests: Digests::default(),
    };
    let mut digest = Sha256::new();
    let mut changes = members(
        bytes,
        &archive,
        paths,
        &mut seen,
        DEPTH,
        |name, contents| {
            digest.update(Sha256::digest(name));
            digest.update(Sha256::digest(contents));
        },
    )?;
    if !changes.is_empty() {
        // The key changes too.
        if (archive.members.iter()).any(|member| signed_file(member.name).as_deref() == Some(KEY)) {
            return Err(unsupported("Bazel's install_base_key is signed"));
        }
        if !seen.digests.change("install_base_key", member.data) {
            return Err(too_many());
        }
    }
    let search = seen.digests.search();
    let found = match changes.is_empty() {
        true => None,
        false => (search.find(bytes)).or_else(|| digest_inside(&archive, &search)),
    };
    if let Some(name) = found {
        return Err(unsupported(format!(
            "{name}: store reference in a file whose checksum is in Bazel's program"
        )));
    }
    if !changes.is_empty() {
        let mut new = data_encoding::HEXLOWER.encode(&digest.finalize());
        new.truncate(KEY_LEN);
        changes.insert(key, new.into_bytes());
    }
    append(&mut file, bytes, &archive, &changes, existing().as_deref())?;
    Ok(Some(file))
}

/// Add the archive in `bytes` to `file`, which has everything before it, with
/// `changes`. If a member has the right contents in the file `existing`, it is
/// taken from there as it is.
fn append(
    file: &mut Vec<u8>,
    bytes: &[u8],
    archive: &Archive<'_>,
    changes: &Changes,
    existing: Option<&[u8]>,
) -> io::Result<()> {
    let existing = existing.and_then(Archive::find);
    let existing = existing.filter(|found| found.members.len() == archive.members.len());
    let mut directory = bytes[archive.central..].to_vec();
    let put = |bytes: &mut [u8], at: usize, value: u32| {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    };
    // An offset may count from the start of the file or of the archive.
    let shift = |bytes: &mut [u8], at: usize, old: usize, new: usize| {
        let offset = (zipapp::word(bytes, at) as usize + new).checked_sub(old);
        // All ones would mean ZIP64.
        let offset = offset.filter(|&at| at < u32::MAX as usize);
        put(bytes, at, offset.ok_or_else(too_large)? as u32);
        Ok::<_, io::Error>(())
    };
    for (n, member) in archive.members.iter().enumerate() {
        let start = file.len();
        let header = member.header - archive.central;
        shift(&mut directory, header + 42, member.start, start)?;
        let Some(contents) = changes.get(&n) else {
            file.extend(&bytes[member.start..member.end]);
            continue;
        };
        let there = existing.as_ref().map(|existing| &existing.members[n]);
        let there = there.filter(|there| {
            there.deflated && inflate(there).is_some_and(|there| there == *contents)
        });
        let data = match there {
            _ if !member.deflated => Cow::Borrowed(&contents[..]),
            Some(there) => Cow::Borrowed(there.data),
            None => {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(contents)?;
                Cow::Owned(encoder.finish()?)
            }
        };
        let size = u32::try_from(data.len()).map_err(|_| too_large())?;
        let sum = crc(contents);
        file.extend(&bytes[member.start..member.end - member.data.len()]);
        put(file, start + 14, sum);
        put(file, start + 18, size);
        put(&mut directory, header + 16, sum);
        put(&mut directory, header + 20, size);
        file.extend(&*data);
    }
    let end = archive.end - archive.central;
    shift(&mut directory, end + 16, archive.central, file.len())?;
    file.extend(directory);
    // A later check reads the file whole.
    if file.len() as u64 > input_limit() {
        return Err(too_large());
    }
    Ok(())
}

fn too_many() -> io::Error {
    unsupported("too many files with a store reference in Bazel's archive")
}

fn too_large() -> io::Error {
    unsupported("Bazel's program gets too large")
}

fn crc(contents: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(contents);
    crc.sum()
}

/// The contents of the deflated `member`, if they have the recorded size and
/// nothing follows them.
fn inflate(member: &Member<'_>) -> Option<Vec<u8>> {
    if u64::from(member.size) > input_limit() {
        return None;
    }
    // One more byte shows that there is more.
    let mut contents = vec![0; member.size as usize + 1];
    let mut stream = Decompress::new(false);
    let status = stream
        .decompress(member.data, &mut contents, FlushDecompress::Finish)
        .ok()?;
    let whole = status == Status::StreamEnd
        && stream.total_in() == member.data.len() as u64
        && stream.total_out() == u64::from(member.size);
    contents.pop();
    whole.then_some(contents)
}

/// A file that changes and has its digest in a compressed member of `archive`
/// or of an archive in it. All else can be found without unpacking.
fn digest_inside<'a>(archive: &Archive<'_>, search: &Search<'a>) -> Option<&'a str> {
    archive.members.iter().find_map(|member| {
        let contents = match member.deflated {
            true => Cow::Owned(inflate(member)?),
            false => Cow::Borrowed(member.data),
        };
        let found = match member.deflated {
            true => search.find(&contents),
            false => None,
        };
        // [members] has read it, and how deep they are in each other.
        found.or_else(|| match contents.starts_with(ARCHIVE) {
            true => digest_inside(&Archive::find(&contents)?, search),
            false => None,
        })
    })
}

/// What was read so far of the program and all archives in it.
struct Seen {
    /// How much more may be unpacked.
    left: u64,
    digests: Digests,
}

/// Read every member of `archive`, which is in `bytes`, and rewrite those with
/// store references. Calls `each` with the name and new contents of every
/// member.
///
/// The archive must be accounted for to its last byte, and must have no
/// reference in its headers.
fn members(
    bytes: &[u8],
    archive: &Archive<'_>,
    paths: &Paths,
    seen: &mut Seen,
    depth: usize,
    mut each: impl FnMut(&[u8], &[u8]),
) -> io::Result<Changes> {
    let whole = &bytes[archive.range.clone()];
    if zipapp::has_wide_reference(whole) {
        return Err(unsupported("store reference in UTF-16 in Bazel's archive"));
    }
    if archive.has_another(bytes) {
        return Err(unsupported(
            "another ZIP archive in a header of Bazel's archive",
        ));
    }
    let mut offset = archive.range.start;
    while let Some(found) = paths::next_reference(bytes, offset) {
        offset = found.end;
        let after = (archive.members).partition_point(|member| member.start <= found.start);
        let data = after.checked_sub(1).map(|at| {
            let member = &archive.members[at];
            member.end - member.data.len()..member.end
        });
        if data.is_none_or(|data| found.start < data.start || found.end > data.end) {
            return Err(unsupported(
                "store reference in a header of Bazel's archive",
            ));
        }
    }
    let mut changes = Changes::new();
    let mut signed = false;
    let mut at = archive.range.start;
    for (n, member) in archive.members.iter().enumerate() {
        let name = String::from_utf8_lossy(member.name);
        let named = |error: io::Error| io::Error::new(error.kind(), format!("{name}: {error}"));
        let damaged = || named(unsupported("damaged member of Bazel's archive"));
        seen.left = (seen.left.checked_sub(u64::from(member.size)))
            .ok_or_else(|| unsupported("Bazel's archive has too much to unpack"))?;
        // A descriptor behind the data would need the new sizes too.
        if member.streamed {
            return Err(named(unsupported(
                "member of Bazel's archive that was written as a stream",
            )));
        }
        if member.start != at {
            return Err(damaged());
        }
        at = member.end;
        let contents = match member.deflated {
            true => Cow::Owned(inflate(member).ok_or_else(damaged)?),
            false => Cow::Borrowed(member.data),
        };
        if contents.len() != member.size as usize || crc(&contents) != member.crc {
            return Err(damaged());
        }
        signed |= is_signature(&name, &contents);
        let new = rewrite_member(&contents, paths, seen, depth).map_err(named)?;
        each(member.name, new.as_deref().unwrap_or(&contents));
        if let Some(new) = new {
            if !seen.digests.change(&name, &contents) {
                return Err(too_many());
            }
            changes.insert(n, new);
        }
    }
    if at != archive.central {
        return Err(unsupported("gap in Bazel's archive"));
    }
    if signed && !changes.is_empty() {
        return Err(unsupported("store reference in a signed JAR file"));
    }
    let signed: HashSet<_> = (archive.members.iter())
        .filter_map(|member| signed_file(member.name))
        .collect();
    for &n in changes.keys() {
        let name = archive.members[n].name;
        // A signature that changes is as wrong as one of a file that changes.
        if signed_file(name).is_some() || signed.contains(&name.to_ascii_lowercase()) {
            let name = String::from_utf8_lossy(name);
            return Err(unsupported(format!(
                "{name}: store reference in a signed file"
            )));
        }
    }
    Ok(changes)
}

/// What the name of a file with a signature adds to that of the signed file.
const SIGNATURES: [&[u8]; 7] = [
    b".asc",
    b".minisig",
    b".p7s",
    b".sig",
    b".sign",
    b".sigstore",
    b".sigstore.json",
];

/// The file that `name` has a signature of by its name, both in lower case.
fn signed_file(name: &[u8]) -> Option<Vec<u8>> {
    let name = name.to_ascii_lowercase();
    let signed = SIGNATURES.iter().find_map(|kind| name.strip_suffix(*kind));
    signed.map(<[u8]>::to_vec)
}

/// The starts of signatures in a text: of OpenPGP, of OpenSSH, and of CMS under
/// its three names.
const SIGNATURE_BLOCKS: [&[u8]; 5] = [
    b"-----BEGIN PGP SIGN",
    b"-----BEGIN SSH SIGNATURE",
    b"-----BEGIN PKCS7",
    b"-----BEGIN PKCS #7",
    b"-----BEGIN CMS",
];

/// Whether a member of a JAR file has digests of others, as the JAR File
/// Specification describes them.
fn is_signature(name: &str, contents: &[u8]) -> bool {
    let name = name.to_ascii_uppercase();
    let Some(name) = name.strip_prefix("META-INF/") else {
        return false;
    };
    match name {
        "MANIFEST.MF" => memmem::find(&contents.to_ascii_uppercase(), b"-DIGEST").is_some(),
        _ => {
            let kinds = [".SF", ".RSA", ".DSA", ".EC"];
            kinds.iter().any(|kind| name.ends_with(kind)) || name.starts_with("SIG-")
        }
    }
}

/// The new contents of a member, as long as the old ones, or `None` if it has
/// no store reference. Refused if one could go unseen.
fn rewrite_member(
    contents: &[u8],
    paths: &Paths,
    seen: &mut Seen,
    depth: usize,
) -> io::Result<Option<Vec<u8>>> {
    if contents.starts_with(ARCHIVE) {
        return rewrite_archive(contents, paths, seen, depth);
    }
    if zipapp::has_wide_reference(contents) {
        return Err(unsupported("store reference in UTF-16 in Bazel's archive"));
    }
    let reference = paths::next_reference(contents, 0).is_some();
    if contents.starts_with(b"!<arch>\n") {
        // Its members are in it as they are.
        return match !reference && is_plain_library(contents) {
            true => Ok(None),
            false => Err(unsupported("static library in Bazel's archive")),
        };
    }
    // The header of a disk image looks like one of LZMA.
    let is_disk = contents.starts_with(qcow2::MAGIC);
    if is_disk {
        qcow2::check(contents)
            .map_err(|why| unsupported(format!("QCOW2 disk image in Bazel's archive has {why}")))?;
    }
    if !is_disk && zipapp::is_packed(contents) || zipapp::has_archive(contents) {
        return Err(unsupported("compressed file in Bazel's archive"));
    }
    if !reference {
        return Ok(None);
    }
    let mut contents = contents.to_vec();
    if contents.starts_with(b"\x7fELF") {
        // Counted with the program it is in.
        let report = &mut Report::default();
        // A damaged one is a file that can't be changed, like any other here.
        let rewritten = super::rewrite_file(&mut contents, paths, report, || Ok(None))
            .map_err(|error| unsupported(error.to_string()))?;
        if !rewritten.checksums.is_empty() {
            return Err(unsupported("V8 startup snapshot in Bazel's archive"));
        }
    } else if contents.starts_with(&CLASS) {
        rewrite_class(&mut contents, paths)?;
    } else if is_text(&contents) {
        if (SIGNATURE_BLOCKS.iter()).any(|start| memmem::find(&contents, start).is_some()) {
            return Err(unsupported("store reference in a signed text"));
        }
        // No line gets longer, so none exceeds the kernel's limit for the
        // line that names a script's interpreter.
        paths.rewrite(&mut contents)?;
    } else {
        return Err(unsupported(
            "store reference in an unsupported file in Bazel's archive",
        ));
    }
    Ok(Some(contents))
}

/// [rewrite_member] for one that is an archive itself. Members that change
/// must be stored, so nothing moves in it.
fn rewrite_archive(
    contents: &[u8],
    paths: &Paths,
    seen: &mut Seen,
    depth: usize,
) -> io::Result<Option<Vec<u8>>> {
    let refused = || unsupported("ZIP archive that can't be read in Bazel's archive");
    let depth = depth.checked_sub(1).ok_or_else(refused)?;
    let archive = Archive::find(contents).ok_or_else(refused)?;
    if archive.range != (0..contents.len()) {
        return Err(refused());
    }
    let mut patches = Vec::new();
    for (n, new) in members(contents, &archive, paths, seen, depth, |_, _| ())? {
        let member = &archive.members[n];
        if member.deflated {
            return Err(unsupported(
                "store reference in a compressed member of an archive in Bazel's archive",
            ));
        }
        let sum = crc(&new).to_le_bytes();
        patches.push((member.start + 14, sum.to_vec()));
        patches.push((member.header + 16, sum.to_vec()));
        patches.push((member.end - member.data.len(), new));
    }
    if patches.is_empty() {
        return Ok(None);
    }
    let mut contents = contents.to_vec();
    for (at, new) in patches {
        contents[at..at + new.len()].copy_from_slice(&new);
    }
    Ok(Some(contents))
}

/// Whether `contents` are a text: UTF-8, without control characters other than
/// tabs and ends of lines.
fn is_text(contents: &[u8]) -> bool {
    std::str::from_utf8(contents).is_ok_and(|text| {
        !text.contains(|c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    })
}

/// Whether every member of a static library can be found, and none is an
/// archive or compressed.
fn is_plain_library(bytes: &[u8]) -> bool {
    const HEADER: usize = 60;
    let mut at = 8;
    while at < bytes.len() {
        let Some(header) = bytes.get(at..at + HEADER) else {
            return false;
        };
        let size = std::str::from_utf8(&header[48..58]).ok();
        let size = size.and_then(|size| size.trim_end().parse::<usize>().ok());
        let start = at + HEADER;
        let end = size.and_then(|size| start.checked_add(size));
        let Some(member) = end.and_then(|end| bytes.get(start..end)) else {
            return false;
        };
        if !header.ends_with(b"`\n") || zipapp::is_packed(member) || zipapp::has_archive(member) {
            return false;
        }
        at = start + member.len().next_multiple_of(2);
    }
    true
}

/// What a class file of Java starts with.
const CLASS: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];

/// Rewrite the store references in a class file, as chapter 4 of the Java
/// Virtual Machine Specification describes it. Every one must be in a string
/// of its constant pool. Strings have their length in front, which stays.
///
/// Compilers turn a `switch` on strings into one on their hash codes, which
/// the documentation of Java's `String` defines. A `tableswitch` only has the
/// lowest and the highest, so they can't all be found. But the code must get
/// the hash code of its own string, so a class that changes and names a
/// `hashCode` method is refused. So is one with the hash code of a string that
/// changes, which code may compare with one it got in another way.
fn rewrite_class(bytes: &mut [u8], paths: &Paths) -> io::Result<()> {
    let strings = class_strings(bytes).ok_or_else(|| unsupported("damaged Java class file"))?;
    let mut offset = 0;
    while let Some(found) = paths::next_reference(bytes, offset) {
        offset = found.end;
        let after = strings.partition_point(|string| string.start <= found.start);
        if !after
            .checked_sub(1)
            .is_some_and(|at| found.end <= strings[at].end)
        {
            return Err(unsupported("store reference in the code of a Java class"));
        }
    }
    let hashes = strings
        .iter()
        .any(|string| bytes[string.clone()] == *b"hashCode");
    let mut codes = BTreeSet::new();
    for string in strings {
        let string = &mut bytes[string];
        let code = hash_code(string);
        // The strings differ from UTF-8 only in zeros, which no path has, and
        // characters that UTF-8 writes with four bytes.
        if !paths.rewrite(string)? {
            continue;
        }
        if string.iter().any(|&byte| byte >= 0xf0) {
            return Err(unsupported(
                "characters outside Unicode's basic plane in a path of a Java class",
            ));
        }
        codes.insert(code.to_be_bytes());
    }
    if !codes.is_empty() && (hashes || bytes.windows(4).any(|word| codes.contains(word))) {
        return Err(unsupported("hash codes in a Java class with a store path"));
    }
    Ok(())
}

/// What Java's `String.hashCode` returns for a string of a class file, whose
/// characters have at most three bytes.
fn hash_code(string: &[u8]) -> u32 {
    let mut code = 0_u32;
    let mut unit = 0;
    for (at, &byte) in string.iter().enumerate() {
        unit = match byte {
            0x80..=0xbf => unit << 6 | u32::from(byte & 0x3f),
            0xc0..=0xdf => u32::from(byte & 0x1f),
            0xe0.. => u32::from(byte & 0x0f),
            _ => u32::from(byte),
        };
        // The last byte of a character.
        if string.get(at + 1).is_none_or(|next| next & 0xc0 != 0x80) {
            code = code.wrapping_mul(31).wrapping_add(unit);
        }
    }
    code
}

/// Where the strings in a class file's constant pool are.
fn class_strings(bytes: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    let short = |at: usize| {
        let bytes = bytes.get(at..at + 2)?;
        Some(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
    };
    let mut strings = Vec::new();
    // The first constant is number 1. Numbers of 64 bits count as two.
    let (count, mut n, mut at) = (short(8)?, 1, 10);
    while n < count {
        let start = at + 1;
        let size = match *bytes.get(at)? {
            1 => {
                let end = start + 2 + short(start)?;
                strings.push(start + 2..end);
                end - start
            }
            3 | 4 | 9..=12 | 17 | 18 => 4,
            5 | 6 => {
                n += 1;
                8
            }
            7 | 8 | 16 | 19 | 20 => 2,
            15 => 3,
            _ => return None,
        };
        n += 1;
        at = start + size;
    }
    (at <= bytes.len()).then_some(strings)
}
