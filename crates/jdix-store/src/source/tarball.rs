//! Convert a downloaded source tarball into the NAR that Nix hashes for a
//! locked `github`, `gitlab` or `tarball` input. Extraction happens in memory.
//! No host path is created, read or followed.

use super::{Limited, MAX_PATH, invalid, too_large};
use crate::nar::{self, MAGIC, MAX_DEPTH, write_string};
use bzip2::bufread::MultiBzDecoder;
use flate2::bufread::MultiGzDecoder;
use lzma_rust2::XzReader;
use sparse::SparseFile;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry as Slot;
use std::io::{self, BufRead, Read, Write};
use std::ops::Range;

mod sparse;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod spool;
mod zip;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use spool::SpoolFile;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use spool::{Capped, Spooled};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use spool::{Download, Spool, SpoolError, UnpackedDownload};
pub use zip::nar_from_zip;

/// Per-archive budgets. Both are capped at the store's own limits:
/// [super::LargeSource::MAX_NAR] (1 GiB on 64-bit, 512 MiB on 32-bit) of NAR
/// bytes and [Self::MAX_ENTRIES]. Functions for archives that stay in a file allow
/// [super::LargeSource::MAX_FILE_NAR] instead, and say so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TarballLimits {
    /// Maximum size of the resulting uncompressed NAR.
    pub nar_bytes: usize,
    /// Maximum number of nodes in the stripped tree, including its root.
    pub entries: usize,
}

impl Default for TarballLimits {
    /// The large-source limits of [super::LargeSource]: `LargeSource::MAX_NAR`
    /// (1 GiB on 64-bit, 512 MiB on 32-bit) and 400,000 entries.
    fn default() -> Self {
        Self {
            nar_bytes: super::LargeSource::MAX_NAR,
            entries: nar::MAX_NODES,
        }
    }
}

/// A canonical NAR that matched its pinned `narHash`.
#[derive(Debug)]
pub struct TarballNar {
    /// The complete, authenticated archive and its node count.
    pub archive: super::PinnedArchive,
    /// Entries at the top level of the archive, before a lone directory is
    /// stripped. fetchzip with `stripRoot` requires exactly one.
    pub top_level: usize,
    /// The newest modification time of any entry, in whole Unix seconds,
    /// or 0 if none is later. Nix reports it as a tarball's `lastModified`.
    pub last_modified: u64,
}

/// Unpack a gzip, bzip2, xz or uncompressed tar archive and serialize it as a
/// NAR the way Nix's tarball fetchers do. Return it only if its SHA-256 matches
/// the caller-pinned SRI `nar_hash`. Linux and macOS also accept zstd archives.
///
/// As in current Nix, a lone top-level directory becomes the root. Otherwise,
/// including for a lone file, the archive root itself is kept. Directories
/// are sorted by raw name bytes. The owner-executable bit
/// is the only mode kept. Symlinks stay symlinks with their exact target and
/// are never followed. A hard link becomes a copy of an earlier regular file
/// in the same archive. PAX global headers are ignored. GNU long-name and PAX
/// records are limited to 64 KiB each. File contents, names and link targets
/// are charged to the NAR budget as they are read.
///
/// Absolute paths, `..`, duplicate non-directory entries, entries below a
/// file or symlink, hard links to anything else and device or FIFO entries are
/// rejected. So are sparse files, except in version 1.0 of the PAX format. Unknown compression formats fail with
/// [io::ErrorKind::Unsupported]. Bound the compressed transfer separately.
pub fn nar_from_tarball(
    archive: &[u8],
    nar_hash: &str,
    limits: TarballLimits,
) -> io::Result<TarballNar> {
    limits.unpack_tarball(archive, nar_hash, &mut TarballWork::default())
}

/// What an archive unpacked to, even if it was refused in the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TarballWork {
    /// Decompressed bytes that were read.
    pub bytes: usize,
    pub entries: usize,
}

impl TarballLimits {
    /// Most entries that any archive of a source may have, such as a flake input.
    /// [Self::default] allows 400,000, as for the archives of a cache.
    pub const MAX_ENTRIES: usize = 1_000_000;

    /// Like [nar_from_tarball], and also add to `work` what was unpacked,
    /// so that a caller can charge a refused archive to a shared limit.
    pub fn unpack_tarball(
        self,
        archive: &[u8],
        nar_hash: &str,
        work: &mut TarballWork,
    ) -> io::Result<TarballNar> {
        let (nar, top_level, last_modified) = read_counted(archive, self, work)?.finish()?;
        // Authenticate the exact bytes and re-check them with the shared decoder.
        Ok(TarballNar {
            archive: self.verify_nar(nar, nar_hash)?,
            top_level,
            last_modified,
        })
    }
}

/// Like [nar_from_tarball] for an archive with no pinned hash, such as a
/// GitHub commit fetched by its revision alone. Returns the NAR and its
/// SHA-256 SRI. The result is only as trustworthy as the transport.
pub fn nar_from_unpinned_tarball(
    archive: &[u8],
    limits: TarballLimits,
) -> io::Result<(TarballNar, String)> {
    let (nar, top_level, last_modified) = unpack(archive, limits)?;
    let hash = super::nar_hash(&nar);
    Ok((
        TarballNar {
            archive: limits.verify_nar(nar, &hash)?,
            top_level,
            last_modified,
        },
        hash,
    ))
}

/// How nixpkgs' `fetchzip` with `stripRoot = true` unpacks a download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fetchzip {
    /// Read a ZIP archive as [nar_from_zip] does instead of a tar archive.
    pub zip: bool,
    /// Leave out top-level entries whose name starts with a dot. Before
    /// December 2022, `fetchzip` listed the archive with `ls` and `echo *`,
    /// which do not show them. They still count toward [TarballLimits], which
    /// bounds the work of reading an archive.
    ///
    /// A lone entry whose name `echo` takes as an option, such as `-n`, is
    /// refused as [io::ErrorKind::Unsupported]. The script then moves the
    /// whole directory instead of that entry.
    pub skip_hidden: bool,
}

impl Fetchzip {
    /// Unpack an archive like [nar_from_tarball] or [nar_from_zip], but
    /// require exactly one top-level entry, as the `fetchzip` script does.
    pub fn unpack(
        self,
        archive: &[u8],
        nar_hash: &str,
        limits: TarballLimits,
    ) -> io::Result<TarballNar> {
        let mut tree = if self.zip {
            zip::read(archive, limits)?
        } else {
            read(archive, limits)?
        };
        if self.skip_hidden {
            tree.root.retain(|name, _| !name.starts_with(b"."));
        }
        if tree.root.len() != 1 {
            return Err(invalid("fetchzip requires exactly one top-level entry"));
        }
        if self.skip_hidden && tree.root.keys().any(|name| is_echo_option(name)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the fetchzip script reads the top-level name as an option of echo",
            ));
        }
        let (nar, top_level, last_modified) = tree.finish()?;
        Ok(TarballNar {
            archive: limits.verify_nar(nar, nar_hash)?,
            top_level,
            last_modified,
        })
    }
}

impl TarballLimits {
    /// Unpack a gzip, bzip2, xz or uncompressed tar archive like
    /// [nar_from_tarball], but keep its one top-level entry, a directory or
    /// not, as the only entry `name` of the result. Nix's
    /// `builtin:unpack-channel` does this. An archive with no or several
    /// top-level entries is refused, and so is a `name` that is not a plain
    /// file name. No hash is compared: the caller has to trust the archive.
    pub fn unpack_renamed(self, archive: &[u8], name: &str) -> io::Result<super::PinnedArchive> {
        if matches!(components(name.as_bytes())?[..], [part] if part == name.as_bytes()) {
            let nar = read(archive, self)?.finish_renamed(name)?;
            let hash = super::nar_hash(&nar);
            return self.verify_nar(nar, &hash);
        }
        Err(invalid(
            "the new name of the top-level entry is no file name",
        ))
    }

    /// Read a downloaded NAR of a directory, compressed with xz if `xz` is
    /// set. No hash is compared: the caller has to check the result.
    pub fn unpack_nar(self, download: Vec<u8>, xz: bool) -> io::Result<super::PinnedArchive> {
        let nar = if xz {
            let max = self.nar_bytes.min(super::LargeSource::MAX_NAR);
            let reader = XzReader::new_mem_limit(&download[..], true, crate::XZ_MEMORY_KIB);
            let mut nar = Vec::new();
            reader.take(max as u64 + 1).read_to_end(&mut nar)?;
            nar
        } else {
            download
        };
        let hash = super::nar_hash(&nar);
        // Refuses one over the limit.
        self.verify_nar(nar, &hash)
    }
}

/// Whether bash's `echo` takes a word as options instead of printing it.
fn is_echo_option(word: &[u8]) -> bool {
    word.strip_prefix(b"-")
        .is_some_and(|flags| !flags.is_empty() && flags.iter().all(|flag| b"neE".contains(flag)))
}

fn unpack(archive: &[u8], limits: TarballLimits) -> io::Result<(Vec<u8>, usize, u64)> {
    read(archive, limits)?.finish()
}

fn read(archive: &[u8], limits: TarballLimits) -> io::Result<Tree> {
    read_counted(archive, limits, &mut TarballWork::default())
}

fn read_counted(archive: &[u8], limits: TarballLimits, work: &mut TarballWork) -> io::Result<Tree> {
    count(Tree::new(limits), Packed::Slice(archive), work)
}

// Like [read_counted], with temporary files in `spool`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_packed(
    archive: Packed<'_>,
    limits: TarballLimits,
    most: usize,
    spool: Option<Spool>,
    work: &mut TarballWork,
) -> io::Result<Tree> {
    let mut tree = Tree::up_to(most, limits);
    tree.spool = spool;
    count(tree, archive, work)
}

fn count(mut tree: Tree, archive: Packed<'_>, work: &mut TarballWork) -> io::Result<Tree> {
    let result = fill(&mut tree, archive, &mut work.bytes);
    work.entries = work.entries.saturating_add(tree.entries);
    work.bytes = work.bytes.saturating_add(tree.holes);
    result.map(|()| tree)
}

// A compressed or plain archive, before it is unpacked.
enum Packed<'a> {
    Slice(&'a [u8]),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File(&'a SpoolFile),
    // Read once, while it arrives.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Pieces(spool::Pieces),
}

impl<'a> Packed<'a> {
    // Enough of the start to tell the format, and the decoded archive.
    fn decompress(self) -> io::Result<(Vec<u8>, Box<dyn Read + 'a>)> {
        let mut head = Vec::with_capacity(512);
        let decoded = match self {
            Self::Slice(bytes) => {
                head.extend_from_slice(&bytes[..bytes.len().min(512)]);
                decoder(&head, bytes)
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => {
                spool::SpoolReader::new(file)
                    .take(512)
                    .read_to_end(&mut head)?;
                let file = spool::SpoolReader::new(file);
                decoder(&head, io::BufReader::with_capacity(256 << 10, file))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Pieces(mut pieces) => {
                pieces.by_ref().take(512).read_to_end(&mut head)?;
                let all = io::Cursor::new(head.clone()).chain(pieces);
                decoder(&head, io::BufReader::with_capacity(256 << 10, all))
            }
        }?;
        Ok((head, decoded))
    }
}

fn fill(tree: &mut Tree, archive: Packed<'_>, bytes: &mut usize) -> io::Result<()> {
    let limits = tree.limits;
    let (head, decoded) = archive.decompress()?;
    let decoded = Bounded {
        inner: Counted {
            inner: decoded,
            bytes,
        },
        // Content is charged against the NAR budget. Headers, extension
        // records and padding take at most a few blocks per entry.
        remaining: limits
            .nar_bytes
            .saturating_add(limits.entries.saturating_mul(4 << 10))
            .saturating_add(64 << 10),
    };
    let mut tar = tar::Archive::new(decoded);
    // Raw iteration keeps the tar crate from buffering GNU long names and
    // PAX records of any size. Read them here with a cap instead.
    let mut pending = Extensions::default();
    for entry in tar.entries()?.raw(true) {
        let mut entry = entry?;
        if !pending.absorb(&mut entry)? {
            tree.add(entry, std::mem::take(&mut pending))?;
        }
    }
    if !pending.is_empty() {
        return Err(invalid("source archive ends after an extension record"));
    }
    let mut rest = tar.into_inner();
    // The parser stops at the end blocks, but bzip2 checks a block only after
    // its last byte. As in Nix, a damaged or cut stream fails. What is left is
    // padding, which the parser does not count for the other formats.
    if is_bzip2(&head) {
        rest.remaining = MAX_PADDING;
        io::copy(&mut rest, &mut io::sink())?;
    }
    Ok(())
}

/// Serialize regular files as the canonical NAR of a source directory, as
/// Nix would copy them into its store. Paths are slash-separated and
/// relative. Parent directories are implied, so empty directories and
/// symlinks cannot be expressed. Reject duplicates, conflicting entries,
/// traversal and archives exceeding the store's NAR limits.
pub fn nar_from_files<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8], bool)>,
) -> io::Result<Vec<u8>> {
    let mut root = BTreeMap::new();
    // Bound copies before making them. The NAR holds each file's own name
    // and contents once, so their sum is a lower bound on its size.
    // Encoding checks the full size, including shared directory names.
    let mut size = 0usize;
    let mut entries = 1;
    let mut data = Vec::new();
    for (path, contents, executable) in files {
        let parts = components(path.as_bytes())?;
        if parts.len() > MAX_DEPTH {
            return Err(invalid("source files exceed the archive depth limit"));
        }
        let (name, parents) = parts
            .split_last()
            .ok_or_else(|| invalid("invalid source file path"))?;
        size = size
            .checked_add(name.len())
            .and_then(|size| size.checked_add(contents.len()))
            .filter(|size| *size <= super::LargeSource::MAX_NAR)
            .ok_or_else(|| invalid("source files exceed the archive size limit"))?;
        let mut dir = &mut root;
        for part in parents {
            let node = match dir.entry(part.to_vec()) {
                Slot::Occupied(slot) => slot.into_mut(),
                Slot::Vacant(slot) => {
                    entries += 1;
                    if entries > nar::MAX_NODES {
                        return Err(invalid("source files exceed the archive entry limit"));
                    }
                    slot.insert(Node::Directory(BTreeMap::new()))
                }
            };
            let Node::Directory(children) = node else {
                return Err(invalid("source file path conflicts with a file"));
            };
            dir = children;
        }
        entries += 1;
        if entries > nar::MAX_NODES {
            return Err(invalid("source files exceed the archive entry limit"));
        }
        let range = reserve_file(&mut data, contents.len(), super::LargeSource::MAX_NAR)?;
        data.extend_from_slice(contents);
        let file = Node::Regular {
            executable,
            contents: range,
        };
        if dir.insert(name.to_vec(), file).is_some() {
            return Err(invalid("duplicate or conflicting source file path"));
        }
    }
    let data = Data::Memory(data);
    let mut out = Limited {
        bytes: Vec::new(),
        max: super::LargeSource::MAX_NAR,
    };
    write_string(&mut out, MAGIC)?;
    encode(&mut out, &Node::Directory(root), &data)?;
    Ok(out.bytes)
}

#[cfg(test)]
fn decompress(archive: &[u8]) -> io::Result<Box<dyn Read + '_>> {
    Ok(Packed::Slice(archive).decompress()?.1)
}

// `head` is the start of what `archive` reads.
fn decoder<'a>(head: &[u8], archive: impl BufRead + 'a) -> io::Result<Box<dyn Read + 'a>> {
    Ok(match head {
        [0x1f, 0x8b, ..] => Box::new(MultiGzDecoder::new(archive)),
        // The decoder needs at most a few MiB. Parallel compressors write
        // several streams one after another.
        _ if is_bzip2(head) => Box::new(MultiBzDecoder::new(archive)),
        // A zstd stream can start with one or more skippable frames.
        // Let the same bounded decoder consume their lengths and payloads.
        [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..] => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let mut decoder = zstd::Decoder::with_buffer(archive)?;
                decoder.window_log_max(crate::ZSTD_WINDOW_LOG)?;
                Box::new(decoder)
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            return Err(io::ErrorKind::Unsupported.into());
        }
        // Check each block's dictionary before allocating it. 96 MiB covers
        // the 64 MiB dictionary of `xz -9`.
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => {
            Box::new(XzReader::new_mem_limit(archive, true, crate::XZ_MEMORY_KIB))
        }
        _ if plain_tar(head) => Box::new(archive),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported source archive format",
            ));
        }
    })
}

// The level is followed by the mark of a first block, or of the end of an empty
// stream. A plain tar can start with a file name such as `BZh1.0/a`.
fn is_bzip2(archive: &[u8]) -> bool {
    let [b'B', b'Z', b'h', b'1'..=b'9', rest @ ..] = archive else {
        return false;
    };
    rest.starts_with(&[0x31, 0x41, 0x59, 0x26, 0x53, 0x59])
        || rest.starts_with(&[0x17, 0x72, 0x45, 0x38, 0x50, 0x90])
}

// Accept POSIX and GNU headers, checksum-valid V7 headers and an archive
// that starts with its zero-filled end blocks. The parser validates the rest.
fn plain_tar(archive: &[u8]) -> bool {
    let Some(block) = archive.get(..512) else {
        return false;
    };
    if block.iter().all(|b| *b == 0) || &block[257..262] == b"ustar" {
        return true;
    }
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u32::from(*b)
            }
        })
        .sum();
    tar::Header::from_byte_slice(block).cksum().ok() == Some(sum)
}

/// GNU long names and links need at most a path and a NUL. PAX records also
/// carry keys and other attributes.
const MAX_EXTENSION: u64 = 64 << 10;

// Extension records that describe the next real entry.
#[derive(Default)]
struct Extensions {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    pax: Option<Vec<u8>>,
}

impl Extensions {
    fn is_empty(&self) -> bool {
        self.path.is_none() && self.link.is_none() && self.pax.is_none()
    }

    // Consume an extension record, or return false for a real entry.
    fn absorb<R: Read>(&mut self, entry: &mut tar::Entry<'_, R>) -> io::Result<bool> {
        let kind = entry.header().entry_type();
        let slot = if kind.is_gnu_longname() {
            &mut self.path
        } else if kind.is_gnu_longlink() {
            &mut self.link
        } else if kind.is_pax_local_extensions() {
            &mut self.pax
        } else if kind.is_pax_global_extensions() {
            // Like libarchive and the tar crate, ignore global attributes.
            if !self.is_empty() {
                return Err(invalid("misplaced source archive extension record"));
            }
            return Ok(true);
        } else {
            return Ok(false);
        };
        if slot.is_some() {
            return Err(invalid("repeated source archive extension record"));
        }
        if entry.size() > MAX_EXTENSION {
            return Err(invalid("oversized source archive extension record"));
        }
        let mut bytes = Vec::new();
        entry.take(MAX_EXTENSION).read_to_end(&mut bytes)?;
        *slot = Some(bytes);
        Ok(true)
    }

    fn pax(&self, key: &[u8]) -> io::Result<Option<&[u8]>> {
        let mut found = None;
        self.each_pax(|name, value| {
            if name == key {
                found = Some(value);
            }
        })?;
        Ok(found)
    }

    // The size of a sparse file with its holes, or None for any other entry.
    fn sparse_size(&self) -> io::Result<Option<u64>> {
        let mut sparse = false;
        self.each_pax(|name, _| sparse |= name.starts_with(b"GNU.sparse."))?;
        if !sparse {
            return Ok(None);
        }
        // Older versions have the map in other records.
        let version = (
            self.pax(b"GNU.sparse.major")?,
            self.pax(b"GNU.sparse.minor")?,
        );
        if version != (Some(b"1"), Some(b"0")) {
            return Err(invalid("unsupported sparse file in the source archive"));
        }
        self.pax(b"GNU.sparse.realsize")?
            .and_then(|size| std::str::from_utf8(size).ok()?.parse().ok())
            .map(Some)
            .ok_or_else(|| invalid("invalid size of a sparse file in the source archive"))
    }

    fn each_pax<'a>(&'a self, mut each: impl FnMut(&'a [u8], &'a [u8])) -> io::Result<()> {
        let Some(pax) = &self.pax else {
            return Ok(());
        };
        // Each record is "<length> <key>=<value>\n", where the decimal length
        // counts the whole record. Values may themselves contain newlines.
        let bad = || invalid("invalid source archive PAX record");
        let mut rest = pax.as_slice();
        while !rest.is_empty() {
            let space = rest
                .iter()
                .take(8)
                .position(|b| *b == b' ')
                .filter(|i| *i > 0 && rest[..*i].iter().all(u8::is_ascii_digit))
                .ok_or_else(bad)?;
            let len: usize = std::str::from_utf8(&rest[..space])
                .ok()
                .and_then(|digits| digits.parse().ok())
                .filter(|len| *len > space + 1 && *len <= rest.len())
                .ok_or_else(bad)?;
            let record = rest[space + 1..len].strip_suffix(b"\n").ok_or_else(bad)?;
            let eq = record.iter().position(|b| *b == b'=').ok_or_else(bad)?;
            each(&record[..eq], &record[eq + 1..]);
            rest = &rest[len..];
        }
        Ok(())
    }

    // GNU names end with a NUL. PAX values take precedence over the header.
    fn name<'a>(gnu: &'a Option<Vec<u8>>, pax: Option<&'a [u8]>) -> Option<&'a [u8]> {
        gnu.as_deref()
            .map(|name| name.strip_suffix(&[0]).unwrap_or(name))
            .or(pax)
    }
}

// Retained contents, names and link targets, checked while reading. The
// encoded NAR has its own check with a different reason.
fn content_limit() -> io::Error {
    too_large("source archive content exceeds size limit")
}

// Fail, rather than truncate, once the decompressed stream exceeds its bound.
// More padding than any usual tar record size leaves after the end blocks.
const MAX_PADDING: usize = 4 << 20;

// Adds up what a decoder gave. A read that fails later in the stream may have
// decoded as much as was asked for, so it counts in full.
struct Counted<'a, R> {
    inner: R,
    bytes: &'a mut usize,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        let read = match &result {
            Ok(read) => *read,
            Err(_) if *self.bytes > 0 => buf.len(),
            Err(_) => 0,
        };
        *self.bytes = self.bytes.saturating_add(read);
        result
    }
}

struct Bounded<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return match self.inner.read(&mut [0])? {
                0 => Ok(0),
                _ => Err(too_large("decompressed source archive exceeds limit")),
            };
        }
        let len = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..len])?;
        self.remaining -= read;
        Ok(read)
    }
}

// One backing allocation for regular-file bytes. Ranges survive growth
// and let hard links reuse their target's bytes until NAR serialization.
fn reserve_file(data: &mut Vec<u8>, size: usize, limit: usize) -> io::Result<Range<usize>> {
    let start = data.len();
    let end = start
        .checked_add(size)
        .filter(|&n| n <= limit)
        .ok_or_else(content_limit)?;
    if end > data.capacity() {
        let capacity = data.capacity().saturating_mul(2).max(end).min(limit);
        data.try_reserve_exact(capacity - start)
            .map_err(io::Error::other)?;
    }
    Ok(start..end)
}

enum Node {
    Directory(BTreeMap<Vec<u8>, Node>),
    Regular {
        executable: bool,
        contents: Range<usize>,
    },
    Symlink(Vec<u8>),
}

// Spill regular-file staging bytes to an unlinked temp file once they exceed
// this threshold, so large tarballs do not hold both extracted file data and
// the serialized NAR in memory at the same time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const SPOOL_THRESHOLD: usize = 8 << 20;

// The most that a NAR has for one entry besides its name and its contents or target,
// which is an executable file's.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ENTRY_NAR: usize = 222;

// Also holds a download.
enum Data {
    Memory(Vec<u8>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File {
        file: SpoolFile,
        len: usize,
    },
}

impl Data {
    fn new() -> Self {
        Self::Memory(Vec::new())
    }

    fn read_entry(
        &mut self,
        entry: &mut impl Read,
        size: usize,
        limit: usize,
        #[cfg(any(target_os = "linux", target_os = "macos"))] spool: Option<&Spool>,
    ) -> io::Result<Range<usize>> {
        self.read_entry_with_threshold(
            entry,
            size,
            limit,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            spool,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            SPOOL_THRESHOLD,
        )
    }

    fn read_entry_with_threshold(
        &mut self,
        entry: &mut impl Read,
        size: usize,
        limit: usize,
        #[cfg(any(target_os = "linux", target_os = "macos"))] spool: Option<&Spool>,
        #[cfg(any(target_os = "linux", target_os = "macos"))] threshold: usize,
    ) -> io::Result<Range<usize>> {
        let start = match self {
            Self::Memory(data) => data.len(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File { len, .. } => *len,
        };
        let end = start
            .checked_add(size)
            .filter(|&n| n <= limit)
            .ok_or_else(content_limit)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if end > threshold
            && let Self::Memory(data) = self
        {
            let mut file = match spool {
                Some(spool) => spool.create(),
                None => Spool::default().create(),
            }?;
            file.write_all(data)?;
            *self = Self::File {
                file,
                len: data.len(),
            };
        }
        match self {
            Self::Memory(data) => {
                let range = reserve_file(data, size, limit)?;
                if entry.read_to_end(data)? != size {
                    return Err(invalid("truncated source archive file"));
                }
                Ok(range)
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File { file, len } => {
                let copied = io::copy(&mut entry.take(size as u64), file)?;
                if copied != size as u64 {
                    return Err(invalid("truncated source archive file"));
                }
                *len = end;
                Ok(start..end)
            }
        }
    }

    fn write_nar_string(&self, out: &mut impl Write, range: Range<usize>) -> io::Result<()> {
        match self {
            Self::Memory(data) => write_string(out, &data[range]),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File { file, .. } => {
                let len = range.len() as u64;
                out.write_all(&len.to_le_bytes())?;
                spool::copy_range(file, out, range.start as u64, range.len())?;
                out.write_all(nar::padding(len))
            }
        }
    }
}

struct Tree {
    root: BTreeMap<Vec<u8>, Node>,
    entries: usize,
    content: usize,
    // Names and link targets, which stay in memory.
    held: usize,
    // Zeros that a sparse file has and the archive does not.
    holes: usize,
    // Keep regular-file bytes in one buffer (spilling to a temp file when
    // large) so dropping a tree releases its contents cleanly.
    data: Data,
    // The first top-level name's length until a second one charges it.
    top: Option<usize>,
    limits: TarballLimits,
    // Where to keep large contents and the NAR. Without it, contents go to the
    // system's directory for temporary files, and the NAR stays in memory.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    spool: Option<Spool>,
    // The newest entry, as libarchive reports it to Nix.
    last_modified: u64,
}

impl Tree {
    fn new(limits: TarballLimits) -> Self {
        Self::up_to(super::LargeSource::MAX_NAR, limits)
    }

    // `most` bounds the NAR besides `limits`.
    fn up_to(most: usize, limits: TarballLimits) -> Self {
        Self {
            // Counted separately if it becomes the result's root.
            root: BTreeMap::new(),
            entries: 0,
            content: 0,
            held: 0,
            holes: 0,
            data: Data::new(),
            top: None,
            limits: TarballLimits {
                nar_bytes: limits.nar_bytes.min(most),
                entries: limits.entries.min(nar::MAX_SOURCE_NODES),
            },
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            spool: None,
            last_modified: 0,
        }
    }

    // Strip a lone top-level directory. Return the NAR, the number of
    // top-level entries and the newest modification time.
    fn finish(self) -> io::Result<(Vec<u8>, usize, u64)> {
        let mut out = Limited {
            bytes: Vec::new(),
            max: self.limits.nar_bytes,
        };
        let (top_level, last_modified) = self.finish_to(&mut out)?;
        Ok((out.bytes, top_level, last_modified))
    }

    // Write the NAR to `out`, which checks its size.
    fn finish_to(self, out: &mut impl Write) -> io::Result<(usize, u64)> {
        let mut top = self.root;
        let top_level = top.len();
        let root = match top.pop_first() {
            Some((_, Node::Directory(root))) if top.is_empty() => root,
            first => {
                if let Some((name, node)) = first {
                    top.insert(name, node);
                }
                // The archive root is an additional node.
                if self.entries >= self.limits.entries {
                    return Err(too_large("source archive exceeds entry limit"));
                }
                top
            }
        };
        write_string(out, MAGIC)?;
        encode(out, &Node::Directory(root), &self.data)?;
        Ok((top_level, self.last_modified))
    }

    // Keep the lone top-level entry, as `name`.
    fn finish_renamed(self, name: &str) -> io::Result<Vec<u8>> {
        let mut top = self.root;
        let entry = match top.pop_first() {
            Some((_, entry)) if top.is_empty() => entry,
            Some(_) => return Err(invalid("archive has more than one top-level entry")),
            None => return Err(invalid("archive is empty")),
        };
        // The archive root is an additional node.
        if self.entries >= self.limits.entries {
            return Err(too_large("source archive exceeds entry limit"));
        }
        let root = BTreeMap::from([(name.as_bytes().to_vec(), entry)]);
        let mut out = Limited {
            bytes: Vec::new(),
            max: self.limits.nar_bytes,
        };
        write_string(&mut out, MAGIC)?;
        encode(&mut out, &Node::Directory(root), &self.data)?;
        Ok(out.bytes)
    }

    fn add<R: Read>(&mut self, mut entry: tar::Entry<'_, R>, ext: Extensions) -> io::Result<()> {
        let kind = entry.header().entry_type();
        // Raw iteration reads data by the header size. Reject a PAX size
        // that would describe a different layout.
        if let Some(size) = ext.pax(b"size")?
            && std::str::from_utf8(size).ok().and_then(|s| s.parse().ok()) != Some(entry.size())
        {
            return Err(invalid("unsupported source archive PAX size"));
        }
        // A PAX mtime can have a fraction. Nix keeps whole seconds.
        let mtime = match ext.pax(b"mtime")? {
            Some(value) => std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.split('.').next()?.parse::<i64>().ok())
                .ok_or_else(|| invalid("invalid source archive PAX mtime"))?
                .max(0) as u64,
            None => entry.header().mtime().unwrap_or(0),
        };
        self.last_modified = self.last_modified.max(mtime);
        let sparse = ext.sparse_size()?;
        let header_path = entry.header().path_bytes();
        let path = match sparse {
            // Every other path is a placeholder for programs that don't know the format.
            Some(_) => ext
                .pax(b"GNU.sparse.name")?
                .ok_or_else(|| invalid("a sparse file in the source archive has no name"))?,
            None => Extensions::name(&ext.path, ext.pax(b"path")?).unwrap_or(&header_path),
        }
        .to_vec();
        let header_link = entry.header().link_name_bytes();
        let link = Extensions::name(&ext.link, ext.pax(b"linkpath")?)
            .or(header_link.as_deref())
            .map(<[u8]>::to_vec);
        let parts = components(&path)?;
        // Old-style archives mark a directory with a trailing slash on a
        // regular-file type flag.
        let legacy_directory = kind == tar::EntryType::Regular && path.ends_with(b"/");
        if legacy_directory && entry.size() != 0 {
            return Err(invalid("source archive directory has contents"));
        }
        let regular = matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous);
        if sparse.is_some() && (legacy_directory || !regular) {
            return Err(invalid("unsupported sparse file in the source archive"));
        }
        let node = match kind {
            tar::EntryType::Directory => Node::Directory(BTreeMap::new()),
            _ if legacy_directory => Node::Directory(BTreeMap::new()),
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let executable = entry.header().mode()? & 0o100 != 0;
                let stored = entry.size();
                let size =
                    usize::try_from(sparse.unwrap_or(stored)).map_err(|_| content_limit())?;
                self.charge(size)?;
                let mut sparse_file;
                let mut file: &mut dyn Read = &mut entry;
                if let Some(size) = sparse {
                    self.holes = self
                        .holes
                        .saturating_add(size.saturating_sub(stored) as usize);
                    sparse_file = SparseFile::new(file, stored, size)?;
                    file = &mut sparse_file;
                }
                let contents = self.data.read_entry(
                    &mut file,
                    size,
                    self.limits.nar_bytes,
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    self.spool.as_ref(),
                )?;
                Node::Regular {
                    executable,
                    contents,
                }
            }
            tar::EntryType::Symlink => {
                let target = link.ok_or_else(|| invalid("missing source archive link target"))?;
                if target.is_empty() || target.len() > MAX_PATH || target.contains(&0) {
                    return Err(invalid("invalid source archive link target"));
                }
                self.charge(target.len())?;
                hold(&mut self.held, target.len())?;
                Node::Symlink(target)
            }
            tar::EntryType::Link => {
                let target = link.ok_or_else(|| invalid("missing source archive link target"))?;
                let target = components(&target)?;
                let Some(Node::Regular {
                    executable,
                    contents,
                }) = self.lookup(&target)
                else {
                    return Err(invalid("hard link outside the source archive"));
                };
                let (executable, contents) = (*executable, contents.clone());
                // Nix serializes every hard link as a full copy.
                self.charge(contents.len())?;
                Node::Regular {
                    executable,
                    contents,
                }
            }
            _ => return Err(invalid("unsupported source archive entry type")),
        };
        self.insert(&parts, node)
    }

    fn charge(&mut self, len: usize) -> io::Result<()> {
        self.content = self
            .content
            .checked_add(len)
            .filter(|total| *total <= self.limits.nar_bytes)
            .ok_or_else(content_limit)?;
        Ok(())
    }

    fn lookup(&self, parts: &[&[u8]]) -> Option<&Node> {
        let (name, parents) = parts.split_last()?;
        let mut dir = &self.root;
        for part in parents {
            match dir.get(*part)? {
                Node::Directory(children) => dir = children,
                _ => return None,
            }
        }
        dir.get(*name)
    }

    fn insert(&mut self, parts: &[&[u8]], node: Node) -> io::Result<()> {
        let Some((name, parents)) = parts.split_last() else {
            // The archive's own "./" entry.
            return match node {
                Node::Directory(_) => Ok(()),
                _ => Err(invalid("invalid source archive path")),
            };
        };
        // The top-level directory is stripped, so allow one extra level.
        if parts.len() > MAX_DEPTH + 1 {
            return Err(invalid("source archive exceeds depth limit"));
        }
        let limits = self.limits;
        let entries = &mut self.entries;
        let content = &mut self.content;
        let held = &mut self.held;
        let top = &mut self.top;
        // Each new node retains its name. Charge it with the contents. A lone
        // top-level directory is stripped with its name, so a top-level name
        // is only charged once a second top-level entry keeps the root.
        let mut count = |name: &[u8], depth: usize| {
            *entries += 1;
            if *entries > limits.entries {
                return Err(too_large("source archive exceeds entry limit"));
            }
            let charge = match (depth, *top) {
                (0, None) => {
                    *top = Some(name.len());
                    0
                }
                (0, Some(first)) => {
                    *top = Some(0);
                    first + name.len()
                }
                _ => name.len(),
            };
            hold(held, name.len())?;
            *content = content
                .checked_add(charge)
                .filter(|total| *total <= limits.nar_bytes)
                .ok_or_else(content_limit)?;
            Ok(())
        };
        let mut dir = &mut self.root;
        for (depth, part) in parents.iter().enumerate() {
            let child = match dir.entry(part.to_vec()) {
                Slot::Vacant(slot) => {
                    count(part, depth)?;
                    slot.insert(Node::Directory(BTreeMap::new()))
                }
                Slot::Occupied(slot) => slot.into_mut(),
            };
            match child {
                Node::Directory(children) => dir = children,
                _ => return Err(invalid("source archive path below a non-directory")),
            }
        }
        match dir.entry(name.to_vec()) {
            Slot::Vacant(slot) => {
                count(name, parents.len())?;
                slot.insert(node);
                Ok(())
            }
            Slot::Occupied(slot) => match (slot.get(), node) {
                (Node::Directory(_), Node::Directory(_)) => Ok(()),
                _ => Err(invalid("duplicate source archive entry")),
            },
        }
    }
}

// Count bytes that stay in memory even if the contents and the NAR do not.
fn hold(held: &mut usize, len: usize) -> io::Result<()> {
    *held = held
        .checked_add(len)
        .filter(|total| *total <= super::LargeSource::MAX_NAR)
        .ok_or_else(content_limit)?;
    Ok(())
}

// Split a raw archive path. Leading "./" and repeated or trailing slashes are
// inert. Absolute paths and parent references are rejected.
fn components(path: &[u8]) -> io::Result<Vec<&[u8]>> {
    if path.first() == Some(&b'/') || path.len() > MAX_PATH {
        return Err(invalid("invalid source archive path"));
    }
    let mut parts = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return Err(invalid("source archive path traversal")),
            _ if part.len() > 255 || part.contains(&0) => {
                return Err(invalid("invalid source archive path"));
            }
            _ => parts.push(part),
        }
    }
    Ok(parts)
}

fn encode(out: &mut impl Write, node: &Node, data: &Data) -> io::Result<()> {
    write_string(out, b"(")?;
    write_string(out, b"type")?;
    match node {
        Node::Directory(children) => {
            write_string(out, b"directory")?;
            for (name, child) in children {
                write_string(out, b"entry")?;
                write_string(out, b"(")?;
                write_string(out, b"name")?;
                write_string(out, name)?;
                write_string(out, b"node")?;
                encode(out, child, data)?;
                write_string(out, b")")?;
            }
        }
        Node::Regular {
            executable,
            contents,
        } => {
            write_string(out, b"regular")?;
            if *executable {
                write_string(out, b"executable")?;
                write_string(out, b"")?;
            }
            write_string(out, b"contents")?;
            data.write_nar_string(out, contents.clone())?;
        }
        Node::Symlink(target) => {
            write_string(out, b"symlink")?;
            write_string(out, b"target")?;
            write_string(out, target)?;
        }
    }
    write_string(out, b")")
}

#[cfg(test)]
mod tests;
