//! The files that [wrap-buddy](https://github.com/Mic92/wrap-buddy) (MIT) writes beside a
//! program for Linux that was not made for a Nix store: `.<name>.wrapbuddy` for `<name>`.
//!
//! It leaves such a program almost as it was. The code at the entry address is replaced by
//! a stub with the path of a loader in the store. The loader reads this file, puts the
//! original code back in memory, and starts the dynamic linker that the file names, with
//! the library path from the file. All numbers are in little endian:
//!
//! - the entry address and the size of the stub, eight bytes each,
//! - the sizes of the three texts below, two bytes each,
//! - the path of the dynamic linker and a NUL,
//! - the library path, with colons, and a NUL,
//! - the original code, as long as the stub,
//! - the names of more libraries to load, with a NUL after each.
//!
//! The format has no magic number, so a file counts as one only if all of it is as above and
//! the program beside it has such a stub. Any other file is left to the other checks,
//! which refuse binary data with a store path. In programs for 32-bit x86, whose files have
//! shorter numbers, that is so too.

use crate::paths::{self, Paths};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const HEADER: usize = 22;

/// The stub has about 400 bytes, and is padded to a multiple of 16.
const MAX_STUB: usize = 4096;

/// More than the longest store path, which has 254 bytes.
const AROUND: usize = 512;

/// Far more than the program headers that linkers write.
const MAX_SEGMENTS: usize = 256;

/// Rewrite `bytes`, the file at `input`. False, with nothing changed, if it isn't one of
/// wrap-buddy or has no store path.
pub(crate) fn rewrite(input: &Path, bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let Some(program) = program(input) else {
        return Ok(false);
    };
    // A program or library has its own checks, whatever its name.
    if has_signature(bytes) || paths::next_reference(bytes, 0).is_none() {
        return Ok(false);
    }
    let Some(config) = Config::parse(bytes) else {
        return Ok(false);
    };
    // An archive has checksums, which the change would leave stale.
    if super::archive_in(bytes)?.is_some() || !config.belongs_to(&program, bytes)? {
        return Ok(false);
    }
    // Every path keeps its length, and so do the texts.
    paths.rewrite(&mut bytes[HEADER..config.code])
}

/// Rewrite `bytes`, the file at `input` in the object `source`, if it is what wrap-buddy
/// makes the stubs from: `lib/wrap-buddy/stub.bin` in its own object, or `stub32.bin`. That
/// is code without any format, and at its end the path of the loader beside it with a NUL.
/// Only wrap-buddy reads it, when it patches a program. False, with nothing changed, if it
/// isn't one.
pub(crate) fn rewrite_stub(
    input: &Path,
    source: &str,
    bytes: &mut [u8],
    paths: &Paths,
) -> io::Result<bool> {
    let loader = match input.file_name().and_then(|name| name.to_str()) {
        Some("stub.bin") => "loader.bin",
        Some("stub32.bin") => "loader32.bin",
        _ => return Ok(false),
    };
    let own = format!("{source}/lib/wrap-buddy/{loader}\0");
    let Some(code) = bytes.len().checked_sub(own.len()) else {
        return Ok(false);
    };
    // A program or library has its own checks, whatever its name.
    let same = bytes.len() <= MAX_STUB
        && !has_signature(bytes)
        && input
            .parent()
            .is_some_and(|dir| dir.ends_with("lib/wrap-buddy"))
        && bytes.ends_with(own.as_bytes())
        && paths::next_reference(bytes, 0).is_some_and(|found| found.start == code);
    let beside = || match input.with_file_name(loader).symlink_metadata() {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if !same || super::archive_in(bytes)?.is_some() || !beside()? {
        return Ok(false);
    }
    paths.rewrite(&mut bytes[code..])
}

/// Whether `bytes` start like an ELF file or a Mach-O file of any kind, also one that
/// relocation doesn't support.
fn has_signature(bytes: &[u8]) -> bool {
    use object::macho::{FAT_CIGAM, FAT_CIGAM_64, FAT_MAGIC, FAT_MAGIC_64};
    use object::macho::{MH_CIGAM, MH_CIGAM_64, MH_MAGIC, MH_MAGIC_64};
    let macho = bytes.first_chunk().map(|magic| u32::from_be_bytes(*magic));
    bytes.starts_with(b"\x7fELF")
        || matches!(
            macho,
            Some(
                MH_MAGIC
                    | MH_CIGAM
                    | MH_MAGIC_64
                    | MH_CIGAM_64
                    | FAT_MAGIC
                    | FAT_CIGAM
                    | FAT_MAGIC_64
                    | FAT_CIGAM_64
            )
        )
}

/// The program that the file at `input` is for, by its name.
fn program(input: &Path) -> Option<PathBuf> {
    let name = input.file_name()?.to_str()?;
    let name = name.strip_prefix('.')?.strip_suffix(".wrapbuddy")?;
    (!name.is_empty()).then(|| input.with_file_name(name))
}

struct Config {
    entry: u64,
    stub: usize,
    /// Where the original code starts, after both paths.
    code: usize,
}

impl Config {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let entry = u64_at(bytes, 0)?;
        let stub = usize::try_from(u64_at(bytes, 8)?).ok()?;
        if stub == 0 || stub > MAX_STUB || !stub.is_multiple_of(16) {
            return None;
        }
        let [linker, libraries, needed] = [16, 18, 20].map(|at| u16_at(bytes, at));
        let mut rest = bytes.get(HEADER..)?;
        let linker = rest.split_off(..usize::from(linker?))?;
        let libraries = rest.split_off(..usize::from(libraries?))?;
        rest.split_off(..stub)?;
        let texts = HEADER..HEADER + linker.len() + libraries.len();
        let sound = rest.len() == usize::from(needed?)
            && is_path(linker.strip_suffix(b"\0")?)
            && is_library_path(libraries.strip_suffix(b"\0")?)
            && are_names(rest)
            && only_within(bytes, &texts);
        sound.then_some(Self {
            entry,
            stub,
            code: texts.end,
        })
    }

    /// Whether the file at `path` is a program with a stub of this size at this address,
    /// where the original code can be put back. `config` is the file that `self` is from.
    fn belongs_to(&self, path: &Path, config: &[u8]) -> io::Result<bool> {
        // A link isn't followed, since it can lead out of the store.
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => (),
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => return Ok(false),
        }
        let code = &config[self.code..self.code + self.stub];
        match self.has_stub(&File::open(path)?, code) {
            Ok(found) => Ok(found),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the program has a stub that names a loader, and no store path would go over
    /// a border of the original `code` in its place. The program and the file would each
    /// have only a part of such a path, so nothing else would find it.
    fn has_stub(&self, file: &File, code: &[u8]) -> io::Result<bool> {
        let Some(at) = self.stub_at(file)? else {
            return Ok(false);
        };
        let before = at.min(AROUND as u64);
        let start = at - before;
        let end = (at + (self.stub + AROUND) as u64).min(file.metadata()?.len());
        let size = usize::try_from(end.saturating_sub(start)).unwrap_or(0);
        let mut part = read(file, start, size)?;
        let place = before as usize..before as usize + self.stub;
        let Some(stub) = part.get_mut(place.clone()) else {
            return Ok(false);
        };
        if !names_loader(stub) {
            return Ok(false);
        }
        stub.copy_from_slice(code);
        Ok(none_touches(&part, &place))
    }

    /// Where the bytes at the entry address are in a 64-bit program for x86 or ARM.
    fn stub_at(&self, file: &File) -> io::Result<Option<u64>> {
        let read = |at, size| read(file, at, size);
        let head = read(0, 64)?;
        let segments = u16_at(&head, 56).map_or(0, usize::from);
        let known = head.starts_with(b"\x7fELF\x02\x01")
            && matches!(u16_at(&head, 16), Some(2 | 3))
            && matches!(u16_at(&head, 18), Some(62 | 183))
            && u64_at(&head, 24) == Some(self.entry)
            && u16_at(&head, 54) == Some(56)
            && segments <= MAX_SEGMENTS;
        let (true, Some(table)) = (known, u64_at(&head, 32)) else {
            return Ok(None);
        };
        let table = read(table, 56 * segments)?;
        let (table, _) = table.as_chunks::<56>();
        let kind = |segment: &[u8]| u32_at(segment, 0);
        // The kernel would start the dynamic linker first, and not the stub.
        if table.iter().any(|part| kind(part) == Some(3)) {
            return Ok(None);
        }
        // Loaded and executable.
        Ok(table.iter().find_map(|part| {
            let runs = kind(part) == Some(1) && u32_at(part, 4)? & 1 == 1;
            let [offset, address, size] = [8, 16, 32].map(|at| u64_at(part, at));
            let inside = self.entry.checked_sub(address?)?;
            let end = inside.checked_add(self.stub as u64)?;
            let at = offset?.checked_add(inside)?;
            // Also far enough from the largest number for the sums above.
            (runs && end <= size? && i64::try_from(at).is_ok()).then_some(at)
        }))
    }
}

fn read(file: &File, at: u64, size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes, at).map(|()| bytes)
}

/// Whether `stub` has one store path, which is that of a loader.
fn names_loader(stub: &[u8]) -> bool {
    let Some(found) = paths::next_reference(stub, 0) else {
        return false;
    };
    let mut rest = stub[found.start..].splitn(2, |b| *b == 0);
    let (Some(path), Some(rest)) = (rest.next(), rest.next()) else {
        return false;
    };
    is_path(path) && path.ends_with(b"/loader.bin") && paths::next_reference(rest, 0).is_none()
}

/// Whether `text` is one absolute path. A store path can only be its start.
fn is_path(text: &[u8]) -> bool {
    text.starts_with(b"/") && is_plain(text) && !text.contains(&b':')
}

/// Whether `text` has directories with colons between them, or none.
fn is_library_path(text: &[u8]) -> bool {
    let relative = |part: &[u8]| {
        part.starts_with(b"$ORIGIN") && is_plain(part) && paths::next_reference(part, 0).is_none()
    };
    text.is_empty() || (text.split(|b| *b == b':')).all(|part| is_path(part) || relative(part))
}

/// Whether each store path in the whole file is within `texts`. Looking at the parts one by
/// one would miss a path that starts in one part and ends in the next.
fn only_within(bytes: &[u8], texts: &std::ops::Range<usize>) -> bool {
    let mut at = 0;
    while let Some(found) = paths::next_reference(bytes, at) {
        if found.start < texts.start || found.end > texts.end {
            return false;
        }
        at = found.end;
    }
    true
}

/// Whether no store path in `bytes` has a byte in `place`.
fn none_touches(bytes: &[u8], place: &std::ops::Range<usize>) -> bool {
    let mut at = 0;
    while let Some(found) = paths::next_reference(bytes, at) {
        if found.start < place.end && found.end > place.start {
            return false;
        }
        at = found.end;
    }
    true
}

fn is_plain(text: &[u8]) -> bool {
    text.iter().all(|b| matches!(b, b' '..=b'~'))
        && paths::next_reference(text, 0).is_none_or(|found| {
            found.start == 0 && paths::next_reference(text, found.end).is_none()
        })
}

/// Whether `text` is a list of names of libraries, or empty.
fn are_names(text: &[u8]) -> bool {
    let name = |name: &[u8]| {
        !name.is_empty() && name.iter().all(|b| b.is_ascii_graphic()) && !name.contains(&b'/')
    };
    text.is_empty()
        || (text.strip_suffix(b"\0")).is_some_and(|list| list.split(|b| *b == 0).all(name))
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let number = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes(number.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let number = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes(number.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let number = bytes.get(at..at + 8)?;
    Some(u64::from_le_bytes(number.try_into().ok()?))
}
