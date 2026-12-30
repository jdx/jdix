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
const COMPRESSED: u64 = 1 << 62;
/// Both forms of a store reference are shorter, and so is a sector.
const EDGE: usize = 256;
/// Files in a disk start at one of these.
const SECTOR: usize = 512;

// What can be wrong in more than one place.
const PATH: &str = "a store path";
const DAMAGED: &str = "a damaged header or table";
const UNUSED: &str = "data in an unused place";
const COUNTS: &str = "wrong reference counts";

/// Check that `bytes` are an image in which every byte is accounted for: it is
/// on its own, without encryption, snapshots, compressed clusters or unknown
/// features, every cluster has one use, and those without a use are empty.
/// The disk in it must have no store reference, and no sector that starts like
/// an archive or a compressed file. The error is what it has instead.
pub(crate) fn check(bytes: &[u8]) -> Result<(), &'static str> {
    let hides =
        |bytes: &[u8]| paths::next_reference(bytes, 0).is_some() || has_wide_reference(bytes);
    let word = |at: usize| number(bytes, at).map(u32::from_be_bytes);
    let long = |at: usize| number(bytes, at).map(u64::from_be_bytes);

    require(bytes.starts_with(MAGIC), "no magic number")?;
    require(!hides(bytes), PATH)?;
    let version = word(4)?;
    // QEMU has no larger clusters.
    let bits = word(20)?;
    require((9..=21).contains(&bits), "an unknown size of clusters")?;
    let cluster = 1_usize << bits;
    require(long(8)? == 0 && word(16)? == 0, "a backing file")?;
    require(word(32)? == 0, "encryption")?;
    require(word(60)? == 0 && long(64)? == 0, "snapshots")?;
    let mut at = match version {
        2 => 72,
        3 => {
            // Incompatible features. Of the compatible ones, only that for
            // lazy reference counts is known. Bitmaps are an auto-clear one.
            let known = long(72)? == 0 && long(80)? <= 1 && long(88)? == 0;
            require(known, "features that aren't supported")?;
            // Reference counts of 16 bits, as in version 2.
            require(word(96)? == 4, "an unusual size of reference counts")?;
            let length = word(100)?;
            // The last field is the type of compression.
            let known = length == 104 || length == 112 && long(104)? == 0;
            require(known, "an unknown header")?;
            length as usize
        }
        _ => return Err("an unknown version"),
    };
    // Extensions of the header. Only a table with names of features may be
    // there, once.
    let mut names = false;
    loop {
        let (kind, length) = (word(at)?, word(at + 4)? as usize);
        at += 8;
        if kind == 0 {
            require(length == 0, DAMAGED)?;
            break;
        }
        let known = kind == 0x6803_f857 && !names && length <= cluster;
        require(known, "an unknown extension of its header")?;
        let table = bytes.get(at..at + length).ok_or(DAMAGED)?;
        let (features, rest) = table.as_chunks();
        let known = rest.is_empty() && features.iter().all(is_feature);
        require(known, "an unknown table with names of features")?;
        names = true;
        at += length;
    }
    let rest = bytes.get(at..cluster).ok_or(DAMAGED)?;
    require(is_zero(rest), UNUSED)?;

    let mut used = vec![false; bytes.len().div_ceil(cluster)];
    used[0] = true;
    // The place of `size` bytes from `start`, in clusters without another use.
    // Nothing else may be in them.
    let mut claim = |start: u64, size: usize| -> Result<Range<usize>, &'static str> {
        let start = usize::try_from(start).map_err(|_| DAMAGED)?;
        let end = start.checked_add(size).ok_or(DAMAGED)?;
        require(start.is_multiple_of(cluster) && end <= bytes.len(), DAMAGED)?;
        for used in &mut used[start / cluster..end.div_ceil(cluster)] {
            require(!std::mem::replace(used, true), "a cluster with two uses")?;
        }
        let rest = end.next_multiple_of(cluster).min(bytes.len());
        require(is_zero(&bytes[end..rest]), UNUSED)?;
        Ok(start..end)
    };
    let entries = |table: Range<usize>| {
        let (entries, _) = bytes[table].as_chunks();
        entries.iter().map(|&entry| u64::from_be_bytes(entry))
    };
    let table = |entries: u32| (entries as usize).checked_mul(8).ok_or(DAMAGED);

    // The disk's clusters in their order, with their places in the file.
    let mut disk: Vec<(u64, usize)> = Vec::new();
    let clusters = long(24)?.div_ceil(cluster as u64);
    let per_table = cluster as u64 / 8;
    require(
        u64::from(word(36)?) >= clusters.div_ceil(per_table),
        DAMAGED,
    )?;
    for (n, entry) in (0..).zip(entries(claim(long(40)?, table(word(36)?)?)?)) {
        if entry == 0 {
            continue;
        }
        require(entry & !OFFSET == ONCE, DAMAGED)?;
        for (m, entry) in (0..).zip(entries(claim(entry & OFFSET, cluster)?)) {
            // Bit 0 stands for zeros, since version 3.
            let zero = u64::from(version == 3);
            if entry & !zero == 0 {
                continue;
            }
            require(entry & COMPRESSED == 0, "a compressed cluster")?;
            require(entry & !(OFFSET | zero) == ONCE, DAMAGED)?;
            let at = n * per_table + m;
            require(at < clusters, DAMAGED)?;
            disk.push((at, claim(entry & OFFSET, cluster)?.start));
        }
    }

    // The reference counts must say the same.
    let size = (word(56)? as usize).checked_mul(cluster).ok_or(DAMAGED)?;
    let mut counts = Vec::new();
    for entry in entries(claim(long(48)?, size)?) {
        require(entry & !OFFSET == 0, DAMAGED)?;
        counts.push(match entry {
            0 => None,
            _ => Some(claim(entry, cluster)?),
        });
    }
    let per_block = cluster / 2;
    let counted = counts.len().saturating_mul(per_block);
    require(counted >= used.len(), COUNTS)?;
    for (n, block) in counts.into_iter().enumerate() {
        let used = used.get(n * per_block..).unwrap_or_default();
        let Some(block) = block else {
            require(!used.iter().take(per_block).any(|&used| used), COUNTS)?;
            continue;
        };
        let (counts, _) = bytes[block].as_chunks();
        for (m, &count) in counts.iter().enumerate() {
            let used = used.get(m).copied().unwrap_or_default();
            require(u16::from_be_bytes(count) == u16::from(used), COUNTS)?;
        }
    }
    for (cluster, used) in bytes.chunks(cluster).zip(&used) {
        require(*used || is_zero(cluster), UNUSED)?;
    }

    let data = |at: usize| &bytes[at..at + cluster];
    for &(_, at) in &disk {
        let packed = data(at).chunks(SECTOR).any(is_packed);
        require(!packed, "a compressed file or an archive")?;
    }
    // A reference can start in one cluster and end in the next one of the
    // disk, which can be elsewhere in the file.
    for pair in disk.windows(2) {
        let ((first, before), (second, after)) = (pair[0], pair[1]);
        if first + 1 == second {
            let edges = [&data(before)[cluster - EDGE..], &data(after)[..EDGE]];
            require(!hides(&edges.concat()), PATH)?;
        }
    }
    Ok(())
}

fn require(fine: bool, why: &'static str) -> Result<(), &'static str> {
    if fine { Ok(()) } else { Err(why) }
}

/// The bytes of a number at `at`.
fn number<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], &'static str> {
    let rest = bytes.get(at..).and_then(|rest| rest.first_chunk());
    rest.copied().ok_or(DAMAGED)
}

/// Whether an entry of the table with names of features is as specified: its
/// type, its bit, and a name that is padded with zeros.
fn is_feature(entry: &[u8; 48]) -> bool {
    let [kind, bit, name @ ..] = entry;
    let len = name.iter().position(|&byte| byte == 0);
    let (name, padding) = name.split_at(len.unwrap_or(name.len()));
    let is_printable = |byte: &u8| matches!(byte, b' '..=b'~');
    *kind <= 2 && *bit <= 63 && name.iter().all(is_printable) && is_zero(padding)
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0)
}
