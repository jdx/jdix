//! Disk images with a FAT12 or FAT16 file system, such as the boot disks that
//! iPXE's build makes, read as Microsoft's published FAT specification
//! ("FAT: General Overview of On-Disk Format", version 1.03) describes them.
//!
//! The file system has no checksum of a file's contents. A rewrite keeps the
//! length, so a program in the image can change in its place. SYSLINUX puts
//! `ldlinux.c32` on such a disk, a 32-bit ELF library, which nixpkgs gives a
//! `DT_RUNPATH` as any other.

use super::zipapp::{has_wide_reference, is_packed};
use crate::paths::next_reference;
use std::io;
use std::ops::Range;

/// The size of a directory entry.
const ENTRY: usize = 32;
const VOLUME: u8 = 0x08;
const DIRECTORY: u8 = 0x10;
/// The attributes of an entry with a part of a long name, and which bits tell.
const LONG_NAME: u8 = 0x0f;
const LONG_NAME_MASK: u8 = 0x3f;

/// Rewrite the ELF files in an image with `program`, which returns whether it
/// changed one. `None`, with nothing changed, for any other file and for an
/// image with a store reference anywhere else.
///
/// The image must be a whole file in which every cluster of a file or
/// directory belongs only to that, and all copies of the table are the same.
/// A file with a reference must be in one piece. No file may be an archive or
/// compressed, and no reference may be in UTF-16 anywhere, where one would go
/// unseen.
pub(super) fn rewrite(
    bytes: &mut [u8],
    mut program: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<Option<bool>> {
    let Some(programs) = programs(bytes) else {
        return Ok(None);
    };
    let mut changed = false;
    for range in programs {
        changed |= program(&mut bytes[range])?;
    }
    Ok(Some(changed))
}

/// Where the ELF files with store references are, if the image has no other.
fn programs(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    let image = Image::new(bytes)?;
    if has_wide_reference(bytes) {
        return None;
    }
    let mut files = image.files()?;
    files.sort_unstable_by_key(|file| file.start);
    let mut programs: Vec<Range<usize>> = Vec::new();
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        let after = files.partition_point(|file| file.start <= found.start);
        let file = &files[after.checked_sub(1)?];
        if found.end > file.end || !bytes[file.clone()].starts_with(b"\x7fELF") {
            return None;
        }
        if programs.last() != Some(file) {
            programs.push(file.clone());
        }
    }
    Some(programs)
}

struct Image<'a> {
    bytes: &'a [u8],
    /// The first copy of the table.
    table: &'a [u8],
    /// Whether an entry of the table has 16 bits, not 12.
    wide: bool,
    root: Range<usize>,
    /// Where cluster 2, the first one, starts.
    data: usize,
    /// The size of a cluster.
    cluster: usize,
    /// Which clusters belong to a file or directory already.
    used: Vec<bool>,
}

impl<'a> Image<'a> {
    fn new(bytes: &'a [u8]) -> Option<Self> {
        let boot = bytes.get(..512)?;
        let jump = matches!(boot, [0xeb, _, 0x90, ..] | [0xe9, ..]);
        if !jump || !boot.ends_with(b"\x55\xaa") {
            return None;
        }
        let sector = short(boot, 11);
        let per_cluster = usize::from(boot[13]);
        let reserved = short(boot, 14);
        let copies = usize::from(boot[16]);
        let sectors = match short(boot, 19) {
            0 => u32::from_le_bytes(boot[32..36].try_into().unwrap()) as usize,
            sectors => sectors,
        };
        // FAT32 has a zero here, and its table elsewhere.
        let table = short(boot, 22);
        if !matches!(sector, 512 | 1024 | 2048 | 4096)
            || !per_cluster.is_power_of_two()
            || reserved == 0
            || !matches!(copies, 1 | 2)
            || table == 0
            || sectors.checked_mul(sector) != Some(bytes.len())
        {
            return None;
        }
        let start = reserved * sector;
        let size = table * sector;
        let root = start + copies * size;
        let data = root + (short(boot, 17) * ENTRY).next_multiple_of(sector);
        let cluster = per_cluster * sector;
        let clusters = bytes.len().checked_sub(data)? / cluster;
        // Only the number of clusters tells the kinds apart.
        let wide = clusters >= 4085;
        let entries = if wide { size / 2 } else { size * 2 / 3 };
        let table = &bytes[start..start + size];
        if clusters >= 65525 || entries < clusters + 2 || bytes[root - size..root] != *table {
            return None;
        }
        Some(Self {
            bytes,
            table,
            wide,
            root: root..root + short(boot, 17) * ENTRY,
            data,
            cluster,
            used: vec![false; clusters],
        })
    }

    /// Where the contents of every file in one piece are. `None` if anything
    /// can't be read, or if a file could hide a store reference.
    fn files(mut self) -> Option<Vec<Range<usize>>> {
        let mut files = Vec::new();
        // Every directory but the root has a cluster of its own, so this ends.
        let mut directories = vec![self.bytes[self.root.clone()].to_vec()];
        while let Some(directory) = directories.pop() {
            for entry in directory.as_chunks::<ENTRY>().0 {
                let attributes = entry[11];
                match entry[0] {
                    // Nothing follows.
                    0 => break,
                    // A deleted one.
                    0xe5 => continue,
                    _ => {}
                }
                if attributes & LONG_NAME_MASK == LONG_NAME {
                    continue;
                }
                let first = short(entry, 26);
                let size = u32::from_le_bytes(entry[28..].try_into().unwrap()) as usize;
                if attributes & VOLUME != 0 {
                    // Only a name.
                    if first != 0 || size != 0 {
                        return None;
                    }
                    continue;
                }
                if attributes & DIRECTORY != 0 {
                    // The directory itself and the one above.
                    if !matches!(&entry[..11], b".          " | b"..         ") {
                        directories.push(self.read(first)?.1);
                    }
                    continue;
                }
                if size == 0 {
                    if first != 0 {
                        return None;
                    }
                    continue;
                }
                let (place, mut contents) = self.read(first)?;
                if contents.len() / self.cluster != size.div_ceil(self.cluster) {
                    return None;
                }
                contents.truncate(size);
                if contents.starts_with(b"PK\x03\x04")
                    || is_packed(&contents)
                    || has_wide_reference(&contents)
                {
                    return None;
                }
                match place {
                    Some(start) => files.push(start..start + size),
                    None if next_reference(&contents, 0).is_some() => return None,
                    None => {}
                }
            }
        }
        Some(files)
    }

    /// The clusters from `first` on, to the end of the last one, and where they
    /// start if they are in one piece. `None` if one is damaged, missing or
    /// belongs to something else too.
    fn read(&mut self, first: usize) -> Option<(Option<usize>, Vec<u8>)> {
        let place = |cluster: usize| Some(self.data + cluster.checked_sub(2)? * self.cluster);
        let start = place(first)?;
        let mut contents = Vec::new();
        let mut whole = true;
        let mut cluster = first;
        loop {
            let used = self.used.get_mut(cluster.checked_sub(2)?)?;
            if std::mem::replace(used, true) {
                return None;
            }
            let at = place(cluster)?;
            whole &= at == start + contents.len();
            contents.extend_from_slice(&self.bytes[at..at + self.cluster]);
            cluster = self.next(cluster);
            // The end. What is just below it marks a bad cluster or is reserved.
            if cluster >= if self.wide { 0xfff8 } else { 0xff8 } {
                return Some((whole.then_some(start), contents));
            }
        }
    }

    /// The table's entry for `cluster`.
    fn next(&self, cluster: usize) -> usize {
        if self.wide {
            return short(self.table, cluster * 2);
        }
        let pair = short(self.table, cluster + cluster / 2);
        if cluster % 2 == 1 {
            pair >> 4
        } else {
            pair & 0xfff
        }
    }
}

fn short(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}
