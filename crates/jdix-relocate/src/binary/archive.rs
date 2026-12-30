//! Static libraries: GNU archives of ELF relocatable objects, and BSD
//! archives of arm64 Mach-O objects as produced by Apple's toolchain. Both can
//! hold [bitcode], which has a wrapper in the second kind.
//! Nothing moves. A path is only rewritten in place, at the same width, in an
//! object's string literals, so member sizes, header fields, symbol table
//! offsets and each object's own offsets and relocation records stay valid.
//! OCaml's native compiler puts string literals in the writable data section;
//! those count when the unit's data, delimited by its own symbols, reads as a
//! whole. That layout comes from comparing the archives of released compilers.
//! In a Mach-O object, the strings of debug information count too. Its line
//! tables name a header below `/nix` as the folder `/nix` and the rest, which
//! can't be relocated in place, so its hash is removed as in [bitcode].
//! C compilers put a named character array in the read-only data section, next
//! to numbers; one counts when its symbol delimits nothing but text. A
//! compiler can also copy parts of a string or array into instructions. Those
//! parts are not found and keep the original bytes, as in linked programs.
//! The one text in constants of 16 bytes that counts is Clang's resource
//! directory, see [constants]. The one array that counts although code copies
//! it is the path of OpenSSL in .NET, see [openssl_shim]. The one array that
//! counts although it is not text is Janet's image, see [janet].
//! A GNU archive can also hold WebAssembly objects, see [wasm].
//! Validate the entire archive against the original bytes before mapping a
//! single path.
use super::bitcode;
use super::constants::{self, Text};
use super::janet;
use super::openssl_shim;
use super::wasm;
use crate::paths::{NAME_AT, NIX32, Paths, SHORTEST_REFERENCE, STORE, next_reference};
use crate::source::Source;
use crate::unsupported;
use object::read::elf::{FileHeader, Rel, Rela, SectionHeader, SectionTable, Sym};
use object::read::macho::{MachHeader, Nlist, Section};
use object::{LittleEndian as LE, SectionIndex, elf, macho, pod};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;

/// The folder of the store, which line tables name apart from the rest.
const NIX: &str = "/nix";

pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let Some(first) = next_reference(bytes, 0) else {
        return Ok(false);
    };
    let checked = checked(&*bytes, first.start)?;
    if checked.bitcode.is_empty() {
        let changed = rewrite_texts(bytes, paths, checked.texts)?;
        for &hash in &checked.hashes {
            bytes[hash..hash + 32].fill(bitcode::REMOVED);
        }
        return Ok(changed || !checked.hashes.is_empty());
    }
    let old = bytes.to_vec();
    let result = rewrite_around(bytes, paths, &checked);
    if result.is_err() {
        bytes.copy_from_slice(&old);
    }
    result
}

/// Rewrite an archive with members of LLVM bitcode, whose strings have no
/// separator and may be hidden from a search for bytes.
fn rewrite_around(bytes: &mut [u8], paths: &Paths, checked: &Checked) -> io::Result<bool> {
    if !checked.texts.is_empty() {
        return Err(refused());
    }
    // A member can hold a part of a path that is only visible in another one.
    let mut hashes = Vec::new();
    let mut from = 0;
    while let Some(found) = next_reference(bytes, from) {
        hashes.push(bytes[found.start + STORE.len()..][..32].try_into().unwrap());
        from = found.start + NAME_AT;
    }
    for member in &checked.bitcode {
        hashes.extend(bitcode::hashes(&bytes[member.clone()]));
    }
    hashes.sort_unstable();
    hashes.dedup();
    let mut changed = false;
    let mut from = 0;
    for member in &checked.bitcode {
        changed |= paths.rewrite(&mut bytes[from..member.start])?;
        changed |= bitcode::rewrite(&mut bytes[member.clone()], paths, &hashes)?;
        from = member.end;
    }
    changed |= paths.rewrite(&mut bytes[from..])?;
    // One could only be left where a member ends.
    if next_reference(bytes, 0).is_some() {
        return Err(refused());
    }
    Ok(changed)
}

fn refused() -> io::Error {
    unsupported("unsupported static archive or store reference outside object strings")
}

/// Rewrite the paths of an archive, and those of its `texts`.
fn rewrite_texts(bytes: &mut [u8], paths: &Paths, texts: Vec<Text>) -> io::Result<bool> {
    // One after the other, constants can look like another path.
    let constants = || texts.iter().flat_map(|text| &text.parts).map(|part| part.0);
    let old: Vec<_> = constants()
        .map(|at| (at, bytes[at..at + constants::SIZE].to_vec()))
        .collect();
    for at in constants() {
        bytes[at..at + constants::SIZE].fill(0);
    }
    let result = (|| {
        let mut changed = paths.rewrite(bytes)?;
        for mut text in texts {
            changed |= paths.rewrite(&mut text.bytes)?;
            for (at, position) in text.parts {
                bytes[at..at + constants::SIZE]
                    .copy_from_slice(&text.bytes[position..position + constants::SIZE]);
            }
        }
        Ok(changed)
    })();
    if result.is_err() {
        for (at, old) in old {
            bytes[at..at + old.len()].copy_from_slice(&old);
        }
    }
    result
}

/// Check an archive whose first store reference starts at `first`. This
/// holds at most one member's bytes at a time, with a record of each of its
/// sections, and a record of each member.
pub(super) fn validate(archive: &(impl Source + ?Sized), first: usize) -> io::Result<()> {
    checked(archive, first).map(drop)
}

/// What [validate] found that needs more than a search for bytes.
#[derive(Default)]
struct Checked {
    /// The texts of [constants].
    texts: Vec<Text>,
    /// The members with LLVM bitcode, which [bitcode] checks.
    bitcode: Vec<Range<usize>>,
    /// Where the hashes of store paths start that line tables hold without their
    /// folder.
    hashes: Vec<usize>,
    /// The hash of a store path without any folder, for which the archive is
    /// refused.
    bare: Option<String>,
}

fn checked(archive: &(impl Source + ?Sized), first: usize) -> io::Result<Checked> {
    let checked = check(archive, first).ok_or_else(refused)?;
    match checked.bare {
        Some(hash) => Err(unsupported(format!(
            "static archive names {hash}-... without its folder, as Clang does \
             for sources compiled in /nix/store"
        ))),
        None => Ok(checked),
    }
}

/// Whether `bytes` is an ELF relocatable object, which has no segments for the
/// loader and is only an input of the linker.
pub(super) fn is_object(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF") && bytes.get(16..18) == Some(&elf::ET_REL.0.to_le_bytes())
}

/// Whether the store references of an ELF object, the first of which is
/// `first`, are all in its strings.
pub(super) fn check_object(bytes: &[u8], first: Range<usize>) -> Option<()> {
    let strings = elf_strings(bytes, usize::MAX, None)?;
    within(&strings, 0, bytes, first, bytes.len())
}

/// Rewrite an object outside an archive under the rules for a member of one.
/// A Linux kernel module can also carry a signature over its bytes, which ends
/// in a fixed line, so a signed one is refused.
pub(super) fn rewrite_object(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let Some(first) = next_reference(bytes, 0) else {
        return Ok(false);
    };
    if bytes.ends_with(b"~Module signature appended~\n") {
        return Err(unsupported("store reference in a signed kernel module"));
    }
    check_object(bytes, first).ok_or_else(|| {
        unsupported("unsupported ELF object or store reference outside its strings")
    })?;
    paths.rewrite(bytes)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Style {
    /// `name/` and `/offset` into the `//` member, with an optional `/` or
    /// `/SYM64/` symbol table, members aligned to two bytes.
    Gnu,
    /// `#1/length` with the name at the start of the data, an optional
    /// `__.SYMDEF` table, members aligned to eight bytes.
    Bsd,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Symbols,
    Symbols64,
    Ranlib,
    Names,
    Object,
}

struct Member {
    header: usize,
    data: Range<usize>,
    /// The start of the next header.
    next: usize,
    kind: Kind,
    /// For [constants::text].
    function: Option<&'static [u8]>,
}

pub(super) fn decimal(field: &[u8]) -> Option<usize> {
    let digits = std::str::from_utf8(field).ok()?.trim_end_matches(' ');
    digits.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
    digits.parse().ok()
}

// GNU ar leaves the dates, owners and mode of its `//` member blank.
fn blank_or(field: &[u8], digit: impl Fn(&u8) -> bool) -> Option<()> {
    let digits = field.trim_ascii_end();
    (field.first() != Some(&b' ') || digits.is_empty()).then_some(())?;
    digits.iter().all(digit).then_some(())
}

// GHC names the objects in its profiling libraries `*.p_o`.
fn object_name(name: &[u8]) -> Option<()> {
    ((name.ends_with(b".o") || name.ends_with(b".p_o"))
        && !name.contains(&b'/')
        && !name.contains(&0))
    .then_some(())
}

/// The entries of a relocation section. Section headers can share a table, so
/// `unread` limits the bytes of all tables an object is read for.
pub(super) fn rela<'d, H: FileHeader<Endian = LE>>(
    section: &H::SectionHeader,
    data: &'d [u8],
    unread: &mut usize,
) -> Option<&'d [H::Rela]> {
    let size = usize::try_from(section.sh_size(LE).into()).ok()?;
    *unread = unread.checked_sub(size)?;
    Some(section.rela(LE, data).ok()??.0)
}

// Accept only regular members with names and alignment as their own style
// writes them. Never follow thin members or a name outside the `//` member.
fn members<S: Source + ?Sized>(archive: &S) -> Option<(Style, Vec<Member>)> {
    (*archive.get(0..8)? == *b"!<arch>\n").then_some(())?;
    let mut at = 8;
    let mut style = None;
    let mut names: Option<Cow<'_, [u8]>> = None;
    // Members can share a long name, which each of them reads to its end.
    let mut unread = archive.size();
    let mut members: Vec<Member> = Vec::new();
    while at < archive.size() {
        (members.len() < S::MEMBERS).then_some(())?;
        let header = archive.get(at..at.checked_add(60)?)?;
        (header[58..] == *b"`\n").then_some(())?;
        // GNU ar writes a timestamp before the epoch as a negative number.
        let (negative, mtime) = match header[16..28].strip_prefix(b"-") {
            Some(digits) => (true, digits),
            None => (false, &header[16..28]),
        };
        blank_or(mtime, u8::is_ascii_digit)?;
        (!negative || mtime[0].is_ascii_digit()).then_some(())?;
        blank_or(&header[28..34], u8::is_ascii_digit)?;
        blank_or(&header[34..40], u8::is_ascii_digit)?;
        blank_or(&header[40..48], |b| (b'0'..=b'7').contains(b))?;
        let start = at + 60;
        let end = start.checked_add(decimal(&header[48..58])?)?;
        (end <= archive.size()).then_some(())?;
        // Before reading a name: a GNU `//` member is still held, so a BSD name
        // after it would be a second one.
        let bsd_name = header[..16].strip_prefix(b"#1/");
        let this = if bsd_name.is_some() {
            Style::Bsd
        } else {
            Style::Gnu
        };
        (*style.get_or_insert(this) == this).then_some(())?;
        let first = members.is_empty();
        let no_objects = members.iter().all(|m| m.kind != Kind::Object);
        let mut function = None;
        let (kind, data) = if let Some(len) = bsd_name {
            let name_end = start.checked_add(decimal(len)?)?;
            (name_end <= end).then_some(())?;
            let name = archive.get(start..name_end)?;
            let (name, padding) =
                name.split_at(name.iter().position(|&b| b == 0).unwrap_or(name.len()));
            let base = start + name.len() + padding.len();
            if padding.iter().any(|&b| b != 0) || !base.is_multiple_of(8) || !end.is_multiple_of(8)
            {
                return None;
            }
            let kind = if first && matches!(name, b"__.SYMDEF" | b"__.SYMDEF SORTED") {
                Kind::Ranlib
            } else {
                object_name(name)?;
                Kind::Object
            };
            (kind, base..end)
        } else {
            let field = header[..16].trim_ascii_end();
            let kind = match field {
                b"/" if first => Kind::Symbols,
                b"/SYM64/" if first => Kind::Symbols64,
                b"//" if names.is_none() && no_objects => {
                    names = Some(archive.get(start..end)?);
                    Kind::Names
                }
                _ => {
                    let name = if let Some(offset) = field.strip_prefix(b"/") {
                        let (names, offset) = (names.as_deref()?, decimal(offset)?);
                        (offset == 0 || names.get(offset - 1) == Some(&b'\n')).then_some(())?;
                        let entry = names.get(offset..)?;
                        let line = &entry[..memchr::memchr(b'\n', entry)?];
                        unread = unread.checked_sub(line.len())?;
                        line.strip_suffix(b"/")?
                    } else {
                        field.strip_suffix(b"/")?
                    };
                    object_name(name)?;
                    function = constants::function(name);
                    Kind::Object
                }
            };
            (kind, start..end)
        };
        let mut next = end;
        if !next.is_multiple_of(2) {
            (*archive.get(next..next.checked_add(1)?)? == *b"\n").then_some(())?;
            next += 1;
        }
        members.push(Member {
            header: at,
            data,
            next,
            kind,
            function,
        });
        at = next;
    }
    Some((style?, members))
}

fn check<S: Source + ?Sized>(archive: &S, first: usize) -> Option<Checked> {
    let mut checked = Checked::default();
    let mut split = false;
    let (style, members) = members(archive)?;
    let objects: Vec<usize> = members
        .iter()
        .filter(|m| m.kind == Kind::Object)
        .map(|m| m.header)
        .collect();
    for member in &members {
        // The member with enough of the next one to decide a reference that
        // starts in this one, as in the whole archive.
        let end = member.next.checked_add(SHORTEST_REFERENCE - 1)?;
        // With a BSD name, which is part of the member.
        let len = member.data.end - member.header - 60;
        let bytes = archive.get_framed(member.header..end.min(archive.size()), len)?;
        let base = member.data.start - member.header;
        let data = &bytes[base..member.data.end - member.header];
        let mut names = None;
        match (member.kind, style) {
            (Kind::Symbols, _) => symbols::<4>(data, &objects)?,
            (Kind::Symbols64, _) => symbols::<8>(data, &objects)?,
            (Kind::Ranlib, _) => ranlib(data, &objects)?,
            (Kind::Names, _) => {}
            // Only an archive read whole is rewritten with such members.
            (Kind::Object, Style::Gnu)
                if S::SECTIONS == usize::MAX && data.starts_with(bitcode::MAGIC) =>
            {
                checked.bitcode.push(member.data.clone());
                continue;
            }
            (Kind::Object, Style::Bsd)
                if S::SECTIONS == usize::MAX && bitcode::is_wrapped(data) =>
            {
                let inner = bitcode::unwrap(data)?;
                let start = member.data.start;
                checked.bitcode.push(start + inner.start..start + inner.end);
                continue;
            }
            // Also only in an archive read whole, to look for bare hashes.
            (Kind::Object, Style::Gnu)
                if S::SECTIONS == usize::MAX && data.starts_with(wasm::MAGIC) =>
            {
                names = Some(wasm::names(data)?);
                if checked.bare.is_none() {
                    checked.bare = bare_hash(data, STORE);
                }
            }
            (Kind::Object, Style::Gnu) => elf_object(data).map(drop)?,
            (Kind::Object, Style::Bsd) => macho_object(data).map(drop)?,
        }
        if first >= member.next {
            continue;
        }
        let inside = member.next - member.header;
        let Some(found) = next_reference(&bytes, first.saturating_sub(member.header))
            .filter(|reference| reference.start < inside)
        else {
            continue;
        };
        if member.kind != Kind::Object {
            return None;
        }
        let strings = match style {
            Style::Gnu if let Some(ranges) = names => Strings {
                ranges,
                ..Strings::default()
            },
            Style::Gnu => elf_strings(data, S::SECTIONS, member.function)?,
            Style::Bsd => {
                let found = macho_strings(macho_object(data)?, data, S::SECTIONS)?;
                split |= found.split;
                Strings {
                    ranges: found.ranges,
                    ..Strings::default()
                }
            }
        };
        within(&strings, base, &bytes, found, inside)?;
        if let Some((_, mut text)) = strings.split {
            for (at, _) in &mut text.parts {
                *at += member.data.start;
            }
            checked.texts.push(text);
        }
    }
    if split {
        // This needs an archive read whole, and the names in bitcode are found
        // in another way.
        (S::SECTIONS == usize::MAX && checked.bitcode.is_empty()).then_some(())?;
        let archive = archive.get(0..archive.size())?;
        checked.bare = bare_hash(&archive, "store/");
        if checked.bare.is_none() {
            checked.hashes = split_hashes(&archive, &members)?;
        }
    }
    Some(checked)
}

// The first hash with a dash that doesn't follow the `folder` of the store. Clang
// writes the name of a file in `/nix/store` that way, and the folder apart from
// it. In a Mach-O archive, those after `store/` are for [split_hashes].
fn bare_hash(archive: &[u8], folder: &str) -> Option<String> {
    memchr::memchr_iter(b'-', archive).find_map(|dash| {
        let hash = dash.checked_sub(32)?;
        let bare = is_hash(&archive[hash..]) && !archive[..hash].ends_with(folder.as_bytes());
        bare.then(|| String::from_utf8_lossy(&archive[hash..dash]).into_owned())
    })
}

// Where the hashes in an archive start that stand in names of line tables, below
// the folder `/nix`. No other name may go on like a path in the store without that folder,
// and the hash of a store path named in the archive may be nowhere else, except
// in whole paths. An archive can have a hundred million entries, so only those
// that count are kept.
fn split_hashes(archive: &[u8], members: &[Member]) -> Option<Vec<usize>> {
    let (folder, in_folder) = STORE.split_at(NIX.len() + 1);
    let mut whole = Vec::new();
    while let Some(found) = next_reference(archive, whole.last().map_or(0, |at| at + 32)) {
        whole.push(found.start + STORE.len());
    }
    let mut found = Vec::new();
    // Where the member starts whose line tables were read last.
    let mut read = None;
    for at in memchr::memmem::find_iter(archive, in_folder) {
        let hash = at + in_folder.len();
        if archive[..at].ends_with(folder.as_bytes()) || !is_hash(&archive[hash..]) {
            continue;
        }
        let member = &members[members.partition_point(|m| m.header <= at).checked_sub(1)?];
        let start = member.data.start;
        if read != Some(start) {
            let data = &archive[member.data.clone()];
            for table in macho_strings(macho_object(data)?, data, usize::MAX)?.lines {
                split_names(&data[table.clone()], start + table.start, &mut found)?;
            }
            read = Some(start);
        }
        found.binary_search(&hash).ok()?;
    }
    let mut hashes: Vec<&[u8; 32]> = (whole.iter())
        .filter_map(|&at| archive[at..].first_chunk())
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    // Most places are no hash, which their first two bytes tell.
    let mut first = vec![false; 1 << 16];
    let pair = |bytes: &[u8]| usize::from(bytes[0]) << 8 | usize::from(bytes[1]);
    for hash in &hashes {
        first[pair(&hash[..])] = true;
    }
    for (at, bytes) in archive.windows(32).enumerate() {
        if first[pair(bytes)]
            && hashes.binary_search_by(|hash| hash[..].cmp(bytes)).is_ok()
            && whole.binary_search(&at).is_err()
        {
            found.binary_search(&at).ok()?;
        }
    }
    Some(found)
}

/// Whether bytes go on like the name of a store object.
fn is_hash(bytes: &[u8]) -> bool {
    (bytes.split_first_chunk::<32>()).is_some_and(|(hash, rest)| {
        rest.first() == Some(&b'-') && hash.iter().all(|b| NIX32.contains(b))
    })
}

/// Add where the hash starts in each name `store/<hash>-...` of a file in the
/// folder `/nix`, in order. `section` has line tables and starts at `base`.
fn split_names(section: &[u8], base: usize, found: &mut Vec<usize>) -> Option<()> {
    let in_folder = &STORE.as_bytes()[NIX.len() + 1..];
    // Whether each folder of a table is `/nix`, a bit for each.
    let mut folders: Vec<u64> = Vec::new();
    line_tables(section, |name, entry| {
        match entry {
            Entry::Folder(number) => {
                if number == 0 {
                    folders.clear();
                }
                if number % 64 == 0 {
                    folders.push(0);
                }
                let nix = &section[name] == NIX.as_bytes();
                *folders.last_mut()? |= u64::from(nix) << (number % 64);
            }
            Entry::File(Some(folder)) => {
                let hash = name.start + in_folder.len();
                if folders[folder / 64] >> (folder % 64) & 1 == 1
                    && section[name].starts_with(in_folder)
                    && is_hash(&section[hash..])
                {
                    found.push(base + hash);
                }
            }
            Entry::File(None) => {}
        }
        Some(())
    })?;
    Some(())
}

/// What a name in a line table is for.
pub(super) enum Entry {
    /// A folder and its number, counted from zero.
    Folder(usize),
    /// A file and the number of its folder, or `None` for the one of the
    /// compilation.
    File(Option<usize>),
}

/// Read the DWARF 4 line tables in `section`, and give `each` the names of every
/// table: first its folders, then its files. Other versions have other tables.
/// Returns where the programs of the tables are.
pub(super) fn line_tables(
    section: &[u8],
    mut each: impl FnMut(Range<usize>, Entry) -> Option<()>,
) -> Option<Vec<Range<usize>>> {
    let word = |at: usize| {
        let word = section.get(at..at.checked_add(4)?)?;
        usize::try_from(u32::from_le_bytes(word.try_into().ok()?)).ok()
    };
    let mut programs = Vec::new();
    let mut start = 0;
    while start < section.len() {
        // The length has no table of 64 bits, as 0xffffffff is too long.
        let end = (start + 4).checked_add(word(start)?)?;
        (*section.get(start + 4..start + 6)? == [4, 0]).then_some(())?;
        // The program follows the names.
        let program = (start + 10).checked_add(word(start + 6)?)?;
        (program <= end && end <= section.len()).then_some(())?;
        let table = &section[..program];
        // Five numbers of one byte, then how many kinds of instructions there
        // are, counted from one, and the number of operands of each.
        let mut at = start + 15;
        at += usize::from(*table.get(at)?).max(1);
        let text = |at: &mut usize| {
            let from = *at;
            let len = memchr::memchr(0, table.get(from..)?)?;
            *at += len + 1;
            Some(from..from + len)
        };
        let mut count = 0;
        loop {
            let folder = text(&mut at)?;
            if folder.is_empty() {
                break;
            }
            each(folder, Entry::Folder(count))?;
            count += 1;
        }
        loop {
            let name = text(&mut at)?;
            if name.is_empty() {
                break;
            }
            // Its folder, counted from one, its time and its size.
            let folder = leb128(table, &mut at)?;
            leb128(table, &mut at)?;
            leb128(table, &mut at)?;
            // Zero is the folder of the compilation.
            let folder = folder.checked_sub(1);
            folder.is_none_or(|folder| folder < count).then_some(())?;
            each(name, Entry::File(folder))?;
        }
        (at == program).then_some(())?;
        programs.push(program..end);
        start = end;
    }
    Some(programs)
}

/// A number in groups of seven bits, the lowest first.
pub(super) fn leb128(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let mut number = 0_u64;
    for shift in (0..63).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        number |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return usize::try_from(number).ok();
        }
    }
    None
}

// Check that each reference in `bytes` that starts before `end`, from `first`
// on, is inside one of an object's strings. Those are relative to `base`,
// disjoint and sorted by start, so only the last one that starts at or before
// a reference can contain it.
fn within(
    strings: &Strings,
    base: usize,
    bytes: &[u8],
    first: Range<usize>,
    end: usize,
) -> Option<()> {
    let mut found = Some(first);
    while let Some(reference) = found {
        // One after the other, the constants of a text can look like a path.
        if let Some((split, text)) = &strings.split
            && (base + split.start..base + split.end).contains(&reference.start)
        {
            text.holds(reference.start - base..reference.end - base)
                .then_some(())?;
            found = next_reference(bytes, reference.start + 1).filter(|next| next.start < end);
            continue;
        }
        let ranges = &strings.ranges;
        let after = ranges.partition_point(|s| base + s.start <= reference.start);
        let range = &ranges[after.checked_sub(1)?];
        (reference.end <= base + range.end).then_some(())?;
        found = next_reference(bytes, reference.end).filter(|reference| reference.start < end);
    }
    Some(())
}

// The GNU symbol table: a big-endian count, that many member offsets, then as
// many NUL-terminated names. Each offset must be an object member's header.
fn symbols<const N: usize>(data: &[u8], objects: &[usize]) -> Option<()> {
    let word = |at: usize| -> Option<usize> {
        let mut be = [0; 8];
        be[8 - N..].copy_from_slice(data.get(at..at + N)?);
        usize::try_from(u64::from_be_bytes(be)).ok()
    };
    let count = word(0)?;
    let table = count.checked_add(1)?.checked_mul(N)?;
    let strings = data.get(table..)?;
    for i in 1..=count {
        objects.binary_search(&word(i * N)?).ok()?;
    }
    (memchr::memchr_iter(0, strings).count() >= count).then_some(())
}

// The BSD symbol table: a byte length of (name, offset) pairs, the pairs, then
// a byte length of names and the names, all little-endian on Apple systems.
fn ranlib(data: &[u8], objects: &[usize]) -> Option<()> {
    let word =
        |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize);
    let len = word(0)?;
    len.is_multiple_of(8).then_some(())?;
    let names = word(4 + len)?;
    // Every name must end at a NUL inside the pool.
    let last = memchr::memrchr(0, data.get(8 + len..8 + len + names)?);
    for at in (4..4 + len).step_by(8) {
        let name = word(at)?;
        last.is_some_and(|nul| name <= nul).then_some(())?;
        objects.binary_search(&word(at + 4)?).ok()?;
    }
    Some(())
}

/// A relocatable object, whose machine also decides its word size.
enum ElfObject<'a> {
    Elf32(&'a elf::FileHeader32<LE>),
    Elf64(&'a elf::FileHeader64<LE>),
}

fn elf_object(data: &[u8]) -> Option<ElfObject<'_>> {
    fn parse<'a, H: FileHeader<Endian = LE>>(
        data: &'a [u8],
        machines: &[elf::Machine],
    ) -> Option<&'a H> {
        let header = H::parse(data).ok()?;
        (header.is_little_endian()
            && header.e_type(LE) == elf::ET_REL
            && machines.contains(&header.e_machine(LE))
            && header.e_phnum(LE) == 0)
            .then_some(header)
    }
    parse(data, &[elf::EM_X86_64, elf::EM_AARCH64])
        .map(ElfObject::Elf64)
        .or_else(|| parse(data, &[elf::EM_386]).map(ElfObject::Elf32))
}

/// Where an object may hold store references.
#[derive(Default)]
struct Strings {
    /// Disjoint and sorted by start.
    ranges: Vec<Range<usize>>,
    /// A text of [constants], and the section with them.
    split: Option<(Range<usize>, Text)>,
}

fn elf_strings(data: &[u8], most: usize, function: Option<&[u8]>) -> Option<Strings> {
    match elf_object(data)? {
        ElfObject::Elf32(header) => object_strings(header, data, most, function),
        ElfObject::Elf64(header) => object_strings(header, data, most, function),
    }
}

// Uncompressed, read-only, non-executable string sections that no
// relocation writes to, the character arrays in read-only data sections, and
// the OCaml strings in a data section. DMD does not mark its string sections
// as such, so those count by name and content. No
// such section may share bytes with another one or the ELF headers. Compressed
// sections, such as GCC's LTO bytecode, are not inspected and keep their
// original bytes. An object with more than `most` sections or arrays, or whose
// OCaml data has more than `most` marks, addresses or strings, is refused.
// Constants of 16 bytes are only read for the known `function` of the member.
fn object_strings<H: FileHeader<Endian = LE>>(
    header: &H,
    data: &[u8],
    most: usize,
    function: Option<&[u8]>,
) -> Option<Strings> {
    let sections = header.sections(LE, data).ok()?;
    let mut split = None;
    (sections.len() <= most).then_some(())?;
    // Section names are never rewritten.
    let names = sections.section(SectionIndex(header.shstrndx(LE, data).ok()? as usize));
    (names.ok()?.sh_type(LE) == elf::SHT_STRTAB).then_some(())?;
    let names = names.ok()?.data(LE, data).ok()?;
    let table = usize::try_from(header.e_shoff(LE).into()).ok()?;
    let mut used = vec![
        (0..size_of_val(header), Vec::new()),
        (
            table..table.checked_add(size_of_val(sections.iter().as_slice()))?,
            Vec::new(),
        ),
    ];
    let mut relocated = vec![false; sections.len()];
    for section in sections.iter() {
        if matches!(
            section.sh_type(LE),
            elf::SHT_REL | elf::SHT_RELA | elf::SHT_CREL
        ) && let Some(target) = relocated.get_mut(section.sh_info(LE) as usize)
        {
            *target = true;
        }
    }
    // Sections may overlap until the check below, so look for references once.
    let referenced = &referenced(data, 0);
    let mut ocaml = false;
    let mut shim = false;
    let mut arrays = None;
    // Sections that share no bytes hold no more text than the object has bytes.
    let mut unread = data.len();
    // Header zero holds extended counts rather than describing file data.
    for (index, section) in sections.iter().enumerate().skip(1) {
        let Some((offset, size)) = section.file_range(LE) else {
            continue;
        };
        let range =
            usize::try_from(offset).ok()?..usize::try_from(offset.checked_add(size)?).ok()?;
        let bytes = data.get(range.clone())?;
        if bytes.is_empty() {
            continue;
        }
        let flags = section.sh_flags(LE).0;
        let strings_only = elf::SHF_MERGE.0 | elf::SHF_STRINGS.0;
        let mutable = elf::SHF_WRITE.0 | elf::SHF_EXECINSTR.0 | elf::SHF_COMPRESSED.0;
        let string = section.sh_type(LE) == elf::SHT_PROGBITS
            && flags & strings_only == strings_only
            && flags & mutable == 0
            && section.sh_entsize(LE).into() == 1
            && bytes.last() == Some(&0)
            && !relocated[index];
        // `1` is the width of a character. Other sections with these flags
        // hold constants of any type, which may only look like text.
        let unmarked = referenced(&range)
            && section.sh_type(LE) == elf::SHT_PROGBITS
            && flags == elf::SHF_ALLOC.0
            && section.sh_entsize(LE).into() == 0
            && names
                .get(section.sh_name(LE) as usize..)
                .is_some_and(|name| name.starts_with(b".rodata.str1."))
            && !relocated[index]
            && {
                unread = unread.checked_sub(bytes.len())?;
                whole_strings(bytes)
            };
        // Only the first one is compared, as this goes through all relocations.
        let copied =
            !shim && !string && is_constants(section) && openssl_shim::names_library(bytes) && {
                shim = true;
                openssl_shim::is_path(header, &sections, data, index, bytes).is_some()
            };
        let strings = if string || unmarked || copied {
            vec![range.clone()]
        } else if referenced(&range) && is_constants(section) {
            if arrays.is_none() {
                arrays = Some(text_arrays(
                    header,
                    &sections,
                    data,
                    referenced,
                    most,
                    &mut unread,
                )?);
            }
            arrays.as_mut()?.remove(&index)?
        } else if referenced(&range) && constants::is_split(section) {
            // Only an archive read whole is rewritten with such a text.
            (split.is_none() && most == usize::MAX).then_some(())?;
            let text = constants::text(header, &sections, data, function?, index, &range)?;
            split = Some((range.clone(), text));
            vec![range.clone()]
        } else if referenced(&range) {
            // The compiler writes a single data section, and reading one goes
            // through every symbol.
            (!ocaml).then_some(())?;
            ocaml = true;
            ocaml_strings(header, &sections, data, index, &range, referenced, most)?
        } else {
            Vec::new()
        };
        used.push((range, strings));
    }
    // After sorting by start, a range overlaps another exactly when an
    // earlier range reaches past its start or the next one starts before
    // its end.
    used.sort_by_key(|(range, _)| (range.start, range.end));
    let mut reach = 0;
    let mut strings = Vec::new();
    for (i, (range, within)) in used.iter().enumerate() {
        if !within.is_empty() {
            let next = used.get(i + 1).map_or(usize::MAX, |(next, _)| next.start);
            (reach <= range.start && range.end <= next).then_some(())?;
            strings.extend_from_slice(within);
        }
        reach = reach.max(range.end);
    }
    Some(Strings {
        ranges: strings,
        split,
    })
}

/// Whether a store reference starts in a range of `data`, for ranges from
/// `from` on. Looks for the references once. Their offsets take at most a fifth
/// of the space of the data.
fn referenced(data: &[u8], from: usize) -> impl Fn(&Range<usize>) -> bool + use<> {
    let mut references = Vec::new();
    while let Some(reference) = next_reference(data, references.last().map_or(from, |r| r + 1)) {
        references.push(reference.start);
    }
    move |range| {
        let first = references.partition_point(|&at| at < range.start);
        references.get(first).is_some_and(|&at| at < range.end)
    }
}

/// Whether bytes are nothing but text strings that each end in NUL.
fn whole_strings(bytes: &[u8]) -> bool {
    bytes.last() == Some(&0) && bytes.split(|&b| b == 0).all(is_text)
}

pub(super) fn is_text(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .is_ok_and(|text| text.chars().all(|c| c.is_whitespace() || !c.is_control()))
}

/// Whether bytes are absolute paths with a NUL between them, as glibc's
/// loader has its default directories in one array. A table beside it has
/// their lengths, which a rewrite keeps.
fn is_path_list(bytes: &[u8]) -> bool {
    (bytes.split(|&b| b == 0)).all(|path| path.starts_with(b"/") && is_text(path))
}

/// Whether a section holds read-only constants of any type and size.
fn is_constants<S: SectionHeader<Endian = LE>>(section: &S) -> bool {
    section.sh_type(LE) == elf::SHT_PROGBITS
        && section.sh_flags(LE).0 == elf::SHF_ALLOC.0
        && section.sh_entsize(LE).into() == 0
}

/// How many bytes a relocation in an object writes at most. The types with four
/// are the ones in tables of numbers, such as a `switch` statement's, which can
/// end where an array starts. No other type writes more than eight.
pub(super) fn written(machine: elf::Machine, kind: elf::RelocationType) -> usize {
    match (machine, kind) {
        (elf::EM_386, elf::R_386_32 | elf::R_386_PC32 | elf::R_386_GOTOFF)
        | (
            elf::EM_X86_64,
            elf::R_X86_64_32 | elf::R_X86_64_32S | elf::R_X86_64_PC32 | elf::R_X86_64_PLT32,
        )
        | (elf::EM_AARCH64, elf::R_AARCH64_ABS32 | elf::R_AARCH64_PREL32) => 4,
        _ => 8,
    }
}

// The character arrays with a store reference in the sections of constants, by
// section and sorted by start. The array is all the bytes of an object symbol:
// text that may end in NULs, but need not, or a list of absolute paths that
// each end in NUL. Of [janet]'s array, only its strings count. No other symbol may share some of
// its bytes, and no relocation may write to them. The names Clang gives to the
// first value of a local array are refused, because code only ever copies such
// an array, often in parts that hold some of its text themselves. This reads the symbols and
// relocations once for all sections, and takes what it reads from `unread`.
fn text_arrays<H: FileHeader<Endian = LE>>(
    header: &H,
    sections: &SectionTable<'_, H>,
    data: &[u8],
    referenced: impl Fn(&Range<usize>) -> bool,
    most: usize,
    unread: &mut usize,
) -> Option<BTreeMap<usize, Vec<Range<usize>>>> {
    let machine = header.e_machine(LE);
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    // The section, file range and type of a symbol that names some bytes of a
    // section of constants, or `Some(None)` for any other symbol. A symbol
    // whose section, or range in a section of constants, is invalid could share
    // bytes with an array, so it refuses the object.
    let named = |at, symbol: &H::Sym| {
        let Some(SectionIndex(index)) = symbols.symbol_section(LE, symbol, at).ok()? else {
            return Some(None);
        };
        let section = sections.section(SectionIndex(index)).ok()?;
        let size: u64 = symbol.st_size(LE).into();
        if size == 0 || !is_constants(section) {
            return Some(None);
        }
        let (offset, len) = section.file_range(LE)?;
        let start: u64 = symbol.st_value(LE).into();
        let end = start.checked_add(size).filter(|&end| end <= len)?;
        let at = |position| usize::try_from(offset.checked_add(position)?).ok();
        let object = symbol.st_type() == elf::STT_OBJECT;
        Some(Some((index, at(start)?..at(end)?, object)))
    };
    // The end of each array by section and start.
    let mut arrays = BTreeMap::new();
    let mut image = None;
    for (at, symbol) in symbols.enumerate() {
        if let Some((index, range, true)) = named(at, symbol)?
            && referenced(&range)
        {
            let name = symbol.name(LE, symbols.strings()).ok()?;
            *unread = unread.checked_sub(name.len())?;
            (!name.starts_with(b".L__const.")).then_some(())?;
            if name == janet::ARRAY {
                image = Some((index, range.start));
            }
            arrays.insert((index, range.start), range.end);
            (arrays.len() <= most).then_some(())?;
        }
    }
    // The last array of a section that starts before `end`, if it reaches past
    // `start`. Arrays may not overlap, so no earlier one does either.
    let shared = |index: usize, start: usize, end: usize| {
        let (&(_, first), &last) = arrays.range((index, 0)..(index, end)).next_back()?;
        (start < last).then_some(first..last)
    };
    // This also refuses arrays that overlap each other.
    for (at, symbol) in symbols.enumerate() {
        if let Some((index, range, object)) = named(at, symbol)?
            && let Some(array) = shared(index, range.start, range.end)
        {
            (object && array == range).then_some(())?;
        }
    }
    for section in sections.iter() {
        let kind = section.sh_type(LE);
        let index = section.sh_info(LE) as usize;
        if !matches!(kind, elf::SHT_REL | elf::SHT_RELA | elf::SHT_CREL)
            || arrays
                .range((index, 0)..=(index, usize::MAX))
                .next()
                .is_none()
        {
            continue;
        }
        let size = usize::try_from(section.sh_size(LE).into()).ok()?;
        *unread = unread.checked_sub(size)?;
        let (base, _) = sections.section(SectionIndex(index)).ok()?.file_range(LE)?;
        let apart = |at: u64, kind| {
            let at = usize::try_from(base.checked_add(at)?).ok()?;
            shared(index, at, at.checked_add(written(machine, kind))?)
                .is_none()
                .then_some(())
        };
        match kind {
            elf::SHT_REL => {
                let (entries, _) = section.rel(LE, data).ok()??;
                entries
                    .iter()
                    .try_for_each(|e| apart(e.r_offset(LE).into(), e.r_type(LE)))?;
            }
            elf::SHT_RELA => {
                let (entries, _) = section.rela(LE, data).ok()??;
                entries
                    .iter()
                    .try_for_each(|e| apart(e.r_offset(LE).into(), e.r_type(LE, false)))?;
            }
            _ => return None,
        }
    }
    let mut found: BTreeMap<usize, Vec<_>> = BTreeMap::new();
    for ((index, start), end) in arrays {
        let bytes = data.get(start..end)?;
        *unread = unread.checked_sub(bytes.len())?;
        let last = bytes.iter().rposition(|&b| b != 0)?;
        let text = &bytes[..=last];
        let within = found.entry(index).or_default();
        if is_text(text) || last + 1 < bytes.len() && is_path_list(text) {
            within.push(start..end);
        } else {
            (image == Some((index, start))).then_some(())?;
            let strings = janet::strings(bytes, most)?;
            within.extend(strings.iter().map(|s| start + s.start..start + s.end));
        }
    }
    Some(found)
}

/// What a symbol marks in the data of an OCaml unit, in the order they occur at
/// one address: a unit may start where another ends.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Mark {
    End,
    Begin,
    Addresses,
}

/// The tag of a string block.
const STRING: u64 = 252;

// The strings of [OcamlData] in a data section of an ELF object.
fn ocaml_strings<H: FileHeader<Endian = LE>>(
    header: &H,
    sections: &SectionTable<'_, H>,
    data: &[u8],
    index: usize,
    range: &Range<usize>,
    referenced: impl Fn(&Range<usize>) -> bool,
    most: usize,
) -> Option<Vec<Range<usize>>> {
    let section = sections.section(SectionIndex(index)).ok()?;
    let align: u64 = section.sh_addralign(LE).into();
    (section.sh_type(LE) == elf::SHT_PROGBITS
        && section.sh_flags(LE).0 == elf::SHF_ALLOC.0 | elf::SHF_WRITE.0
        && align != 0
        && align.is_multiple_of(8))
    .then_some(())?;
    let bytes = data.get(range.clone())?;

    let (address, distance) = match header.e_machine(LE) {
        elf::EM_X86_64 => (elf::R_X86_64_64, None),
        elf::EM_AARCH64 => (elf::R_AARCH64_ABS64, Some(elf::R_AARCH64_PREL32)),
        _ => return None,
    };
    let mut filled = Vec::new();
    let mut distances = Vec::new();
    let mut unread = data.len();
    for section in sections.iter() {
        if section.sh_info(LE) as usize != index {
            continue;
        }
        match section.sh_type(LE) {
            elf::SHT_REL | elf::SHT_CREL => return None,
            elf::SHT_RELA => {
                for entry in rela::<H>(section, data, &mut unread)? {
                    (filled.len() + distances.len() < most).then_some(())?;
                    let at = usize::try_from(entry.r_offset(LE).into()).ok()?;
                    match entry.r_type(LE, false) {
                        kind if kind == address => filled.push(at),
                        kind if Some(kind) == distance => distances.push(at),
                        _ => return None,
                    }
                }
            }
            _ => {}
        }
    }
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    let section = OcamlData {
        bytes,
        start: range.start,
        filled,
        distances,
        // The separator changed from `__` to `.` in OCaml 5.1.
        separators: &[b"__", b"."],
        unread: data.len(),
    };
    let symbols = symbols.enumerate().filter_map(|(at, symbol)| {
        match symbols.symbol_section(LE, symbol, at) {
            Ok(Some(SectionIndex(section))) if section == index => {}
            Ok(_) => return None,
            Err(_) => return Some(None),
        }
        let name = symbol.name(LE, symbols.strings()).ok();
        let at = usize::try_from(symbol.st_value(LE).into()).ok();
        Some(at.zip(name))
    });
    section.strings(symbols, referenced, most)
}

/// A data section that may be written by OCaml's native compiler.
struct OcamlData<'d> {
    bytes: &'d [u8],
    /// Where the section starts in the object.
    start: usize,
    /// The offsets of words the linker fills in with an address, each eight
    /// bytes wide.
    filled: Vec<usize>,
    /// The offsets of those it fills in with a distance, each four bytes wide.
    distances: Vec<usize>,
    /// What can stand between the name of a unit and that of its part.
    separators: &'static [&'static [u8]],
    /// The bytes of the object, which all names it reads may take together.
    unread: usize,
}

impl OcamlData<'_> {
    // The text of the strings in the section, sorted by start, given the offset and
    // name of each symbol in it. A unit's data lies between two symbols named
    // after it and is a sequence of blocks: a header word holding the number of
    // words that follow and a tag, then those words. One table of addresses that
    // ends with a zero word may stand between two blocks, under a symbol of its
    // own. Since OCaml 5.5, the addresses of C primitives and a zero word can end
    // the data. A string's last byte counts the zero bytes before it that pad the text
    // to a whole word. Only units with a store reference are read, and each of
    // them must read as a whole. A unit's frame table follows its data. For arm64,
    // OxCaml gives the addresses of code in that table as 32-bit distances from the
    // word itself, which the linker fills in too. Those may be nowhere else. For
    // x86-64 it writes the table to another section.
    fn strings<'n>(
        self,
        symbols: impl Iterator<Item = Option<(usize, &'n [u8])>>,
        referenced: impl Fn(&Range<usize>) -> bool,
        most: usize,
    ) -> Option<Vec<Range<usize>>> {
        let Self {
            bytes,
            start: base,
            mut filled,
            mut distances,
            separators,
            mut unread,
        } = self;
        filled.sort_unstable();
        distances.sort_unstable();
        // Whether a relocation writes to any byte of a range.
        let written = |range: Range<usize>| {
            [(&filled, 8), (&distances, 4)]
                .iter()
                .any(|(words, width)| {
                    let first =
                        words.partition_point(|&at| at.saturating_add(*width) <= range.start);
                    words.get(first).is_some_and(|&at| at < range.end)
                })
        };

        let mut marks = Vec::new();
        let mut tables = Vec::new();
        // Symbols can share a long name, which each of them reads to its end.
        let unit_of = |name: &'n [u8]| separators.iter().find_map(|s| name.strip_suffix(*s));
        for symbol in symbols {
            let (at, name) = symbol?;
            unread = unread.checked_sub(name.len())?;
            let Some(unit) = name.strip_prefix(b"caml") else {
                continue;
            };
            if let Some(unit) = unit.strip_suffix(b"frametable")
                && let Some(unit) = unit_of(unit)
            {
                (tables.len() < most).then_some(())?;
                tables.push((at, unit));
                continue;
            }
            let mark = [
                (&b"data_begin"[..], Mark::Begin),
                (b"gc_roots", Mark::Addresses),
                (b"data_end", Mark::End),
            ]
            .into_iter()
            .find_map(|(suffix, mark)| Some((unit.strip_suffix(suffix)?, mark)));
            if let Some((unit, mark)) = mark
                && let Some(unit) = unit_of(unit)
            {
                (marks.len() < most).then_some(())?;
                marks.push((at, mark, unit));
            }
        }
        marks.sort_unstable();
        tables.sort_unstable();
        let mut strings = Vec::new();
        let mut in_tables = 0;
        for (i, &(start, unit)) in tables.iter().enumerate() {
            // A table reaches to the next table or unit, or to the section's end.
            let next = marks.get(marks.partition_point(|&(at, ..)| at <= start));
            let end = [
                next.map(|&(at, ..)| at),
                tables.get(i + 1).map(|&(at, _)| at),
            ]
            .into_iter()
            .flatten()
            .fold(bytes.len(), usize::min);
            (start <= end).then_some(())?;
            let first = distances.partition_point(|&at| at < start);
            let last = distances.partition_point(|&at| at.saturating_add(4) <= end);
            let inside = last.saturating_sub(first);
            let named = referenced(&(base + start..base + end));
            if !named && inside == 0 {
                continue;
            }
            in_tables += inside;
            // It follows the data of its own unit, with nothing marked between.
            let before = marks.partition_point(|&(at, ..)| at <= start);
            let (_, mark, same) = *marks.get(before.checked_sub(1)?)?;
            (mark == Mark::End && unit == same).then_some(())?;
            if !named {
                continue;
            }
            for name in frame_files(bytes, start..end, written)? {
                (strings.len() < most).then_some(())?;
                strings.push(base + name.start..base + name.end);
            }
        }
        (in_tables == distances.len()).then_some(())?;
        let mut marks = marks.into_iter().peekable();
        while let Some((start, mark, unit)) = marks.next() {
            (mark == Mark::Begin && start.is_multiple_of(8)).then_some(())?;
            let mut addresses = marks
                .next_if(|&(_, mark, same)| mark == Mark::Addresses && unit == same)
                .map(|(at, ..)| at);
            let (end, mark, same) = marks.next()?;
            (mark == Mark::End && unit == same).then_some(())?;
            (end <= bytes.len()).then_some(())?;
            if !referenced(&(base + start..base + end)) {
                continue;
            }
            let mut at = start;
            while at < end {
                if addresses == Some(at) {
                    addresses = None;
                    while filled.binary_search(&at).is_ok() {
                        at += 8;
                    }
                    (bytes.get(at..at + 8)? == [0; 8] && !written(at..at + 8)).then_some(())?;
                    at += 8;
                    continue;
                }
                if filled.binary_search(&at).is_ok() {
                    // Only the primitives of the unit, which end it.
                    while filled.binary_search(&at).is_ok() {
                        (bytes.get(at..at + 8)? == [0; 8]).then_some(())?;
                        at += 8;
                    }
                    (bytes.get(at..at + 8)? == [0; 8] && !written(at..at + 8)).then_some(())?;
                    at += 8;
                    (at == end).then_some(())?;
                    continue;
                }
                let word = u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?);
                let next = usize::try_from(word >> 10)
                    .ok()?
                    .checked_mul(8)?
                    .checked_add(at + 8)?;
                (next <= end && !written(at..at + 8)).then_some(())?;
                if word & 0xff == STRING {
                    let (&padding, text) = bytes[at + 8..next].split_last()?;
                    (padding < 8 && !written(at..next) && strings.len() < most).then_some(())?;
                    let (text, zeros) = text.split_at(text.len() - usize::from(padding));
                    zeros.iter().all(|&b| b == 0).then_some(())?;
                    let text_start = base + at + 8;
                    strings.push(text_start..text_start + text.len());
                }
                at = next;
            }
            (at == end && addresses.is_none()).then_some(())?;
        }
        strings.sort_unstable_by_key(|string| string.start);
        Some(strings)
    }
}

// The source file names with a store reference in a frame table, which gives
// the positions that backtraces print. A name is text that ends in NUL and
// that a 32-bit word of the table points at, relative to the word itself.
// Before OCaml 5 the word may also hold flags in its low two and high six bits.
// Only a name that starts with the reference counts. The rest of the table is
// numbers and other names, which hold no reference.
fn frame_files(
    bytes: &[u8],
    table: Range<usize>,
    written: impl Fn(Range<usize>) -> bool,
) -> Option<Vec<Range<usize>>> {
    let within = bytes.get(..table.end)?;
    let mut names = Vec::new();
    let mut from = table.start;
    while let Some(reference) = next_reference(within, from) {
        let start = reference.start;
        let end = start + memchr::memchr(0, &within[start..])?;
        (is_text(&within[start..end]) && !written(start..end + 1)).then_some(())?;
        names.push((start..end, false));
        from = end;
    }
    for at in (table.start.next_multiple_of(4)..table.end.saturating_sub(3)).step_by(4) {
        let word: [u8; 4] = within[at..at + 4].try_into().ok()?;
        let plain = at.checked_add_signed(i32::from_le_bytes(word) as isize);
        let flagged = at.checked_add((u32::from_le_bytes(word) & 0x03ff_fffc) as usize);
        for target in [plain, flagged].into_iter().flatten() {
            if let Ok(i) = names.binary_search_by_key(&target, |(name, _)| name.start)
                && !written(at..at + 4)
            {
                names[i].1 = true;
            }
        }
    }
    names
        .into_iter()
        .map(|(name, found)| found.then_some(name))
        .collect()
}

fn macho_object(object: &[u8]) -> Option<&macho::MachHeader64<LE>> {
    let header = macho::MachHeader64::<LE>::parse(object, 0).ok()?;
    (header.is_little_endian()
        && header.cputype(LE) == macho::CPU_TYPE_ARM64
        && header.filetype(LE) == macho::MH_OBJECT)
        .then_some(header)
}

/// Where a Mach-O object may hold store references.
struct MachoStrings {
    /// The literals, the strings of debug information and those of OCaml and
    /// Janet, sorted by start.
    ranges: Vec<Range<usize>>,
    /// Whether the strings of debug information or those of OCaml or Janet hold a store
    /// reference. Then split paths are looked for. Archives without one were
    /// accepted before, and changing what they become needs a new version.
    split: bool,
    /// The line tables, whose names may hold a part of one.
    lines: Vec<Range<usize>>,
}

// Require a single, unnamed object segment followed only by metadata whose
// file ranges are outside the segment. In particular, never edit a signed
// member, an executable, or a section overlapping another section's data.
// An object whose OCaml data has more than `most` marks, addresses or strings
// is refused.
fn macho_strings(
    header: &macho::MachHeader64<LE>,
    object: &[u8],
    most: usize,
) -> Option<MachoStrings> {
    let mut commands = header.load_commands(LE, object, 0).ok()?;
    let first = commands.next().ok()??;
    let (segment, data) = first.segment_64().ok()??;
    let sections = pod::slice_from_all_bytes::<macho::Section64<LE>>(data).ok()?;
    let start = size_of_val(header) + header.sizeofcmds(LE) as usize;
    let end = start.checked_add(usize::try_from(segment.filesize.get(LE)).ok()?)?;
    if segment.segname != [0; 16]
        || segment.filesize.get(LE) > segment.vmsize.get(LE)
        || segment.flags.get(LE).0 != 0
        || segment.vmaddr.get(LE) != 0
        || segment.fileoff.get(LE) != start as u64
        || end > object.len()
        || sections.len() != segment.nsects.get(LE) as usize
        || sections.len() > 255
    {
        return None;
    }
    let outside = |offset: u32, len: u64| {
        (len == 0 || (offset as usize >= end && u64::from(offset) + len <= object.len() as u64))
            .then_some(())
    };
    let mut previous = start;
    // How much further the addresses are along than the places in the file. A
    // gap adds to it, see [gaps].
    let mut skipped = 0;
    // Zero-fill entries may be interleaved with ordinary sections in the
    // table. Their virtual ranges follow the entire file-backed segment.
    let mut zero_fill = None;
    let mut zero_fill_end = segment.filesize.get(LE);
    let mut strings = None;
    let mut debug = None;
    let mut ocaml = None;
    let mut image = None;
    // The index of names in debug information.
    let mut indexes = Vec::new();
    let mut lines = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        let offset = section.offset.get(LE) as usize;
        let relocations = section.nreloc.get(LE);
        let cstring = &section.sectname == b"__cstring\0\0\0\0\0\0\0";
        if matches!(
            section.flags.get(LE).typ(),
            macho::S_ZEROFILL | macho::S_THREAD_LOCAL_ZEROFILL
        ) {
            let addr = section.addr.get(LE);
            if cstring || offset != 0 || relocations != 0 || addr < zero_fill_end {
                return None;
            }
            zero_fill.get_or_insert(addr);
            zero_fill_end = addr.checked_add(section.size.get(LE))?;
            (zero_fill_end <= segment.vmsize.get(LE)).then_some(())?;
            continue;
        }
        let limit = offset.checked_add(usize::try_from(section.size.get(LE)).ok()?)?;
        if offset < previous || limit > end {
            return None;
        }
        let gap = section.addr.get(LE).checked_sub((offset - start) as u64)?;
        // So no address falls, and no two sections share one. This also refuses
        // sections that are further apart in the file than their addresses are,
        // which `strip` doesn't write.
        (gap >= skipped).then_some(())?;
        skipped = gap;
        previous = limit;
        outside(section.reloff.get(LE), u64::from(relocations) * 8)?;
        if cstring {
            if strings.is_some()
                || &section.segname != b"__TEXT\0\0\0\0\0\0\0\0\0\0"
                || section.flags.get(LE) != macho::S_CSTRING_LITERALS.to_flags()
                || relocations != 0
                || object[offset..limit].last() != Some(&0)
            {
                return None;
            }
            strings = Some(offset..limit);
        } else if &section.segname == b"__DWARF\0\0\0\0\0\0\0\0\0" {
            if &section.sectname == b"__debug_str\0\0\0\0\0"
                && next_reference(&object[offset..limit], 0).is_some()
            {
                // The offset of a string is all that refers to it.
                if debug.is_some()
                    || section.flags.get(LE) != macho::S_ATTR_DEBUG
                    || relocations != 0
                    || object[limit - 1] != 0
                {
                    return None;
                }
                debug = Some(offset..limit);
            } else if section.sectname.starts_with(b"__apple_")
                || section.sectname.starts_with(b"__debug_names")
            {
                indexes.push(offset..limit);
            } else if &section.sectname == b"__debug_line\0\0\0\0" {
                lines.push(offset..limit);
            }
        } else if &section.segname == b"__DATA\0\0\0\0\0\0\0\0\0\0"
            && &section.sectname == b"__data\0\0\0\0\0\0\0\0\0\0"
            && next_reference(&object[offset..limit], 0).is_some()
        {
            // The compiler writes a single one.
            ocaml.is_none().then_some(())?;
            ocaml = Some((index, section, offset..limit));
        } else if &section.segname == b"__TEXT\0\0\0\0\0\0\0\0\0\0"
            && &section.sectname == b"__const\0\0\0\0\0\0\0\0\0"
            && next_reference(&object[offset..limit], 0).is_some()
        {
            // The compiler writes a single one, and no address into it.
            (image.is_none()
                && section.flags.get(LE) == macho::S_REGULAR.to_flags()
                && relocations == 0)
                .then_some(())?;
            image = Some(index);
        }
    }
    // The last of the addresses with contents, which are the highest.
    let last = ((previous - start) as u64).checked_add(skipped)?;
    (last <= zero_fill.unwrap_or(segment.vmsize.get(LE))).then_some(())?;
    let mut symbols = Vec::new();
    let mut used = first.cmdsize();
    while let Some(command) = commands.next().ok()? {
        used = used.checked_add(command.cmdsize())?;
        match (command.cmd(), command.cmdsize()) {
            // Platform, versions and, from `ld -r`, one tool id and version
            // per counted entry. Nothing else fits.
            (macho::LC_BUILD_VERSION, size @ 24..) => {
                let count = command.raw_data()[20..24].try_into().ok()?;
                let tools = u64::from(u32::from_le_bytes(count));
                (24 + tools * 8 == u64::from(size)).then_some(())?;
            }
            // `ld -r` writes the second even when it lists nothing.
            (macho::LC_LINKER_OPTIMIZATION_HINT | macho::LC_DATA_IN_CODE, 16) => {
                let table = command.data::<macho::LinkeditDataCommand<LE>>().ok()?;
                outside(table.dataoff.get(LE), table.datasize.get(LE).into())?;
            }
            (macho::LC_SYMTAB, 24) => {
                let sym = command.symtab().ok()??;
                outside(sym.symoff.get(LE), u64::from(sym.nsyms.get(LE)) * 16)?;
                outside(sym.stroff.get(LE), sym.strsize.get(LE).into())?;
                symbols.push(sym);
            }
            // Only symbol indices and counts. No auxiliary tables.
            (macho::LC_DYSYMTAB, 80) if command.raw_data()[32..] == [0; 48] => {}
            _ => return None,
        }
    }
    (used == header.sizeofcmds(LE)).then_some(())?;
    if let Some(debug) = &debug {
        not_indexed(&object[debug.clone()], &indexes, object)?;
    }
    let split = debug.is_some() || ocaml.is_some() || image.is_some();
    let mut ranges: Vec<_> = strings.into_iter().chain(debug).collect();
    if skipped != 0 {
        super::gaps::check(header, sections, object)?;
        // Symbols say where the strings of a language's own data are, which is only
        // read without gaps. A store path there is then in none of the ranges, and
        // refused.
        ranges.sort_unstable_by_key(|range| range.start);
        return Some(MachoStrings {
            ranges,
            split,
            lines,
        });
    }
    if let Some((index, section, range)) = ocaml {
        let [symbols] = symbols[..] else {
            return None;
        };
        ranges.extend(macho_ocaml(object, index, section, &range, symbols, most)?);
    }
    if let Some(index) = image {
        let [symbols] = symbols[..] else {
            return None;
        };
        ranges.extend(macho_image(object, sections, index, start, symbols, most)?);
    }
    ranges.sort_unstable_by_key(|range| range.start);
    Some(MachoStrings {
        ranges,
        split,
        lines,
    })
}

// Whether none of the strings of debug information with a store reference is in
// an index of names. Those hold hashes of the names, which a rewrite would leave
// stale. A name can hold a path: Clang puts the file into the one of a lambda.
// `__apple_*` use Bernstein's hash, `__debug_names` the same after folding case.
// Compares with every four bytes of an index, so that its layout doesn't matter.
fn not_indexed(strings: &[u8], indexes: &[Range<usize>], object: &[u8]) -> Option<()> {
    if indexes.iter().all(Range::is_empty) {
        return Some(());
    }
    let mut hashes = Vec::new();
    let mut from = 0;
    while let Some(reference) = next_reference(strings, from) {
        let start = memchr::memrchr(0, &strings[..reference.start]).map_or(0, |nul| nul + 1);
        let end = reference.start + memchr::memchr(0, &strings[reference.start..])?;
        let name = &strings[start..end];
        // Only the case of ASCII is folded here.
        name.is_ascii().then_some(())?;
        let hash = |fold: fn(&u8) -> u8| {
            name.iter().fold(5381_u32, |hash, byte| {
                hash.wrapping_mul(33).wrapping_add(fold(byte).into())
            })
        };
        hashes.extend([hash(|b| *b), hash(u8::to_ascii_lowercase)]);
        from = end;
    }
    hashes.sort_unstable();
    let indexed = |index: &Range<usize>| {
        object[index.clone()].windows(4).any(|word| {
            let word = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
            hashes.binary_search(&word).is_ok()
        })
    };
    (!indexes.iter().any(indexed)).then_some(())
}

// The strings of [OcamlData] in `__data`, the section at `index`. OCaml 5.5 for
// arm64 writes only addresses there that name a symbol, and puts a `$` between
// the name of a unit and that of its part.
fn macho_ocaml(
    object: &[u8],
    index: usize,
    section: &macho::Section64<LE>,
    range: &Range<usize>,
    symbols: &macho::SymtabCommand<LE>,
    most: usize,
) -> Option<Vec<Range<usize>>> {
    // Three is eight bytes.
    (section.flags.get(LE) == macho::S_REGULAR.to_flags() && section.align.get(LE) >= 3)
        .then_some(())?;
    let relocations = section.relocations(LE, object).ok()?;
    (relocations.len() <= most).then_some(())?;
    let mut filled = Vec::with_capacity(relocations.len());
    for relocation in relocations {
        let info = relocation.info(LE);
        (info.r_type == macho::ARM64_RELOC_UNSIGNED
            && info.r_length == 3
            && info.r_extern
            && !info.r_pcrel)
            .then_some(())?;
        let at = usize::try_from(info.r_address).ok()?;
        (at.checked_add(8)? <= range.len()).then_some(())?;
        filled.push(at);
    }
    let table = symbols
        .symbols::<macho::MachHeader64<LE>, _>(LE, object)
        .ok()?;
    let names = object.get(usize::try_from(symbols.stroff.get(LE)).ok()?..)?;
    let names = names.get(..usize::try_from(symbols.strsize.get(LE)).ok()?)?;
    let last = memchr::memrchr(0, names);
    // The name of a symbol after its `_`, with which C symbols start, and so those
    // of OCaml. Any other name counts as empty and isn't read to its end, as many
    // symbols can share a long one. Each has to end in the table.
    let name = |symbol: &macho::Nlist64<LE>| {
        let at = usize::try_from(symbol.n_strx.get(LE)).ok()?;
        (at <= last?).then_some(())?;
        match names[at] {
            b'_' => symbol.name(LE, table.strings()).ok()?.strip_prefix(b"_"),
            _ => Some(&[][..]),
        }
    };
    let address = section.addr.get(LE);
    let marks = table.iter().filter_map(|symbol| {
        // Debugger symbols use the other fields for other things.
        if symbol.is_stab()
            || symbol.n_type.typ() != macho::N_SECT
            || usize::from(symbol.n_sect) != index + 1
        {
            return None;
        }
        let at = symbol.n_value.get(LE).checked_sub(address);
        let at = at.and_then(|at| usize::try_from(at).ok());
        Some(at.zip(name(symbol)))
    });
    let data = OcamlData {
        bytes: &object[range.clone()],
        start: range.start,
        filled,
        distances: Vec::new(),
        separators: &[b"$"],
        unread: object.len(),
    };
    data.strings(marks, referenced(&object[..range.end], range.start), most)
}

// The strings of [janet]'s array in `__const`, the section at `index`. `start` is where
// the segment starts in the object. A symbol has no size here, so the array ends
// where the library's own number of its bytes says.
fn macho_image(
    object: &[u8],
    sections: &[macho::Section64<LE>],
    index: usize,
    start: usize,
    symbols: &macho::SymtabCommand<LE>,
    most: usize,
) -> Option<Vec<Range<usize>>> {
    let table = symbols
        .symbols::<macho::MachHeader64<LE>, _>(LE, object)
        .ok()?;
    let defined = || {
        (table.iter()).filter(|symbol| !symbol.is_stab() && symbol.n_type.typ() == macho::N_SECT)
    };
    let names = usize::try_from(symbols.stroff.get(LE)).ok()?;
    let names = object.get(names..)?;
    let names = names.get(..usize::try_from(symbols.strsize.get(LE)).ok()?)?;
    // The section and address of the only symbol with a name. C symbols start
    // with `_`. Names aren't read to their end, as many can share a long one.
    let find = |name: &[u8]| {
        let name = [b"_", name, b"\0"].concat();
        let mut named = defined().filter(|symbol| {
            let text = usize::try_from(symbol.n_strx.get(LE)).ok();
            (text.and_then(|at| names.get(at..))).is_some_and(|text| text.starts_with(&name))
        });
        let symbol = named.next()?;
        named.next().is_none().then_some(())?;
        let section = usize::from(symbol.n_sect).checked_sub(1)?;
        Some((section, symbol.n_value.get(LE)))
    };
    // Where `len` bytes at an address of a section are in the object. The caller
    // checked that addresses count from `start`.
    let place = |section: usize, at: u64, len: u64| {
        let section = sections.get(section)?;
        let zero_fill = matches!(
            section.flags.get(LE).typ(),
            macho::S_ZEROFILL | macho::S_THREAD_LOCAL_ZEROFILL
        );
        let end = at.checked_add(len)?;
        let first = section.addr.get(LE);
        let last = first.checked_add(section.size.get(LE))?;
        (!zero_fill && first <= at && end <= last).then_some(())?;
        let place = |address| start.checked_add(usize::try_from(address).ok()?);
        Some(place(at)?..place(end)?)
    };

    let (section, at) = find(janet::SIZE)?;
    let word = place(section, at, 8)?;
    // The linker would write another number there.
    let relocations = sections[section].relocations(LE, object).ok()?;
    let offset = at - sections[section].addr.get(LE);
    let moves = |relocation: &macho::Relocation<LE>| {
        let at = u64::from(relocation.r_word0.get(LE));
        at < offset + 8 && offset < at + 8
    };
    (!relocations.iter().any(moves)).then_some(())?;
    let size = u64::from_le_bytes(object[word].try_into().ok()?);

    let (section, first) = find(janet::ARRAY)?;
    (section == index).then_some(())?;
    let range = place(section, first, size)?;
    let inside = |at: u64| first < at && at - first < size;
    let shared = defined()
        .any(|symbol| usize::from(symbol.n_sect) == index + 1 && inside(symbol.n_value.get(LE)));
    (!shared).then_some(())?;
    let strings = janet::strings(&object[range.clone()], most)?;
    Some(
        (strings.iter())
            .map(|s| range.start + s.start..range.start + s.end)
            .collect(),
    )
}
