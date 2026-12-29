//! Disk images in QEMU's QCOW2 format, read as its published specification,
//! "Qcow2 Image File Format", describes them. Their magic number and version
//! also fit the header of an LZMA file, and they can have compressed parts.
//!
//! This only tells whether an image hides nothing. It isn't changed. What the
//! specification leaves open, or lets a reader ignore, is refused.

use super::zipapp::{has_wide_reference, is_packed};
use crate::paths;
use std::ops::Range;

pub(super) const MAGIC: &[u8] = b"QFI\xfb";

/// Bits 9 to 55 of an entry of a table: an offset in the file.
const OFFSET: u64 = (1 << 56) - (1 << 9);
/// The cluster that the entry names is used once.
const ONCE: u64 = 1 << 63;
/// Both forms of a store reference are shorter, and so is a sector.
const EDGE: usize = 256;
/// Files in a disk start at one of these.
const SECTOR: usize = 512;

/// Whether `bytes` are an image in which every byte is accounted for: it is on
/// its own, without encryption, snapshots, compressed clusters or unknown
/// features, every cluster has one use, and those without a use are empty.
/// The disk in it must have no store reference, and no sector that starts like
/// an archive or a compressed file.
pub(crate) fn is_plain(bytes: &[u8]) -> bool {
    read(bytes).is_some()
}

/// [is_plain], as `Some` if it is.
fn read(bytes: &[u8]) -> Option<()> {
    let hides =
        |bytes: &[u8]| paths::next_reference(bytes, 0).is_some() || has_wide_reference(bytes);
    let word = |at: usize| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    let long = |at: usize| Some(u64::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    let require = |fine: bool| fine.then_some(());

    require(bytes.starts_with(MAGIC) && !hides(bytes))?;
    let version = word(4)?;
    // QEMU has no larger clusters.
    let bits = word(20).filter(|bits| (9..=21).contains(bits))?;
    let cluster = 1_usize << bits;
    // Backing file, encryption and snapshots.
    require(long(8)? == 0 && word(16)? == 0 && word(32)? == 0)?;
    require(word(60)? == 0 && long(64)? == 0)?;
    let mut at = match version {
        2 => 72,
        3 => {
            // Incompatible features. Of the compatible ones, only that for
            // lazy reference counts is known. Bitmaps are an auto-clear one.
            require(long(72)? == 0 && long(80)? <= 1 && long(88)? == 0)?;
            // Reference counts of 16 bits, as in version 2.
            require(word(96)? == 4)?;
            let length = word(100)?;
            // The last field is the type of compression.
            require(length == 104 || length == 112 && long(104)? == 0)?;
            length as usize
        }
        _ => return None,
    };
    // Extensions of the header. Only a table with names of features may be
    // there, once.
    let mut names = false;
    loop {
        let (kind, length) = (word(at)?, word(at + 4)? as usize);
        at += 8;
        if kind == 0 {
            require(length == 0)?;
            break;
        }
        require(kind == 0x6803_f857 && !names && length.is_multiple_of(48))?;
        require(length <= cluster)?;
        names = true;
        at += length;
    }
    require(at <= cluster && is_zero(bytes.get(at..cluster)?))?;

    let mut used = vec![false; bytes.len().div_ceil(cluster)];
    used[0] = true;
    // The place of `size` bytes from `start`, in clusters without another use.
    // Nothing else may be in them.
    let mut claim = |start: u64, size: usize| -> Option<Range<usize>> {
        let start = usize::try_from(start).ok()?;
        let end = start.checked_add(size)?;
        require(start.is_multiple_of(cluster) && end <= bytes.len())?;
        for used in &mut used[start / cluster..end.div_ceil(cluster)] {
            require(!std::mem::replace(used, true))?;
        }
        let rest = end.next_multiple_of(cluster).min(bytes.len());
        require(is_zero(&bytes[end..rest]))?;
        Some(start..end)
    };
    let entries = |table: Range<usize>| {
        let (entries, _) = bytes[table].as_chunks();
        entries.iter().map(|&entry| u64::from_be_bytes(entry))
    };
    let table = |entries: u32| (entries as usize).checked_mul(8);

    // The disk's clusters in their order, with their places in the file.
    let mut disk: Vec<(u64, usize)> = Vec::new();
    let clusters = long(24)?.div_ceil(cluster as u64);
    let per_table = cluster as u64 / 8;
    require(u64::from(word(36)?) >= clusters.div_ceil(per_table))?;
    for (n, entry) in (0..).zip(entries(claim(long(40)?, table(word(36)?)?)?)) {
        if entry == 0 {
            continue;
        }
        require(entry & !OFFSET == ONCE)?;
        for (m, entry) in (0..).zip(entries(claim(entry & OFFSET, cluster)?)) {
            // Bit 0 stands for zeros, since version 3.
            let zero = u64::from(version == 3);
            if entry & !zero == 0 {
                continue;
            }
            // Bit 62 would be a compressed cluster.
            require(entry & !(OFFSET | zero) == ONCE)?;
            let at = n * per_table + m;
            require(at < clusters)?;
            disk.push((at, claim(entry & OFFSET, cluster)?.start));
        }
    }

    // The reference counts must say the same.
    let size = (word(56)? as usize).checked_mul(cluster)?;
    let mut counts = Vec::new();
    for entry in entries(claim(long(48)?, size)?) {
        require(entry & !OFFSET == 0)?;
        counts.push(match entry {
            0 => None,
            _ => Some(claim(entry, cluster)?),
        });
    }
    let per_block = cluster / 2;
    require(counts.len().checked_mul(per_block)? >= used.len())?;
    for (n, block) in counts.into_iter().enumerate() {
        let used = used.get(n * per_block..).unwrap_or_default();
        let Some(block) = block else {
            require(!used.iter().take(per_block).any(|&used| used))?;
            continue;
        };
        let (counts, _) = bytes[block].as_chunks();
        for (m, &count) in counts.iter().enumerate() {
            let used = used.get(m).copied().unwrap_or_default();
            require(u16::from_be_bytes(count) == u16::from(used))?;
        }
    }
    for (cluster, used) in bytes.chunks(cluster).zip(&used) {
        require(*used || is_zero(cluster))?;
    }

    let data = |at: usize| &bytes[at..at + cluster];
    for &(_, at) in &disk {
        require(!data(at).chunks(SECTOR).any(is_packed))?;
    }
    // A reference can start in one cluster and end in the next one of the
    // disk, which can be elsewhere in the file.
    for pair in disk.windows(2) {
        let [(first, before), (second, after)] = *pair else {
            return None;
        };
        if first + 1 == second {
            let edges = [&data(before)[cluster - EDGE..], &data(after)[..EDGE]];
            require(!hides(&edges.concat()))?;
        }
    }
    Some(())
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0)
}
