//! Ad hoc code signatures made again in place, after relocation changed an
//! image's bytes.
//!
//! The layouts come from Apple's published `<Kernel/kern/cs_blobs.h>`. An
//! embedded signature is a SuperBlob (magic `0xfade0cc0`) at the offset the
//! slice's `LC_CODE_SIGNATURE` command names. Its index lists typed blobs:
//! the CodeDirectory (`0xfade0c02`) in slot 0, and optionally requirements
//! (slot 2), entitlements (slots 5 and 7), alternate CodeDirectories (slots
//! 0x1000 to 0x1004) and a CMS wrapper (slot 0x10000), empty when ad hoc. A
//! CodeDirectory holds one hash of each page of the slice below `codeLimit`,
//! where the signature starts, and in negative "special" slots the hash of
//! each other blob it binds. Its hash, the CDHash, identifies the code.
//!
//! Relocation's rewrites keep every length and offset, so the signature's
//! place, size and every field outside the code hashes stay valid. Hashing
//! each code page again gives the signature codesign writes for the same
//! identifier, flags and blobs, and keeps whatever the original carried:
//! the identifier, flags (linker-signed and the hardened runtime included),
//! the executable segment fields, the special slots and the entitlements.
//!
//! Only plain ad hoc signatures qualify: every slice has exactly one, with
//! SHA-256 CodeDirectories flagged ad hoc, no team identifier, no CMS
//! signature, no scatter, pre-encryption or linkage data, a known blob in
//! every slot, and each special slot hash matching its blob, or zero when
//! the blob lives outside the image. That last check also refuses a rewrite
//! that changed entitlements. Anything else is left unchanged for codesign.
use object::LittleEndian;
use object::macho;
use object::read::macho::{FatArch, MachHeader, MachOFatFile};
use sha2::{Digest, Sha256};
use std::ops::Range;

const EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CODE_DIRECTORY: u32 = 0xfade_0c02;
const REQUIREMENTS: u32 = 0xfade_0c01;
const ENTITLEMENTS: u32 = 0xfade_7171;
const DER_ENTITLEMENTS: u32 = 0xfade_7172;
const BLOB_WRAPPER: u32 = 0xfade_0b01;

const SLOT_CODE_DIRECTORY: u32 = 0;
const SLOT_SIGNATURE: u32 = 0x10000;
/// The highest special slot, `CSSLOT_DER_ENTITLEMENTS`.
const LAST_SPECIAL_SLOT: usize = 7;

const CS_ADHOC: u32 = 0x2;
const HASH_SHA256: u8 = 2;
const HASH_SIZE: usize = 32;
/// More blobs than any ad hoc signature carries.
const MAX_BLOBS: usize = 16;

/// Sign `bytes`, a thin or universal 64-bit Mach-O image, in place. Returns
/// false, with nothing changed, unless every slice carries a plain ad hoc
/// signature this can hash again.
pub(crate) fn resign(bytes: &mut [u8]) -> bool {
    let Some(directories) = plan(bytes) else {
        return false;
    };
    for directory in directories {
        directory.hash(bytes);
    }
    true
}

/// The code hashes of one CodeDirectory, by absolute offsets in the file.
struct Directory {
    /// The slice's bytes below its `codeLimit`, hashed page by page.
    code: Range<usize>,
    page_shift: u8,
    /// Where the hash of the first code page goes, after `code`.
    hashes: usize,
}

impl Directory {
    fn hash(&self, bytes: &mut [u8]) {
        let (code, rest) = bytes.split_at_mut(self.code.end);
        let mut at = self.hashes - self.code.end;
        for page in code[self.code.start..].chunks(1 << self.page_shift) {
            rest[at..at + HASH_SIZE].copy_from_slice(&Sha256::digest(page));
            at += HASH_SIZE;
        }
    }
}

/// Every CodeDirectory to hash again, all checked before anything changes.
fn plan(bytes: &[u8]) -> Option<Vec<Directory>> {
    let slices = match be32(bytes, 0)? {
        macho::FAT_MAGIC => universal::<macho::FatArch32>(bytes)?,
        macho::FAT_MAGIC_64 => universal::<macho::FatArch64>(bytes)?,
        _ => {
            let mut directories = Vec::new();
            signature(bytes, 0..bytes.len(), &mut directories)?;
            return Some(directories);
        }
    };
    let mut directories = Vec::new();
    for slice in slices {
        signature(bytes, slice, &mut directories)?;
    }
    Some(directories)
}

/// The slices of a universal file, which must not overlap.
fn universal<A: FatArch>(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    let fat = MachOFatFile::<A>::parse(bytes).ok()?;
    let mut slices = fat
        .arches()
        .iter()
        .map(|arch| {
            let (offset, size) = arch.file_range();
            let start = usize::try_from(offset).ok()?;
            let slice = start..start.checked_add(usize::try_from(size).ok()?)?;
            bytes.get(slice.clone())?;
            Some(slice)
        })
        .collect::<Option<Vec<_>>>()?;
    slices.sort_by_key(|slice| slice.start);
    if slices.is_empty() || slices.windows(2).any(|w| w[0].end > w[1].start) {
        return None;
    }
    Some(slices)
}

/// Check the signature of the image at `slice` and add its CodeDirectories.
fn signature(bytes: &[u8], slice: Range<usize>, directories: &mut Vec<Directory>) -> Option<()> {
    let image = bytes.get(slice.clone())?;
    if be32(image, 0)? != macho::MH_CIGAM_64 {
        return None;
    }
    let header = macho::MachHeader64::<LittleEndian>::parse(image, 0).ok()?;
    let mut found = None;
    for command in header.load_commands(LittleEndian, image, 0).ok()? {
        let command = command.ok()?;
        if command.cmd() == macho::LC_CODE_SIGNATURE {
            let data = command
                .data::<macho::LinkeditDataCommand<LittleEndian>>()
                .ok()?;
            let at = data.dataoff.get(LittleEndian) as usize;
            let size = data.datasize.get(LittleEndian) as usize;
            if found.replace((at, size)).is_some() {
                return None;
            }
        }
    }
    let (at, size) = found?;
    let blob = image.get(at..at.checked_add(size)?)?;
    if be32(blob, 0)? != EMBEDDED_SIGNATURE {
        return None;
    }
    let length = be32(blob, 4)? as usize;
    let count = be32(blob, 8)? as usize;
    if length > size || count > MAX_BLOBS {
        return None;
    }
    let blob = &blob[..length];
    let index = 12 + 8 * count;
    let mut blobs: Vec<(u32, Range<usize>)> = Vec::with_capacity(count);
    for entry in 0..count {
        let slot = be32(blob, 12 + 8 * entry)?;
        let start = be32(blob, 16 + 8 * entry)? as usize;
        let len = be32(blob, start.checked_add(4)?)? as usize;
        let end = start.checked_add(len)?;
        let magic = match slot {
            SLOT_CODE_DIRECTORY | 0x1000..=0x1004 => CODE_DIRECTORY,
            2 => REQUIREMENTS,
            5 => ENTITLEMENTS,
            7 => DER_ENTITLEMENTS,
            // An ad hoc signature's CMS wrapper is empty.
            SLOT_SIGNATURE if len == 8 => BLOB_WRAPPER,
            _ => return None,
        };
        if start < index
            || len < 8
            || end > length
            || be32(blob, start)? != magic
            || blobs.iter().any(|(other, _)| *other == slot)
        {
            return None;
        }
        blobs.push((slot, start..end));
    }
    // Hashing one blob must not change another.
    let mut ranges: Vec<&Range<usize>> = blobs.iter().map(|(_, range)| range).collect();
    ranges.sort_by_key(|range| range.start);
    if ranges.windows(2).any(|w| w[0].end > w[1].start) {
        return None;
    }
    if !blobs.iter().any(|(slot, _)| *slot == SLOT_CODE_DIRECTORY) {
        return None;
    }
    let base = slice.start + at;
    for (slot, range) in &blobs {
        if !matches!(*slot, SLOT_CODE_DIRECTORY | 0x1000..=0x1004) {
            continue;
        }
        let hashes = code_directory(&blob[range.clone()], at, blob, &blobs)?;
        directories.push(Directory {
            code: slice.start..slice.start + at,
            page_shift: blob[range.start + 39],
            hashes: base + range.start + hashes,
        });
    }
    Some(())
}

/// Check a CodeDirectory for a signature at `code_limit` in its slice, and
/// return the offset of its first code hash.
fn code_directory(
    directory: &[u8],
    code_limit: usize,
    signature: &[u8],
    blobs: &[(u32, Range<usize>)],
) -> Option<usize> {
    let version = be32(directory, 8)?;
    // The fixed fields each version adds, and which must be zero.
    let (header, zero): (usize, &[(usize, usize)]) = match version {
        0x2_0001..0x2_0100 => (44, &[]),
        0x2_0100..0x2_0200 => (48, &[(44, 48)]),
        0x2_0200..0x2_0300 => (52, &[(44, 52)]),
        0x2_0300..0x2_0400 => (64, &[(44, 52), (56, 64)]),
        0x2_0400..0x2_0500 => (88, &[(44, 52), (56, 64)]),
        0x2_0500..0x2_0600 => (96, &[(44, 52), (56, 64), (92, 96)]),
        0x2_0600..0x2_0700 => (108, &[(44, 52), (56, 64), (92, 96), (100, 108)]),
        _ => return None,
    };
    if directory.len() < header
        || zero
            .iter()
            .any(|&(start, end)| directory[start..end].iter().any(|&b| b != 0))
    {
        return None;
    }
    let flags = be32(directory, 12)?;
    let hash_offset = be32(directory, 16)? as usize;
    let ident_offset = be32(directory, 20)? as usize;
    let special = be32(directory, 24)? as usize;
    let code = be32(directory, 28)? as usize;
    let limit = be32(directory, 32)? as usize;
    let (hash_size, hash_type, page_shift) = (directory[36], directory[37], directory[39]);
    if flags & CS_ADHOC == 0
        || hash_type != HASH_SHA256
        || usize::from(hash_size) != HASH_SIZE
        || !(12..=16).contains(&page_shift)
        || limit != code_limit
        || code != limit.div_ceil(1 << page_shift)
        || special > LAST_SPECIAL_SLOT
        || ident_offset < header
        || hash_offset < header + special * HASH_SIZE
        || hash_offset.checked_add(code.checked_mul(HASH_SIZE)?)? > directory.len()
    {
        return None;
    }
    // The identifier, with its terminating NUL, comes before the hashes,
    // as codesign lays it out, so hashing the code never overwrites it.
    let hashes = hash_offset - special * HASH_SIZE;
    if !directory.get(ident_offset..hashes)?.contains(&0) {
        return None;
    }
    for slot in 1..=special {
        let stored = &directory[hash_offset - slot * HASH_SIZE..][..HASH_SIZE];
        match blobs.iter().find(|(s, _)| *s as usize == slot) {
            Some((_, range)) => {
                if Sha256::digest(&signature[range.clone()]).as_slice() != stored {
                    return None;
                }
            }
            None if stored.iter().all(|&b| b == 0) => {}
            None => return None,
        }
    }
    // A blob in a special slot the directory has no hash for is bound by
    // nothing, so a rewrite of it would go unnoticed.
    if blobs
        .iter()
        .any(|(slot, _)| (special + 1..=LAST_SPECIAL_SLOT).contains(&(*slot as usize)))
    {
        return None;
    }
    Some(hash_offset)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(word.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 1 << 12;
    const REQUIREMENTS_SLOT: u32 = 2;
    const ARM64: u32 = 0x0100_000c;
    const X86_64: u32 = 0x0100_0007;
    // The CodeDirectory of a one-page image, after an index of one entry.
    const D: usize = PAGE + 20;

    fn put(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn blob(magic: u32, data: &[u8]) -> Vec<u8> {
        let mut blob = magic.to_be_bytes().to_vec();
        blob.extend_from_slice(&(8 + data.len() as u32).to_be_bytes());
        blob.extend_from_slice(data);
        blob
    }

    fn requirements() -> (u32, Vec<u8>) {
        (REQUIREMENTS_SLOT, blob(REQUIREMENTS, &[0; 4]))
    }

    fn cms(data: &[u8]) -> (u32, Vec<u8>) {
        (SLOT_SIGNATURE, blob(BLOB_WRAPPER, data))
    }

    /// A thin arm64 image of `code` bytes, then an ad hoc signature: one
    /// SHA-256 CodeDirectory, version 0x20400, flagged linker-signed, then
    /// `extra` blobs, whose special slots hold their hashes. The code
    /// hashes are left zero.
    fn image(code: usize, extra: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let identifier = b"fixture\0";
        let slots = code.div_ceil(PAGE);
        let special = extra
            .iter()
            .map(|(slot, _)| *slot as usize)
            .filter(|slot| *slot <= LAST_SPECIAL_SLOT)
            .max()
            .unwrap_or(0);
        let hash_offset = 88 + identifier.len() + special * HASH_SIZE;
        let directory_len = hash_offset + slots * HASH_SIZE;
        let index = 12 + 8 * (1 + extra.len());
        let signature_len =
            index + directory_len + extra.iter().map(|(_, b)| b.len()).sum::<usize>();
        let mut bytes = vec![0; code + signature_len];
        bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        let le = |bytes: &mut [u8], at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        le(&mut bytes, 4, ARM64);
        le(&mut bytes, 12, 2); // MH_EXECUTE
        le(&mut bytes, 16, 1);
        le(&mut bytes, 20, 16);
        le(&mut bytes, 32, 0x1d); // LC_CODE_SIGNATURE
        le(&mut bytes, 36, 16);
        le(&mut bytes, 40, code as u32);
        le(&mut bytes, 44, signature_len as u32);
        for (i, byte) in bytes[48..code].iter_mut().enumerate() {
            *byte = (i * 7 % 251) as u8;
        }
        let s = code;
        put(&mut bytes, s, EMBEDDED_SIGNATURE);
        put(&mut bytes, s + 4, signature_len as u32);
        put(&mut bytes, s + 8, 1 + extra.len() as u32);
        put(&mut bytes, s + 12, SLOT_CODE_DIRECTORY);
        put(&mut bytes, s + 16, index as u32);
        let d = s + index;
        put(&mut bytes, d, CODE_DIRECTORY);
        put(&mut bytes, d + 4, directory_len as u32);
        put(&mut bytes, d + 8, 0x2_0400);
        put(&mut bytes, d + 12, 0x2_0002);
        put(&mut bytes, d + 16, hash_offset as u32);
        put(&mut bytes, d + 20, 88);
        put(&mut bytes, d + 24, special as u32);
        put(&mut bytes, d + 28, slots as u32);
        put(&mut bytes, d + 32, code as u32);
        bytes[d + 36] = HASH_SIZE as u8;
        bytes[d + 37] = HASH_SHA256;
        bytes[d + 39] = 12;
        bytes[d + 88..d + 88 + identifier.len()].copy_from_slice(identifier);
        let mut at = index + directory_len;
        for (i, (slot, blob)) in extra.iter().enumerate() {
            put(&mut bytes, s + 20 + 8 * i, *slot);
            put(&mut bytes, s + 24 + 8 * i, at as u32);
            bytes[s + at..s + at + blob.len()].copy_from_slice(blob);
            if *slot as usize <= LAST_SPECIAL_SLOT {
                let hash = d + hash_offset - *slot as usize * HASH_SIZE;
                bytes[hash..hash + HASH_SIZE].copy_from_slice(&Sha256::digest(blob));
            }
            at += blob.len();
        }
        bytes
    }

    /// The code hash area of the image's CodeDirectory.
    fn hash_area(bytes: &[u8], code: usize) -> Range<usize> {
        let d = code + be32(bytes, code + 16).unwrap() as usize;
        let start = d + be32(bytes, d + 16).unwrap() as usize;
        start..start + code.div_ceil(PAGE) * HASH_SIZE
    }

    #[test]
    fn hashes_every_code_page_and_nothing_else() {
        let code = 3 * PAGE + 100;
        let mut bytes = image(code, &[requirements(), cms(&[])]);
        let before = bytes.clone();
        assert!(resign(&mut bytes));
        let expected: Vec<u8> = bytes[..code]
            .chunks(PAGE)
            .flat_map(|page| Sha256::digest(page).to_vec())
            .collect();
        let hashes = hash_area(&bytes, code);
        assert_eq!(bytes[hashes.clone()], expected);
        // Only the hashes changed, and hashing again changes nothing.
        assert_eq!(bytes[..hashes.start], before[..hashes.start]);
        assert_eq!(bytes[hashes.end..], before[hashes.end..]);
        let signed = bytes.clone();
        assert!(resign(&mut bytes));
        assert_eq!(bytes, signed);
        // A changed page changes only its own hash.
        bytes[PAGE + 1] ^= 1;
        assert!(resign(&mut bytes));
        let changed: Vec<usize> = (0..4)
            .filter(|i| {
                let at = hashes.start + i * HASH_SIZE;
                bytes[at..at + HASH_SIZE] != signed[at..at + HASH_SIZE]
            })
            .collect();
        assert_eq!(changed, [1]);
    }

    #[test]
    fn signs_each_slice_of_a_universal_image() {
        let code = PAGE + 5;
        let thin = image(code, &[]);
        let mut bytes = vec![0; PAGE];
        put(&mut bytes, 0, macho::FAT_MAGIC);
        put(&mut bytes, 4, 2);
        for (i, cpu) in [X86_64, ARM64].into_iter().enumerate() {
            let start = bytes.len().next_multiple_of(PAGE);
            let entry = 8 + 20 * i;
            put(&mut bytes, entry, cpu);
            put(&mut bytes, entry + 8, start as u32);
            put(&mut bytes, entry + 12, thin.len() as u32);
            put(&mut bytes, entry + 16, 12);
            bytes.resize(start, 0);
            bytes.extend_from_slice(&thin);
        }
        assert!(resign(&mut bytes));
        let mut signed = thin.clone();
        assert!(resign(&mut signed));
        assert_eq!(bytes[PAGE..PAGE + thin.len()], signed[..]);
        assert_eq!(bytes[bytes.len() - thin.len()..], signed[..]);
        // One slice it cannot sign, here not ad hoc, leaves both unchanged.
        let flags = bytes.len() - thin.len() + code + 20 + 15;
        bytes[flags] = 0;
        bytes[PAGE + 50] ^= 1;
        let changed = bytes.clone();
        assert!(!resign(&mut bytes));
        assert_eq!(bytes, changed);
        // An empty slice past the end of the file, found by fuzzing.
        let mut empty = vec![0; 28];
        put(&mut empty, 0, macho::FAT_MAGIC);
        put(&mut empty, 4, 1);
        put(&mut empty, 16, 1 << 20);
        assert!(!resign(&mut empty));
    }

    #[test]
    fn refuses_signatures_it_cannot_make_again() {
        let code = PAGE;
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, Damage); 11] = [
            ("not ad hoc", |b| b[D + 15] = 0),
            ("SHA-1", |b| b[D + 37] = 1),
            ("team identifier", |b| put(b, D + 48, 88)),
            ("code limit", |b| put(b, D + 32, PAGE as u32 - 1)),
            ("slot count", |b| put(b, D + 28, 2)),
            ("unknown blob", |b| put(b, PAGE + 12, 3)),
            ("special slots past the header", |b| put(b, D + 24, 1)),
            ("hashes past the directory", |b| put(b, D + 16, 10_000)),
            ("unterminated identifier", |b| {
                let directory = be32(b, D + 4).unwrap() as usize;
                put(b, D + 20, directory as u32 - 1);
                b[D + directory - 1] = 1;
            }),
            ("identifier among the hashes", |b| {
                let directory = be32(b, D + 4).unwrap() as usize;
                put(b, D + 20, directory as u32 - 1);
            }),
            ("truncated", |b| b.truncate(D + 40)),
        ];
        for (name, damage) in cases {
            let mut bytes = image(code, &[]);
            damage(&mut bytes);
            let before = bytes.clone();
            assert!(!resign(&mut bytes), "{name}");
            assert_eq!(bytes, before, "{name}");
        }
        // A CMS signature, as a non-ad hoc signature carries.
        assert!(!resign(&mut image(code, &[cms(&[1; 16])])));
        // A blob that no longer matches its special slot, such as changed
        // entitlements.
        let mut bytes = image(code, &[requirements()]);
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(!resign(&mut bytes));
        // A blob in a special slot past those the directory hashes.
        let mut bytes = image(code, &[requirements()]);
        put(&mut bytes, code + 28 + 24, 1);
        let before = bytes.clone();
        assert!(!resign(&mut bytes));
        assert_eq!(bytes, before);
        // A special slot binding a file outside the image, such as a
        // bundle's Info.plist.
        let mut bytes = image(code, &[requirements()]);
        let d = code + 28;
        let info = d + be32(&bytes, d + 16).unwrap() as usize - HASH_SIZE;
        bytes[info] = 1;
        assert!(!resign(&mut bytes));
        bytes[info] = 0;
        assert!(resign(&mut bytes));
    }

    proptest::proptest! {
        // Damage anywhere in a signed image, in a field or a hash: the
        // image is signed with only its hashes changed, then the same
        // again, or refused with nothing changed. Never a panic.
        #[test]
        fn fuzz_adhoc_signing_changes_only_hashes_or_nothing(
            edits in proptest::collection::vec((0..2 * PAGE + 400, proptest::prelude::any::<u8>()), 0..6),
        ) {
            let code = 2 * PAGE + 10;
            let mut bytes = image(code, &[requirements(), cms(&[])]);
            for (at, value) in edits {
                if let Some(byte) = bytes.get_mut(at) {
                    *byte = value;
                }
            }
            let before = bytes.clone();
            if resign(&mut bytes) {
                proptest::prop_assert_eq!(bytes.len(), before.len());
                let signed = bytes.clone();
                proptest::prop_assert!(resign(&mut bytes));
                proptest::prop_assert_eq!(&bytes, &signed);
            } else {
                proptest::prop_assert_eq!(&bytes, &before);
            }
        }
    }

    /// The seed for the `relocate_adhoc` fuzz target.
    #[test]
    #[ignore = "writes fuzz/seeds/relocate_adhoc/image"]
    fn write_fuzz_seed() {
        let mut bytes = image(PAGE + 100, &[requirements(), cms(&[])]);
        assert!(resign(&mut bytes));
        let dir = std::path::Path::new("../../fuzz/seeds/relocate_adhoc");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("image"), bytes).unwrap();
    }
}
