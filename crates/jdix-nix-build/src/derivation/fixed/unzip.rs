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

/// Open an archive with at most `max_entries`, and with a comment only if
/// `allow_comment` is set.
pub(super) fn open<R: Read + Seek>(
    mut reader: R,
    max_entries: usize,
    allow_comment: bool,
) -> io::Result<ZipArchive<R>> {
    let (entries, directory_start) = directory(&mut reader, max_entries, allow_comment)?;
    let mut archive = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        reader,
    )?;
    if archive.len() != entries || archive.central_directory_start() != directory_start {
        return Err(invalid("inconsistent ZIP directory"));
    }
    archive.validate_header_consistency()?;
    Ok(archive)
}

/// The number of entries and the start of the central directory. Only the
/// ordinary end record is supported. This bounds the entry count before the ZIP
/// reader allocates its index.
fn directory(
    mut reader: impl Read + Seek,
    max_entries: usize,
    allow_comment: bool,
) -> io::Result<(usize, u64)> {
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
    let word = |at| u16::from_le_bytes([end[at], end[at + 1]]);
    let long = |at| u64::from(word(at)) | u64::from(word(at + 2)) << 16;
    let entries = usize::from(word(10));
    let size = long(12);
    let start = long(16);
    let zip64 = match footer.checked_sub(20) {
        Some(at) => {
            reader.seek(SeekFrom::Start(at))?;
            let mut locator = [0u8; 4];
            reader.read_exact(&mut locator)?;
            locator == *b"PK\x06\x07"
        }
        None => false,
    };
    if end[4..8] != [0; 4]
        || word(8) != word(10)
        || entries == usize::from(u16::MAX)
        || entries > max_entries
        || entries as u64 > size / 46
        || start.checked_add(size) != Some(footer)
        || zip64
    {
        return Err(invalid("unsupported ZIP directory"));
    }
    reader.seek(SeekFrom::Start(0))?;
    Ok((entries, start))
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
