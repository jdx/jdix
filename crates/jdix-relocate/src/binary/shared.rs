//! Strings that share the end of a store path in a program.
//!
//! A linker keeps one copy of a string that equals the end of another one:
//!
//! ```text
//! /nix/store/<hash>-gcc-16.2.0
//!                       16.2.0
//! ```
//!
//! An alias ends with the name of its object, so such a string stays as it is.
//! Only a long prefix has no room for the start of the names. A program with a
//! reference of its own to a part that is lost is refused, because it would
//! read the end of the prefix or of the digits after it instead.
//!
//! What counts as a reference is an address in the data and what compilers
//! generate for x86 and arm64 to get the address of a string. A program that
//! can be loaded anywhere has relocations for the addresses in its data, so
//! any other number there is none. With a fixed address a number can only look
//! like one. No linker shares the path of the program's interpreter or the
//! names for the loader, which are at low addresses, so a number that looks
//! like an address in those is not one either. The part before the name is not looked at:
//! compilers also take addresses there, to copy a path in pieces.
use crate::paths::{NAME_AT, Paths, next_reference};
use crate::source::Source;
use crate::unsupported;
use object::read::elf::{Dyn, FileHeader, ProgramHeader, SectionHeader};
use object::{Endianness, elf, pod};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;

/// How much of a file to look at at once.
const CHUNK: usize = 1 << 20;
/// More than the longest reference and its instruction context.
const OVERLAP: usize = 1 << 13;
/// How many bytes of code can copy a path in pieces.
const COPY: u64 = 256;
/// How many uses of paths with a lost part to keep. They take 24 MiB.
const MOST_USES: usize = 1 << 20;
/// How many segments to look for each reference in. Linkers write up to ten.
const MOST_SEGMENTS: usize = 256;
/// How many sections of an i386 file can be its global offset table.
const MOST_TABLES: usize = 256;
/// How many arm64 instructions after an `adrp` one can add to its result.
const ADRP_REACH: usize = 64;

/// Refuse an ELF program with a reference into the lost part of a name.
pub(super) fn check(file: &(impl Source + ?Sized), paths: &Paths) -> io::Result<()> {
    if paths.keeps_names() {
        return Ok(());
    }
    match file.get(0..file.size().min(6)).as_deref() {
        Some([0x7f, b'E', b'L', b'F', 2, _]) => {
            check_class::<elf::FileHeader64<Endianness>>(file, paths)
        }
        Some([0x7f, b'E', b'L', b'F', 1, _]) => {
            check_class::<elf::FileHeader32<Endianness>>(file, paths)
        }
        _ => Ok(()),
    }
}

/// Where the code and data of an UEFI image are in memory.
pub(super) struct Sections {
    /// The kind of processor, as the image's header has it.
    pub(super) machine: usize,
    /// The address that the image is linked for. Those of `places` count from
    /// it.
    pub(super) base: u64,
    /// Where each section is in the file, and its address.
    pub(super) places: Vec<(Range<usize>, u64)>,
}

/// [check] for an UEFI image. Its sections don't tell code from data, as some
/// have both, and its addresses may have relocations of the program's own. So
/// every number that looks like an address is one.
pub(super) fn check_uefi(bytes: &[u8], paths: &Paths, sections: &Sections) -> io::Result<()> {
    const X86_64: usize = 0x8664;
    const ARM64: usize = 0xaa64;
    if paths.keeps_names() {
        return Ok(());
    }
    let segments: Vec<_> = (sections.places.iter())
        .map(|(place, address)| Segment {
            offset: place.start,
            address: *address,
            size: place.len(),
            code: true,
        })
        .collect();
    let total = segments
        .iter()
        .fold(0, |n: usize, one| one.size.saturating_add(n));
    if total > bytes.len() || segments.len() > MOST_SEGMENTS {
        return Err(unsupported(
            "overlapping or too many sections in an UEFI image",
        ));
    }
    let lost = lost(bytes, paths, &segments, |_, _| false)?;
    let Some((first, key)) = lost.0.first() else {
        return Ok(());
    };
    // Code for other processors gets addresses in ways that aren't known here.
    if !matches!(sections.machine, X86_64 | ARM64) {
        return Err(unsupported(format!(
            "this prefix has no room to keep the name in {key} for an UEFI image of this processor (at most {} bytes keep it), use a shorter prefix",
            paths.longest_prefix_keeping(key, (first.end - first.start) as usize + NAME_AT - 1)
        )));
    }
    // With the base and without it.
    let bases = [0, sections.base];
    let bases = &bases[..if sections.base == 0 { 1 } else { 2 }];
    let mut uses = Uses::default();
    for segment in &segments {
        windows(bytes, segment, |bytes, address| {
            // Instructions can have an address in them at any byte.
            for word in bytes.windows(8) {
                let to = u64::from_le_bytes(word.try_into().expect("eight bytes"));
                for base in bases {
                    lost.refuse(to.wrapping_sub(*base), paths)?;
                }
            }
            let mut found = |code, to: u64, how| {
                for base in bases {
                    lost.used(&mut uses, code, to.wrapping_sub(*base), how, paths)?;
                }
                Ok(())
            };
            match sections.machine {
                X86_64 => x86(bytes, address, &[], true, true, found),
                _ => arm64(bytes, address, &mut found),
            }
        })?;
    }
    lost.finish(uses, paths)
}

/// The addresses of the lost parts, in order, with the reference of each.
struct Lost(Vec<(Range<u64>, String)>);

/// What code does with an address: put it in a register, or load the text at
/// it.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Use {
    Address,
    Load,
}

/// Code that uses a path with a lost part, by its address and the number of
/// the part.
#[derive(Default)]
struct Uses {
    /// Uses of what is before the name.
    starts: Vec<(u64, usize)>,
    /// Loads of the lost part, with the address they read.
    loads: Vec<(u64, usize, u64)>,
}

impl Lost {
    /// Refuse code at `code` that gets the address `to` in one of the parts. A
    /// load from there can also be a piece of a copy of the path, so keep it
    /// for [Self::finish].
    fn used(&self, uses: &mut Uses, code: u64, to: u64, how: Use, paths: &Paths) -> io::Result<()> {
        let path = |part: &Range<u64>| part.start - NAME_AT as u64..part.end;
        let after = self.0.partition_point(|(part, _)| path(part).start <= to);
        let Some(at) = after
            .checked_sub(1)
            .filter(|&at| path(&self.0[at].0).contains(&to))
        else {
            return Ok(());
        };
        if to < self.0[at].0.start {
            uses.starts.push((code, at));
        } else if how == Use::Load {
            uses.loads.push((code, at, to));
        } else {
            return self.refuse(to, paths);
        }
        if uses.starts.len() + uses.loads.len() > MOST_USES {
            return Err(unsupported(
                "too many uses of store paths in the code of an ELF file",
            ));
        }
        Ok(())
    }

    /// Refuse a load of a lost part with no use of the start of the same path
    /// nearby.
    fn finish(&self, mut uses: Uses, paths: &Paths) -> io::Result<()> {
        uses.starts
            .sort_unstable_by_key(|&(code, part)| (part, code));
        for (code, part, to) in uses.loads {
            let from = (part, code.saturating_sub(COPY));
            let first = uses
                .starts
                .partition_point(|&(code, part)| (part, code) < from);
            let near = uses
                .starts
                .get(first)
                .is_some_and(|&(start, other)| other == part && start <= code.saturating_add(COPY));
            if !near {
                self.refuse(to, paths)?;
            }
        }
        Ok(())
    }

    /// Refuse a reference to `address` if that is in one of the parts.
    fn refuse(&self, address: u64, paths: &Paths) -> io::Result<()> {
        let after = self.0.partition_point(|(part, _)| part.start <= address);
        let Some((part, key)) = after
            .checked_sub(1)
            .map(|at| &self.0[at])
            .filter(|(part, _)| part.contains(&address))
        else {
            return Ok(());
        };
        Err(unsupported(format!(
            "a string shares the end of {key}, which this prefix has no room to keep (at most {} bytes keep that string), use a shorter prefix",
            paths.longest_prefix_keeping(key, (address - part.start) as usize + NAME_AT)
        )))
    }
}

#[derive(Clone)]
struct Segment {
    offset: usize,
    address: u64,
    size: usize,
    code: bool,
}

// A malformed file is for the checks after the rewrite to refuse.
fn check_class<Elf: FileHeader<Endian = Endianness>>(
    file: &(impl Source + ?Sized),
    paths: &Paths,
) -> io::Result<()> {
    let table = |offset: u64, size: u64| {
        let start = usize::try_from(offset).ok()?;
        file.get(start..start.checked_add(usize::try_from(size).ok()?)?)
    };
    let Some(header) = table(0, size_of::<Elf>() as u64) else {
        return Ok(());
    };
    let Ok(header) = Elf::parse(&*header) else {
        return Ok(());
    };
    let Ok(endian) = header.endian() else {
        return Ok(());
    };
    let size = u64::from(header.e_phnum(endian)) * size_of::<Elf::ProgramHeader>() as u64;
    let Some(headers) = table(header.e_phoff(endian).into(), size) else {
        return Ok(());
    };
    let Ok(headers) = pod::slice_from_all_bytes::<Elf::ProgramHeader>(&headers) else {
        return Ok(());
    };
    let mut segments = Vec::new();
    let mut dynamic = Vec::new();
    let mut interpreter = 0..0;
    for segment in headers {
        let (offset, size) = segment.file_range(endian);
        if segment.p_type(endian) == elf::PT_DYNAMIC
            && let Some(entries) = table(offset, size)
            && let Ok(entries) = pod::slice_from_all_bytes::<Elf::Dyn>(&entries)
        {
            let entries = entries.iter().map(|d| (d.tag(endian), d.val(endian)));
            dynamic = entries
                .take_while(|(tag, _)| *tag != elf::DT_NULL)
                .collect();
        }
        let end = offset.checked_add(size);
        if segment.p_type(endian) == elf::PT_INTERP {
            interpreter = offset..end.unwrap_or(offset);
        }
        if segment.p_type(endian) == elf::PT_LOAD
            && end.is_some_and(|end| end <= file.size() as u64)
        {
            segments.push(Segment {
                offset: offset as usize,
                address: segment.p_vaddr(endian).into(),
                size: size as usize,
                code: segment.p_flags(endian).0 & elf::PF_X.0 != 0,
            });
        }
    }
    // Each part of the file is only looked at a few times.
    let total = |parts: &[Segment]| parts.iter().fold(0, |n, part| part.size.saturating_add(n));
    if total(&segments) / 2 > file.size() || segments.len() > MOST_SEGMENTS {
        return Err(unsupported(
            "overlapping or too many segments in an ELF file",
        ));
    }
    let value = |tag| dynamic.iter().find(|entry| entry.0 == tag);
    let names = value(elf::DT_STRTAB).map_or(0, |entry| entry.1);
    let names = names..names.saturating_add(value(elf::DT_STRSZ).map_or(0, |entry| entry.1));
    let lost = lost(file, paths, &segments, |offset, address| {
        interpreter.contains(&offset) || names.contains(&address)
    })?;
    if lost.0.is_empty() {
        return Ok(());
    }
    let machine = header.e_machine(endian);
    let word = if header.is_class_64() { 8 } else { 4 };
    let little = header.is_little_endian();
    let fixed = header.e_type(endian) == elf::ET_EXEC;
    if !fixed {
        let image = Image {
            file,
            segments: &segments,
            dynamic: &dynamic,
            word,
            little,
        };
        image.relocated(machine, |to| lost.refuse(to, paths))?;
    }
    // An executable segment can also have the headers and constants.
    let size = u64::from(header.e_shnum(endian)) * size_of::<Elf::SectionHeader>() as u64;
    let headers = table(header.e_shoff(endian).into(), size);
    let headers = headers.as_deref().unwrap_or_default();
    let headers = pod::slice_from_all_bytes::<Elf::SectionHeader>(headers).unwrap_or_default();
    let sections = headers.iter().filter_map(|section| {
        let (offset, size) = section.file_range(endian)?;
        let code = section.sh_flags(endian).0 & elf::SHF_EXECINSTR.0 != 0;
        let inside = offset.checked_add(size)? <= file.size() as u64;
        (inside && code).then(|| Segment {
            offset: offset as usize,
            address: section.sh_addr(endian).into(),
            size: size as usize,
            code: true,
        })
    });
    let mut code: Vec<_> = sections.collect();
    // Without sections, or with ones that overlap, look at the segments.
    if code.is_empty() || total(&code) > file.size() {
        code.clear();
        code.extend(segments.iter().filter(|segment| segment.code).cloned());
    }
    // Code for i386 counts from the global offset table. It is the start of a
    // section with data, which the dynamic section names only if the loader
    // needs it.
    let data = headers.iter().filter(|section| {
        let flags = section.sh_flags(endian).0;
        machine == elf::EM_386 && flags & elf::SHF_WRITE.0 != 0
    });
    let mut tables: Vec<u64> = data
        .map(|section| section.sh_addr(endian).into())
        .chain(value(elf::DT_PLTGOT).map(|entry| entry.1))
        .collect();
    tables.sort_unstable();
    tables.dedup();
    if tables.len() > MOST_TABLES {
        return Err(unsupported(
            "too many sections with data in an i386 ELF file",
        ));
    }
    if fixed {
        for segment in &segments {
            windows(file, segment, |bytes, address| {
                pointers(bytes, address, word, little, |to| lost.refuse(to, paths))
            })?;
        }
    }
    // Functions add the distance to the table to their own address. If some do
    // that for one of the sections, the others are not it.
    let mut used = BTreeSet::new();
    for code in code.iter().filter(|_| machine == elf::EM_386) {
        windows(file, code, |bytes, address| {
            used.extend(added(bytes, address, &tables));
            Ok(())
        })?;
    }
    if !used.is_empty() {
        tables = used.into_iter().collect();
    }
    let mut uses = Uses::default();
    for code in code.iter().filter(|_| little) {
        windows(file, code, |bytes, address| {
            let mut found = |code, to, how| lost.used(&mut uses, code, to, how, paths);
            match machine {
                elf::EM_X86_64 => x86(bytes, address, &tables, true, fixed, found),
                elf::EM_386 => x86(bytes, address, &tables, false, fixed, found),
                elf::EM_AARCH64 => arm64(bytes, address, &mut found),
                _ => Ok(()),
            }
        })?;
    }
    lost.finish(uses, paths)
}

/// Call `look` with each part of a segment and its address. Each part repeats
/// the end of the one before it.
fn windows(
    file: &(impl Source + ?Sized),
    segment: &Segment,
    mut look: impl FnMut(&[u8], u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut at = 0;
    while at < segment.size {
        let end = segment.size.min(at + CHUNK + OVERLAP);
        let start = segment.offset + at;
        let Some(bytes) = file.get(start..segment.offset + end) else {
            return Ok(());
        };
        look(&bytes, segment.address.wrapping_add(at as u64))?;
        at += CHUNK;
    }
    Ok(())
}

/// The `tables` whose address i386 code computes: `call` gives the address of
/// the next instruction, and an `add` of a constant follows soon.
fn added(bytes: &[u8], address: u64, tables: &[u64]) -> Vec<u64> {
    const BETWEEN: u64 = 16;
    let mut found = Vec::new();
    for (at, code) in bytes.windows(6).enumerate() {
        let value = match *code {
            [0x05, a, b, c, d, _] | [0x81, 0xc0..=0xc7, a, b, c, d] => [a, b, c, d],
            _ => continue,
        };
        let here = address.wrapping_add(at as u64);
        let to = here.wrapping_add(u32::from_le_bytes(value).into()) & u64::from(u32::MAX);
        let first = tables.partition_point(|&table| table < to.saturating_sub(BETWEEN));
        found.extend(tables[first..].iter().take_while(|&&table| table <= to));
    }
    found
}

/// Where the names of the references lose their start, without those that are
/// `private` by their offset and address.
fn lost(
    file: &(impl Source + ?Sized),
    paths: &Paths,
    segments: &[Segment],
    private: impl Fn(u64, u64) -> bool,
) -> io::Result<Lost> {
    let mut known = BTreeMap::<String, usize>::new();
    let mut parts = BTreeMap::new();
    let mut at = 0;
    while at < file.size() {
        let end = file.size().min(at + CHUNK + OVERLAP);
        let Some(bytes) = file.get(at..end) else {
            break;
        };
        let mut from = 0;
        while let Some(found) = next_reference(&bytes, from) {
            from = found.end;
            // The next part has it whole.
            if found.start >= CHUNK {
                break;
            }
            let key = std::str::from_utf8(&bytes[found.clone()]).expect("ASCII store path");
            let kept = match known.get(key) {
                Some(&kept) => kept,
                None => {
                    let target = paths.replacement(key)?;
                    let same = key.bytes().rev().zip(target.iter().rev().copied());
                    let same = same.take_while(|(old, new)| old == new).count();
                    known.insert(key.to_owned(), key.len() - same);
                    key.len() - same
                }
            };
            if kept <= NAME_AT {
                continue;
            }
            let start = at + found.start;
            for segment in segments {
                if (segment.offset..segment.offset + segment.size).contains(&start) {
                    let address = segment.address + (start - segment.offset) as u64;
                    if private(start as u64, address) {
                        continue;
                    }
                    let part = address + NAME_AT as u64..address + kept as u64;
                    parts.insert(part.start, (part, key.to_owned()));
                }
            }
        }
        at += CHUNK;
    }
    Ok(Lost(parts.into_values().collect()))
}

/// What the loader sees of a program that it can load anywhere.
struct Image<'a, S: ?Sized> {
    file: &'a S,
    segments: &'a [Segment],
    dynamic: &'a [(elf::DynamicTag, u64)],
    word: usize,
    little: bool,
}

impl<S: Source + ?Sized> Image<'_, S> {
    fn number(&self, bytes: &[u8]) -> u64 {
        match (bytes.try_into(), bytes.try_into()) {
            (Ok(word), _) if self.little => u64::from_le_bytes(word),
            (Ok(word), _) => u64::from_be_bytes(word),
            (_, Ok(word)) if self.little => u32::from_le_bytes(word).into(),
            (_, Ok(word)) => u32::from_be_bytes(word).into(),
            _ => unreachable!("a word has 4 or 8 bytes"),
        }
    }

    /// The word at an address, if the file has it.
    fn at(&self, address: u64) -> Option<u64> {
        let segment = self.segments.iter().find(|segment| {
            let at = address.checked_sub(segment.address);
            at.is_some_and(|at| at < segment.size as u64)
        })?;
        let start = segment.offset + (address - segment.address) as usize;
        let bytes = self.file.get(start..start.checked_add(self.word)?)?;
        Some(self.number(&bytes))
    }

    /// Call `look` with each part of a table of `entry` words that the dynamic
    /// section names by its address and its size.
    fn table(
        &self,
        address: elf::DynamicTag,
        size: elf::DynamicTag,
        entry: usize,
        mut look: impl FnMut(&[u64]) -> io::Result<()>,
    ) -> io::Result<()> {
        let value = |tag| self.dynamic.iter().find(|entry| entry.0 == tag);
        let (Some(&(_, address)), Some(&(_, size))) = (value(address), value(size)) else {
            return Ok(());
        };
        let found = self.segments.iter().find_map(|segment| {
            let at = usize::try_from(address.checked_sub(segment.address)?).ok()?;
            let left = segment.size.checked_sub(at)?;
            Some((segment.offset + at, left))
        });
        let Some((start, left)) = found else {
            return Ok(());
        };
        let end = start + usize::try_from(size).unwrap_or(usize::MAX).min(left);
        let entry = entry * self.word;
        let step = CHUNK / entry * entry;
        for at in (start..end).step_by(step) {
            let Some(bytes) = self.file.get(at..end.min(at + step)) else {
                return Ok(());
            };
            for entry in bytes.chunks_exact(entry) {
                let mut words = [0; 3];
                for (word, bytes) in words.iter_mut().zip(entry.chunks_exact(self.word)) {
                    *word = self.number(bytes);
                }
                look(&words[..entry.len() / self.word])?;
            }
        }
        Ok(())
    }

    /// The addresses in the data, which the loader adds its own to.
    fn relocated(
        &self,
        machine: elf::Machine,
        mut found: impl FnMut(u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let relative = match machine {
            elf::EM_X86_64 => elf::R_X86_64_RELATIVE.0,
            elf::EM_386 => elf::R_386_RELATIVE.0,
            elf::EM_AARCH64 => elf::R_AARCH64_RELATIVE.0,
            elf::EM_ARM => elf::R_ARM_RELATIVE.0,
            elf::EM_RISCV => elf::R_RISCV_RELATIVE.0,
            elf::EM_PPC64 => elf::R_PPC64_RELATIVE.0,
            elf::EM_S390 => elf::R_390_RELATIVE.0,
            elf::EM_LOONGARCH => elf::R_LARCH_RELATIVE.0,
            _ => return Ok(()),
        };
        let info = if self.word == 8 { u32::MAX } else { 0xff };
        let is_relative = |entry: &[u64]| entry[1] & u64::from(info) == u64::from(relative);
        self.table(elf::DT_RELA, elf::DT_RELASZ, 3, |entry| {
            if is_relative(entry) {
                found(entry[2])?;
            }
            Ok(())
        })?;
        self.table(elf::DT_REL, elf::DT_RELSZ, 2, |entry| match entry {
            [at, _] if is_relative(entry) => self.at(*at).map_or(Ok(()), &mut found),
            _ => Ok(()),
        })?;
        // An even word is an address. An odd one has a bit for each of the
        // words after the last one.
        let word = self.word as u64;
        let bits = word * 8 - 1;
        let mut next = 0_u64;
        // No word needs two relocations.
        let mut left = self.file.size() / self.word;
        self.table(elf::DT_RELR, elf::DT_RELRSZ, 1, |entry| {
            let (first, map) = match entry[0] {
                at if at & 1 == 0 => {
                    next = at.wrapping_add(word);
                    (at, 1)
                }
                map => {
                    let first = next;
                    next = next.wrapping_add(bits * word);
                    (first, map >> 1)
                }
            };
            for bit in (0..bits).filter(|bit| map >> bit & 1 == 1) {
                left = left
                    .checked_sub(1)
                    .ok_or_else(|| unsupported("more relocations than words in an ELF file"))?;
                if let Some(to) = self.at(first.wrapping_add(bit * word)) {
                    found(to)?;
                }
            }
            Ok(())
        })
    }
}

/// Every aligned word of a program with a fixed address, such as in a table of
/// strings.
fn pointers(
    bytes: &[u8],
    address: u64,
    word: usize,
    little: bool,
    mut found: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let skip = (address.wrapping_neg() % word as u64) as usize;
    for word in bytes.get(skip..).unwrap_or_default().chunks_exact(word) {
        found(match (word.try_into(), word.try_into()) {
            (Ok(word), _) if little => u64::from_le_bytes(word),
            (Ok(word), _) => u64::from_be_bytes(word),
            (_, Ok(word)) if little => u32::from_le_bytes(word).into(),
            (_, Ok(word)) => u32::from_be_bytes(word).into(),
            _ => unreachable!("a word has 4 or 8 bytes"),
        })?;
    }
    Ok(())
}

/// `lea` of an address relative to the instruction or one of the global offset
/// `tables`, or a vector load from there. With a fixed address, moves and pushes
/// of a constant. Instructions have no
/// alignment, so look at every byte.
fn x86(
    bytes: &[u8],
    address: u64,
    tables: &[u64],
    long: bool,
    fixed: bool,
    mut found: impl FnMut(u64, u64, Use) -> io::Result<()>,
) -> io::Result<()> {
    for at in 1..bytes.len().saturating_sub(3) {
        let value = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
        let signed = i64::from(value.cast_signed());
        let (before, rm) = (at.checked_sub(2).map(|at| bytes[at]), bytes[at - 1]);
        let here = address.wrapping_add(at as u64);
        // `movups`, `movaps`, `movdqa` and their AVX forms copy text without
        // its address in a register. Shorter text is part of an instruction.
        let load = matches!(before, Some(0x10 | 0x28 | 0x6f))
            && (at >= 3 && bytes[at - 3] == 0x0f || at >= 4 && bytes[at - 4] == 0xc5);
        let how = match before {
            Some(0x8d) => Some(Use::Address),
            _ => load.then_some(Use::Load),
        };
        if let Some(how) = how {
            if long && rm & 0xc7 == 0x05 {
                found(here, here.wrapping_add(4).wrapping_add_signed(signed), how)?;
            } else if fixed && rm & 0xc7 == 0x05 {
                found(here, value.into(), how)?;
            } else if !long && rm & 0xc0 == 0x80 {
                for table in tables {
                    let to = table.wrapping_add_signed(signed) & u64::from(u32::MAX);
                    found(here, to, how)?;
                }
            }
        }
        // A move to memory has up to six bytes between its opcode and the
        // constant.
        let constant = fixed
            && (matches!(rm, 0x68 | 0xb8..=0xbf)
                || bytes[at.saturating_sub(7)..at - 1]
                    .iter()
                    .zip(&bytes[at.saturating_sub(7) + 1..])
                    .any(|(&opcode, &rm)| opcode == 0xc7 && rm & 0x38 == 0));
        if constant {
            found(here, value.into(), Use::Address)?;
        }
    }
    Ok(())
}

/// `adr`, and `adrp` with an `add` to the same register.
fn arm64(
    bytes: &[u8],
    address: u64,
    mut found: impl FnMut(u64, u64, Use) -> io::Result<()>,
) -> io::Result<()> {
    let skip = (address.wrapping_neg() % 4) as usize;
    let mut pages = [None; 32];
    let (code, _) = bytes.get(skip..).unwrap_or_default().as_chunks::<4>();
    for (at, code) in code.iter().enumerate() {
        let code = u32::from_le_bytes(*code);
        let here = address.wrapping_add((skip + at * 4) as u64);
        let to = (code & 31) as usize;
        if code & 0x1f00_0000 == 0x1000_0000 {
            let distance = (code >> 5 & 0x7_ffff) << 2 | code >> 29 & 3;
            let distance = i64::from((distance << 11).cast_signed() >> 11);
            if code >> 31 == 0 {
                found(here, here.wrapping_add_signed(distance), Use::Address)?;
            } else {
                let page = (here & !0xfff).wrapping_add_signed(distance << 12);
                pages[to] = Some((at, page));
            }
            continue;
        }
        if code & 0xffc0_0000 == 0x9100_0000
            && let Some((set, page)) = pages[(code >> 5 & 31) as usize]
            && at - set <= ADRP_REACH
        {
            found(
                here,
                page.wrapping_add((code >> 10 & 0xfff).into()),
                Use::Address,
            )?;
        }
        // A load of text has the end of the address in it, in units of its
        // size.
        if code & 0x3b40_0000 == 0x3940_0000 || code & 0x3b80_0000 == 0x3980_0000 {
            let vector = code & 0x0480_0000 == 0x0480_0000;
            let scale = if vector { 4 } else { code >> 30 };
            if let Some((set, page)) = pages[(code >> 5 & 31) as usize]
                && at - set <= ADRP_REACH
            {
                found(
                    here,
                    page.wrapping_add(u64::from(code >> 10 & 0xfff) << scale),
                    Use::Load,
                )?;
            }
        }
        // What was in a register is gone after arithmetic (not a compare,
        // which writes to 31) or a load, and after a call or a return.
        if code & 0x1c00_0000 == 0x1000_0000
            || code & 0x0e00_0000 == 0x0a00_0000 && code & 0x1fe0_0000 != 0x1a40_0000
            || code & 0x3f40_0000 == 0x3940_0000
        {
            pages[to] = None;
        }
    }
    Ok(())
}
