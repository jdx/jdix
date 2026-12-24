//! ZIP archives from a download, read with bounds.

use super::tar::invalid;
use std::io::{self, Read, Seek, SeekFrom};
use zip::{
    ZipArchive,
    read::{ArchiveOffset, Config},
};

/// The end record without a comment.
const END: usize = 22;
/// The ZIP64 end record without extensible data, and what says where it is.
const END64: usize = 56;
const LOCATOR: usize = 20;

/// Open an archive with at most `max_entries`, and with a comment only if
/// `allow_comment` is set.
pub(super) fn open<R: Read + Seek>(
    mut reader: R,
    max_entries: usize,
    allow_comment: bool,
) -> io::Result<ZipArchive<R>> {
    let list = directory(&mut reader, max_entries, allow_comment)?;
    let mut archive = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        reader,
    )?;
    if archive.len() != list.entries || archive.central_directory_start() != list.start {
        return Err(invalid("inconsistent ZIP directory"));
    }
    archive.validate_header_consistency()?;
    Ok(archive)
}

/// The list of an archive's entries, as its last records say.
pub(super) struct Directory {
    pub(super) entries: usize,
    start: u64,
    pub(super) size: u64,
}

/// Find the list of entries. This bounds their number before the ZIP reader
/// allocates its index. The ZIP64 records are only supported for a number of
/// entries that the ordinary end record cannot hold, see 4.3.14 to 4.3.16 of
/// <https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT>.
pub(super) fn directory(
    mut reader: impl Read + Seek,
    max_entries: usize,
    allow_comment: bool,
) -> io::Result<Directory> {
    let len = reader.seek(SeekFrom::End(0))?;
    let comment = if allow_comment { u16::MAX.into() } else { 0 };
    let tail_start = len.saturating_sub(END as u64 + comment);
    reader.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    (&mut reader)
        .take(END as u64 + comment)
        .read_to_end(&mut tail)?;
    let at = (0..=tail.len().saturating_sub(END))
        .rev()
        .find(|&at| {
            tail[at..].starts_with(b"PK\x05\x06")
                && tail.get(at + 20..at + END).is_some_and(|size| {
                    usize::from(u16::from_le_bytes([size[0], size[1]])) == tail.len() - at - END
                })
        })
        .ok_or_else(|| invalid("unsupported ZIP directory"))?;
    let end = &tail[at..];
    let footer = tail_start + at as u64;
    let mut list = Directory {
        entries: number::<2>(end, 10) as usize,
        start: number::<4>(end, 16),
        size: number::<4>(end, 12),
    };
    let mut list_end = footer;
    let mut locator = [0; LOCATOR];
    if let Some(at) = footer.checked_sub(LOCATOR as u64) {
        reader.seek(SeekFrom::Start(at))?;
        reader.read_exact(&mut locator)?;
    }
    let zip64 = locator.starts_with(b"PK\x06\x07");
    let many = list.entries == usize::from(u16::MAX);
    if end[4..8] != [0; 4] || number::<2>(end, 8) != number::<2>(end, 10) || zip64 != many {
        return Err(invalid("unsupported ZIP directory"));
    }
    if zip64 {
        let record = footer.checked_sub((END64 + LOCATOR) as u64);
        let large = match record {
            Some(at) => directory64(&mut reader, &locator, at)?,
            None => None,
        };
        // The ordinary record has the same numbers, or says that it has none.
        let same = |old: u64, new: u64| old == new || old == u64::from(u32::MAX);
        list = large
            .filter(|new| {
                new.entries >= list.entries
                    && same(list.start, new.start)
                    && same(list.size, new.size)
            })
            .ok_or_else(|| invalid("unsupported ZIP directory"))?;
        list_end -= (END64 + LOCATOR) as u64;
    }
    if list.entries > max_entries
        || list.entries as u64 > list.size / 46
        || list.start.checked_add(list.size) != Some(list_end)
    {
        return Err(invalid("unsupported ZIP directory"));
    }
    reader.seek(SeekFrom::Start(0))?;
    Ok(list)
}

/// What the ZIP64 end record at `at`, right before `locator`, says, or `None` if
/// it is not there or for an archive in several parts.
fn directory64(
    reader: &mut (impl Read + Seek),
    locator: &[u8; LOCATOR],
    at: u64,
) -> io::Result<Option<Directory>> {
    let mut end = [0; END64];
    reader.seek(SeekFrom::Start(at))?;
    reader.read_exact(&mut end)?;
    let valid = locator[4..8] == [0; 4]
        && number::<8>(locator, 8) == at
        && number::<4>(locator, 16) == 1
        && end.starts_with(b"PK\x06\x06")
        // Its size without the first two fields, so nothing follows.
        && number::<8>(&end, 4) == END64 as u64 - 12
        && end[16..24] == [0; 8]
        && end[24..32] == end[32..40];
    let entries = usize::try_from(number::<8>(&end, 32)).ok();
    Ok(entries.filter(|_| valid).map(|entries| Directory {
        entries,
        start: number::<8>(&end, 48),
        size: number::<8>(&end, 40),
    }))
}

/// The number of `N` bytes at `at` in a record.
fn number<const N: usize>(record: &[u8], at: usize) -> u64 {
    let bytes = record[at..at + N].iter().rev();
    bytes.fold(0, |number, byte| number << 8 | u64::from(*byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::{ZipWriter, write::SimpleFileOptions};

    /// Go writes the largest numbers in the ordinary record, the `zip` crate
    /// those that fit.
    #[test]
    fn reads_more_entries_than_the_ordinary_record_can_have() {
        const COUNT: usize = 65_536;
        let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
        for index in 0..COUNT {
            zip.start_file(format!("{index:05}"), SimpleFileOptions::default())
                .unwrap();
        }
        let good = zip.finish().unwrap().into_inner();
        let end = good.len() - END;
        let end64 = end - LOCATOR - END64;
        let read = |bytes: &[u8], max| {
            let archive = open(io::Cursor::new(bytes), max, false)?;
            io::Result::Ok(archive.len())
        };
        assert_eq!(read(&good, COUNT).unwrap(), COUNT);
        assert!(read(&good, COUNT - 1).is_err());
        let mut masked = good.clone();
        masked[end + 12..end + 20].fill(0xff);
        assert_eq!(read(&masked, COUNT).unwrap(), COUNT);
        for bytes in [&good, &masked] {
            let list = directory(io::Cursor::new(bytes), COUNT, false).unwrap();
            assert_eq!(list.size, COUNT as u64 * (46 + 5));
        }

        // Each field that is wrong, by the record it is in.
        let locator = end - LOCATOR;
        for at in [
            end + 4,
            end + 8,
            end + 10,
            end + 12,
            end + 16,
            locator,
            locator + 4,
            locator + 8,
            locator + 16,
            end64,
            end64 + 4,
            end64 + 16,
            end64 + 20,
            end64 + 24,
            end64 + 32,
            end64 + 40,
            end64 + 48,
        ] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert!(read(&bad, 2 * COUNT).is_err(), "{at}");
        }

        // One that does not need the records.
        let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
        zip.set_raw_zip64_extensible_data_sector(Box::default());
        zip.start_file("a", SimpleFileOptions::default()).unwrap();
        assert!(read(&zip.finish().unwrap().into_inner(), COUNT).is_err());
    }
}
