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
//! any other number there is none. The part before the name is not looked at:
//! compilers also take addresses there, to copy a path in pieces.
use crate::paths::{NAME_AT, Paths, next_reference};
use crate::source::Source;
use crate::unsupported;
use object::read::elf::{Dyn, FileHeader, ProgramHeader, SectionHeader};
use object::{Endianness, elf, pod};
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;

/// How much of a file to look at at once.
const CHUNK: usize = 1 << 20;
/// More than the longest reference and its instruction context.
const OVERLAP: usize = 1 << 13;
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

/// The addresses of the lost parts, in order, with the reference of each.
struct Lost(Vec<(Range<u64>, String)>);

impl Lost {
    /// Refuse a reference to `address` if that is in one of the parts.
    fn refuse(&self, address: u64, paths: &Paths) -> io::Result<()> {
        let after = self.0.partition_point(|(part, _)| part.start <= address);
        let Some((_, key)) = after
            .checked_sub(1)
            .map(|at| &self.0[at])
            .filter(|(part, _)| part.contains(&address))
        else {
            return Ok(());
        };
        Err(unsupported(format!(
            "a string shares the end of {key}, which this prefix has no room to keep (at most {} bytes keep it), use a shorter prefix",
            paths.longest_prefix_with_names()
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
    let lost = lost(file, paths, &segments)?;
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
    let total = |parts: &[Segment]| parts.iter().fold(0, |n, part| part.size.saturating_add(n));
    if total(&segments) / 2 > file.size() {
        return Err(unsupported("overlapping segments in an ELF file"));
    }
    if code.is_empty() || total(&code) > file.size() {
        code.clear();
        code.extend(segments.iter().filter(|segment| segment.code).cloned());
    }
    let got = dynamic.iter().find(|(tag, _)| *tag == elf::DT_PLTGOT);
    let got = got.map(|(_, got)| *got);
    if fixed {
        for segment in &segments {
            windows(file, segment, |bytes, address| {
                pointers(bytes, address, word, little, |to| lost.refuse(to, paths))
            })?;
        }
    }
    for code in code.iter().filter(|_| little) {
        windows(file, code, |bytes, address| {
            let x86 = |got, long| {
                x86(bytes, address, got, long, fixed, |to| {
                    lost.refuse(to, paths)
                })
            };
            match machine {
                elf::EM_X86_64 => x86(None, true),
                elf::EM_386 => x86(got, false),
                elf::EM_AARCH64 => arm64(bytes, address, |to| lost.refuse(to, paths)),
                _ => Ok(()),
            }
        })?;
    }
    Ok(())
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

/// Where the names of the references lose their start.
fn lost(file: &(impl Source + ?Sized), paths: &Paths, segments: &[Segment]) -> io::Result<Lost> {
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

/// `lea` of an address relative to the instruction or the global offset table
/// `got`. With a fixed address, moves and pushes of a constant. Instructions have no
/// alignment, so look at every byte.
fn x86(
    bytes: &[u8],
    address: u64,
    got: Option<u64>,
    long: bool,
    fixed: bool,
    mut found: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    for at in 1..bytes.len().saturating_sub(4) {
        let value = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
        let signed = i64::from(value.cast_signed());
        let (before, rm) = (at.checked_sub(2).map(|at| bytes[at]), bytes[at - 1]);
        if before == Some(0x8d) && long && rm & 0xc7 == 0x05 {
            let next = address.wrapping_add(at as u64 + 4);
            found(next.wrapping_add_signed(signed))?;
        } else if before == Some(0x8d)
            && rm & 0xc0 == 0x80
            && let Some(got) = got
        {
            found(got.wrapping_add_signed(signed) & u64::from(u32::MAX))?;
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
            found(value.into())?;
        }
    }
    Ok(())
}

/// `adr`, and `adrp` with an `add` to the same register.
fn arm64(
    bytes: &[u8],
    address: u64,
    mut found: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let skip = (address.wrapping_neg() % 4) as usize;
    let mut pages = [None; 32];
    let (code, _) = bytes.get(skip..).unwrap_or_default().as_chunks::<4>();
    for (at, code) in code.iter().enumerate() {
        let code = u32::from_le_bytes(*code);
        let to = (code & 31) as usize;
        if code & 0x1f00_0000 == 0x1000_0000 {
            let here = address.wrapping_add((skip + at * 4) as u64);
            let distance = (code >> 5 & 0x7_ffff) << 2 | code >> 29 & 3;
            let distance = i64::from((distance << 11).cast_signed() >> 11);
            if code >> 31 == 0 {
                found(here.wrapping_add_signed(distance))?;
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
            found(page.wrapping_add((code >> 10 & 0xfff).into()))?;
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
