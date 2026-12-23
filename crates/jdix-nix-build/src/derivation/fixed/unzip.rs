//! ZIP archives from a download, read with bounds and unpacked without
//! following anything they contain.

use super::set_mode;
use super::tar::invalid;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use zip::{
    CompressionMethod, ZipArchive,
    read::{ArchiveOffset, Config},
};

/// Longest target of a symbolic link.
const MAX_LINK: u64 = 4096;
/// The paths and targets of all links of an output, which are kept in memory.
const MAX_LINKS: usize = 32 << 20;
/// Names in the path of a file or directory in an output, the same limit as for
/// every output.
const MAX_DEPTH: usize = 256;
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

/// The number of files and directories that `paths` make in a directory at
/// `depth` in the output, or an error if one is too deep. An empty path is that
/// directory.
fn count_entries(paths: &[String], depth: usize) -> io::Result<usize> {
    let paths = paths.iter().filter(|path| !path.is_empty());
    let mut paths: Vec<_> = paths.map(|path| path.split('/')).collect();
    if paths
        .iter()
        .any(|path| depth + path.clone().count() > MAX_DEPTH)
    {
        return Err(invalid(format!(
            "files or directories more than {MAX_DEPTH} deep in the output"
        )));
    }
    // Next to each other in this order are the paths with the most parents in
    // common, so only the rest of a path is new.
    paths.sort_unstable_by(|a, b| a.clone().cmp(b.clone()));
    let mut count = 0;
    let mut last = "".split('/');
    for path in paths {
        let known = path.clone().zip(last).take_while(|(a, b)| a == b).count();
        count += path.clone().count() - known;
        last = path;
    }
    Ok(count)
}

/// Unpacks the archives of one output, with common limits.
///
/// Nothing in the output may be a link before [Self::finish], so no path leads
/// through one, also if the file system takes the directories of two archives
/// for the same one because it ignores case.
#[must_use]
pub(super) struct Unpacker {
    root: PathBuf,
    /// What the files may still add up to.
    bytes: u64,
    /// How many files and directories may still be created. Directories that
    /// only the path of a file names count too.
    entries: usize,
    /// What the paths and targets of `links` may still add up to.
    link_bytes: usize,
    links: Vec<(PathBuf, Vec<u8>)>,
}

impl Unpacker {
    /// For the output at `root`.
    pub(super) fn new(root: &Path, bytes: u64, entries: usize) -> Self {
        Self {
            root: root.to_owned(),
            bytes,
            entries,
            link_bytes: MAX_LINKS,
            links: Vec::new(),
        }
    }

    /// Count `dirs` in the output and the directories they are in, before the
    /// caller creates them. [Self::unpack] counts only what is in its `dest`.
    pub(super) fn reserve(&mut self, dirs: impl IntoIterator<Item = String>) -> io::Result<()> {
        self.charge(&dirs.into_iter().collect::<Vec<_>>(), 0)
    }

    fn charge(&mut self, paths: &[String], depth: usize) -> io::Result<()> {
        self.entries = self
            .entries
            .checked_sub(count_entries(paths, depth)?)
            .ok_or_else(|| invalid("too many files and directories in the output"))?;
        Ok(())
    }

    /// Create the links of all archives.
    pub(super) fn finish(self) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        for (path, target) in self.links {
            let target = std::ffi::OsStr::from_bytes(&target);
            std::os::unix::fs::symlink(target, &path).map_err(|err| match err.kind() {
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => invalid(format!(
                    "conflicting paths in a ZIP archive: {}",
                    path.display()
                )),
                _ => err,
            })?;
        }
        Ok(())
    }

    /// Unpack `archive` as the new directory `dest`, except for its links. If a
    /// single directory holds everything, its contents are unpacked instead.
    pub(super) fn unpack(&mut self, archive: &Path, dest: &Path) -> io::Result<()> {
        let reader = BufReader::new(fs::File::open(archive)?);
        let mut archive = open(reader, usize::from(u16::MAX), true)?;
        let mut paths = Vec::with_capacity(archive.len());
        let mut tops = BTreeSet::new();
        let mut files_on_top = false;
        for index in 0..archive.len() {
            let entry = archive.by_index_raw(index)?;
            let path = std::str::from_utf8(entry.name_raw())
                .ok()
                .and_then(|name| name.strip_suffix('/').or(Some(name)))
                .filter(|name| {
                    !name
                        .split('/')
                        .any(|part| matches!(part, "" | "." | "..") || part.contains(['\\', '\0']))
                })
                .ok_or_else(|| invalid("invalid path in a ZIP archive"))?
                .to_owned();
            files_on_top |= !path.contains('/') && !entry.is_dir();
            tops.insert(path.split('/').next().unwrap_or_default().to_owned());
            paths.push(path);
        }
        if tops.len() == 1 && !files_on_top {
            for path in &mut paths {
                let inner = path.split_once('/').map(|(_, inner)| inner);
                *path = inner.unwrap_or_default().to_owned();
            }
        }
        // Before anything is created.
        let parents = dest.strip_prefix(&self.root).map_err(io::Error::other)?;
        self.charge(&paths, parents.components().count())?;

        fs::create_dir(dest)?;
        for (index, path) in paths.iter().enumerate() {
            if path.is_empty() {
                continue;
            }
            let path = dest.join(path);
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                fs::create_dir_all(&path).map_err(conflict)?;
                continue;
            }
            if !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(invalid("unsupported compression in a ZIP archive"));
            }
            let mode = entry.unix_mode().unwrap_or(0);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(conflict)?;
            }
            let size = entry.size();
            self.bytes = self
                .bytes
                .checked_sub(size)
                .ok_or_else(|| invalid("ZIP archive exceeds the unpacked size limit"))?;
            let copied = match mode & 0o170_000 {
                0 | 0o100_000 => {
                    let mut file = fs::File::create_new(&path).map_err(conflict)?;
                    let copied = io::copy(&mut entry.by_ref().take(size + 1), &mut file)?;
                    drop(file);
                    set_mode(&path, if mode & 0o100 == 0 { 0o444 } else { 0o555 })?;
                    copied
                }
                0o120_000 if size <= MAX_LINK => {
                    let mut target = Vec::new();
                    let copied = entry.by_ref().take(size + 1).read_to_end(&mut target)?;
                    if target.is_empty() || target.contains(&0) {
                        return Err(invalid("invalid link in a ZIP archive"));
                    }
                    self.link_bytes = self
                        .link_bytes
                        .checked_sub(path.as_os_str().len() + target.len())
                        .ok_or_else(|| invalid("too many links in the ZIP archives"))?;
                    self.links.push((path, target));
                    copied as u64
                }
                _ => return Err(invalid("unsupported entry in a ZIP archive")),
            };
            if copied != size {
                return Err(invalid("incorrect size of an entry in a ZIP archive"));
            }
        }
        Ok(())
    }
}

/// Two entries of one name, or a file where a directory has to be.
fn conflict(err: io::Error) -> io::Error {
    match err.kind() {
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => {
            invalid("conflicting paths in a ZIP archive")
        }
        _ => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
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

    #[test]
    fn archives_share_their_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let mut zip = ZipWriter::new(fs::File::create(path("zip")).unwrap());
        for name in ["top/a/b/one", "top/a/b/two", "top/a/three", "top/c"] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(b"text").unwrap();
        }
        zip.add_directory("top/a", SimpleFileOptions::default())
            .unwrap();
        zip.finish().unwrap();

        // Four files, and the directories `a` and `b`.
        let mut unpacker = Unpacker::new(&path(""), 39, 20);
        unpacker
            .reserve(["1", "2", "3"].map(str::to_owned))
            .unwrap();
        unpacker.unpack(&path("zip"), &path("1")).unwrap();
        assert_eq!((unpacker.bytes, unpacker.entries), (23, 11));
        unpacker.unpack(&path("zip"), &path("2")).unwrap();
        assert_eq!((unpacker.bytes, unpacker.entries), (7, 5));
        let error = unpacker.unpack(&path("zip"), &path("3")).unwrap_err();
        assert!(error.to_string().contains("too many files"), "{error}");
        assert!(!path("3").exists());
        unpacker.entries = 6;
        let error = unpacker.unpack(&path("zip"), &path("3")).unwrap_err();
        assert!(error.to_string().contains("size limit"), "{error}");
    }

    /// A file system that ignores case can take the directories of two packages
    /// for the same one.
    #[test]
    fn no_archive_is_unpacked_through_a_link_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::create_dir(path("outside")).unwrap();
        let options = SimpleFileOptions::default();
        let mut zip = ZipWriter::new(fs::File::create(path("links")).unwrap());
        zip.start_file("file", options).unwrap();
        zip.add_symlink("link", path("outside").to_str().unwrap(), options)
            .unwrap();
        zip.finish().unwrap();
        let mut zip = ZipWriter::new(fs::File::create(path("files")).unwrap());
        zip.start_file("evil", options).unwrap();
        zip.finish().unwrap();

        let mut unpacker = Unpacker::new(&path(""), 100, 100);
        unpacker.unpack(&path("links"), &path("out")).unwrap();
        fs::create_dir_all(path("out/link")).unwrap();
        unpacker
            .unpack(&path("files"), &path("out/link/nested"))
            .unwrap();
        let error = unpacker.finish().unwrap_err();
        assert!(error.to_string().contains("conflicting paths"), "{error}");
        assert_eq!(fs::read_dir(path("outside")).unwrap().count(), 0);

        let mut unpacker = Unpacker::new(&path(""), 100, 100);
        unpacker.unpack(&path("links"), &path("alone")).unwrap();
        assert!(!path("alone/link").exists());
        unpacker.finish().unwrap();
        assert_eq!(fs::read_link(path("alone/link")).unwrap(), path("outside"));

        let mut unpacker = Unpacker::new(&path(""), 100, 100);
        unpacker.link_bytes = 10;
        let error = unpacker.unpack(&path("links"), &path("many")).unwrap_err();
        assert!(error.to_string().contains("too many links"), "{error}");
    }
}
