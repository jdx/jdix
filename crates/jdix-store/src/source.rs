//! Verify the complete source NAR before selecting a flake subdirectory.
//! A match authenticates bytes relative to a caller-trusted pin, not the
//! lock or repository itself. Archive verification never reads the host filesystem.
//! Local snapshots read only the selected source tree. [ClosureFiles] reads
//! installed objects and checks each one against its NAR hash.
//!
//! ```
//! use jdix_store::source::VerifiedSource;
//!
//! fn flake<'a>(nar: &'a [u8], pin: &str) -> std::io::Result<&'a [u8]> {
//!     VerifiedSource::verify(nar, pin)?.file("lib/flake.nix")
//! }
//! ```

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod directory;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use directory::{directory_nar_hash, nar_from_directory, nar_from_directory_with_empty_dirs};
mod closure;
mod contents;
mod large;
mod limit;
mod tarball;
pub use closure::{
    ClosureEntry, ClosureFiles, ClosureLocation, ClosureObject, ClosureSize, ClosureVisit,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use contents::ContentsReader;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use large::Recorder;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use large::SourceSnapshot;
pub use large::{LargeSource, PinnedArchive, ReadNarError, SourceIndex, SourceReads, SourceTrace};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use limit::holds;
pub use limit::{LimitExceeded, SourceChanged};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tarball::{Download, Spool, SpoolError, UnpackedDownload};
pub use tarball::{
    Fetchzip, TarballLimits, TarballNar, TarballWork, nar_from_files, nar_from_tarball,
    nar_from_unpinned_tarball, nar_from_zip,
};

use crate::derivation::FixedHash;
use crate::nar::{self, Root, Sink, invalid, too_large};
use base64::prelude::*;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io;

const MAX_NAR: usize = 64 << 20;
const MAX_PATH: usize = 4096;
const MAX_PATH_BYTES: usize = 32 << 20;

struct Limited {
    bytes: Vec<u8>,
    max: usize,
}

impl io::Write for Limited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > self.max {
            return Err(too_large("source NAR exceeds size limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A node in the original tree. Names, link targets and contents can be
/// non-UTF-8. Never use a link target as a host path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Entry<'a> {
    Directory,
    Regular {
        contents: Contents<'a>,
        executable: bool,
    },
    Symlink {
        target: &'a [u8],
    },
}

/// The body of a regular file in a verified archive. Its length comes from
/// the index. An archive read from a reopenable cache file loads each body
/// on first use, checks it, and keeps it for the archive's lifetime.
#[derive(Clone, Copy)]
pub struct Contents<'a>(Body<'a>);

#[derive(Clone, Copy)]
enum Body<'a> {
    // A caller's buffer, of any length.
    Bytes(&'a [u8]),
    // A range of an indexed archive, which is at most LargeSource::MAX_FILE_NAR.
    Indexed {
        backing: Backing<'a>,
        offset: u32,
        len: u32,
        slot: u32,
    },
}

impl<'a> Contents<'a> {
    /// Length in bytes. This never reads the body.
    pub fn len(&self) -> usize {
        match self.0 {
            Body::Bytes(bytes) => bytes.len(),
            Body::Indexed { len, .. } => len as usize,
        }
    }

    /// Whether the file is empty. This never reads the body.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The exact verified bytes, including NULs. A body read from a cache
    /// file is checked against digests taken while the whole archive was
    /// authenticated. A file changed since then fails rather than returning
    /// other bytes, and so does a read failure.
    pub fn bytes(&self) -> io::Result<&'a [u8]> {
        match self.0 {
            Body::Bytes(bytes) => Ok(bytes),
            Body::Indexed {
                backing,
                offset,
                len,
                slot,
            } => backing.contents(offset, len, slot),
        }
    }
}

/// Contents held in a caller's buffer, for example to compare entries.
impl<'a> From<&'a [u8]> for Contents<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self(Body::Bytes(bytes))
    }
}

/// Equal when both bodies load and their bytes match. A body that fails
/// to load equals nothing, itself included.
impl PartialEq for Contents<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && matches!((self.bytes(), other.bytes()), (Ok(a), Ok(b)) if a == b)
    }
}

impl std::fmt::Debug for Contents<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contents")
            .field("len", &self.len())
            .finish()
    }
}

// Byte ranges of one node in its backing archive. Every indexed archive
// is at most LargeSource::MAX_FILE_NAR bytes, so 32-bit offsets suffice.
#[derive(Clone, Copy, Debug)]
struct Raw {
    // All bytes needed after the standalone NAR header. Only a directory
    // of a filtered view has none.
    start: u32,
    len: u32,
    kind: RawKind,
}

#[derive(Clone, Copy, Debug)]
enum RawKind {
    Directory,
    Regular {
        executable: bool,
        offset: u32,
        len: u32,
        // Decoder order among regular files, for a memoized body.
        slot: u32,
    },
    // A range of the backing's link storage.
    Symlink {
        offset: u32,
        len: u32,
    },
}

impl Raw {
    fn entry<'a>(&self, backing: Backing<'a>) -> Entry<'a> {
        match self.kind {
            RawKind::Directory => Entry::Directory,
            RawKind::Regular {
                executable,
                offset,
                len,
                slot,
            } => Entry::Regular {
                contents: Contents(Body::Indexed {
                    backing,
                    offset,
                    len,
                    slot,
                }),
                executable,
            },
            RawKind::Symlink { offset, len } => Entry::Symlink {
                target: backing.link(offset, len),
            },
        }
    }
}

// Build by appending in decoder order so end_child can complete a node
// by position. After decoding, sort by raw path for lookups and ranges.
type Node = (Box<[u8]>, Raw);

// Where the verified bytes behind an index live. A slice holds the whole
// archive, including link targets. A cache file is read on demand and
// keeps its link targets in memory.
#[derive(Clone, Copy)]
enum Backing<'a> {
    Slice(&'a [u8]),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File(&'a large::FileNar),
}

impl<'a> Backing<'a> {
    fn link(self, offset: u32, len: u32) -> &'a [u8] {
        let range = offset as usize..offset as usize + len as usize;
        match self {
            Self::Slice(nar) => &nar[range],
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => file.link(range),
        }
    }

    fn contents(self, offset: u32, len: u32, slot: u32) -> io::Result<&'a [u8]> {
        match self {
            Self::Slice(nar) => {
                let _ = slot;
                Ok(&nar[offset as usize..offset as usize + len as usize])
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => file.contents(offset, len, slot),
        }
    }

    // The SHA-256 of a node as a standalone NAR.
    fn node_digest(self, start: u32, len: u32) -> io::Result<[u8; 32]> {
        let mut prefix = Vec::with_capacity(HEADER as usize);
        nar::write_string(&mut prefix, nar::MAGIC)?;
        match self {
            Self::Slice(nar) => {
                let node = &nar[start as usize..start as usize + len as usize];
                Ok(Sha256::new_with_prefix(&prefix)
                    .chain_update(node)
                    .finalize()
                    .into())
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => file.node_digest(&prefix, start, len),
        }
    }

    // Pass the verified bytes of a range to `f` in order, in one or more pieces.
    fn each(
        self,
        offset: u32,
        len: u32,
        mut f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        match self {
            Self::Slice(nar) => f(&nar[offset as usize..offset as usize + len as usize]),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => file.each(offset, len, f),
        }
    }
}

// Reads for a walk that visits nodes in archive order, such as a filtered
// copy. A file backing reads ahead, but never past `limit`.
struct Window<'a> {
    backing: Backing<'a>,
    // Only a cache file reads ahead.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    limit: u32,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ahead: large::Ahead,
}

impl<'a> Window<'a> {
    fn new(backing: Backing<'a>, limit: u32) -> Self {
        Self {
            backing,
            limit,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ahead: large::Ahead::default(),
        }
    }

    fn each(
        &mut self,
        offset: u32,
        len: u32,
        f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        match self.backing {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Backing::File(file) => file.each_ahead(&mut self.ahead, offset, len, self.limit, f),
            backing => backing.each(offset, len, f),
        }
    }
}

/// Read-only index over a verified directory archive. Regular file contents
/// retain their original bytes, including NULs.
pub struct VerifiedSource<'a> {
    nar_hash: String,
    digest: [u8; 32],
    nar_size: usize,
    entries: Cow<'a, [Node]>,
    backing: Backing<'a>,
}

impl<'a> VerifiedSource<'a> {
    /// Check a caller-pinned SHA-256 SRI string (the lock's `narHash`) against
    /// the entire uncompressed NAR. Reject noncanonical archives, including
    /// duplicate entries, unordered names, nonzero padding and trailing data.
    ///
    /// Limits are 64 MiB of NAR bytes, 400,000 nodes, 64 directory levels,
    /// 255 bytes per name, 4096 bytes per relative path or link target, and
    /// 32 MiB total indexed path bytes. Bound incoming transfers independently.
    pub fn verify(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        // Preserve the original bound. Targets are already part of the NAR.
        Self::verify_bounded(nar, nar_hash, MAX_NAR, nar.len(), nar::MAX_NODES)
    }

    /// Verify a NAR containing exactly one non-executable regular file.
    /// Read its contents with `file("")`.
    pub fn verify_file(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        let digest = Self::check_digest(nar, nar_hash, MAX_NAR)?;
        Self::index(nar, digest, 0, RootPolicy::File, nar::MAX_NODES)
    }

    fn verify_bounded(
        nar: &'a [u8],
        nar_hash: &str,
        max_nar: usize,
        link_bytes: usize,
        max_nodes: usize,
    ) -> io::Result<Self> {
        let digest = Self::check_digest(nar, nar_hash, max_nar)?;
        Self::index(nar, digest, link_bytes, RootPolicy::Directory, max_nodes)
    }

    fn check_digest(nar: &[u8], nar_hash: &str, max_nar: usize) -> io::Result<[u8; 32]> {
        if nar.len() > max_nar {
            return Err(too_large("source NAR exceeds size limit"));
        }
        Self::check_pin(Sha256::digest(nar).into(), nar_hash)
    }

    fn check_pin(digest: [u8; 32], nar_hash: &str) -> io::Result<[u8; 32]> {
        let actual = BASE64_STANDARD.encode(digest);
        if nar_hash.strip_prefix("sha256-") != Some(&actual) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("source NAR SHA-256 mismatch: got sha256-{actual}"),
            ));
        }
        Ok(digest)
    }

    // Only after checking the size and computing the digest over these exact bytes.
    fn index(
        nar: &'a [u8],
        digest: [u8; 32],
        link_bytes: usize,
        policy: RootPolicy,
        max_nodes: usize,
    ) -> io::Result<Self> {
        let input = &mut io::Cursor::new(nar);
        let scan = Scan::decode(input, link_bytes, policy, false, max_nodes)?;
        Ok(Self::from_parts(
            digest,
            nar.len(),
            Cow::Owned(scan.entries),
            Backing::Slice(nar),
        ))
    }

    fn from_parts(
        digest: [u8; 32],
        nar_size: usize,
        entries: Cow<'a, [Node]>,
        backing: Backing<'a>,
    ) -> Self {
        Self {
            nar_hash: sri(&digest),
            digest,
            nar_size,
            entries,
            backing,
        }
    }

    /// Canonical SHA-256 SRI of the entire verified, uncompressed archive.
    pub fn nar_hash(&self) -> &str {
        &self.nar_hash
    }

    /// Uncompressed bytes charged to a caller's aggregate archive budget.
    pub fn nar_size(&self) -> usize {
        self.nar_size
    }

    fn get(&self, path: &[u8]) -> Option<&Raw> {
        self.entries
            .binary_search_by(|(key, _)| key.as_ref().cmp(path))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    fn entries_from(&self, path: &[u8]) -> std::slice::Iter<'_, Node> {
        let start = self.entries.partition_point(|(key, _)| key.as_ref() < path);
        self.entries[start..].iter()
    }

    /// Look up a regular file by its exact slash-separated relative path.
    /// Reject aliases, traversal, directories and links (including ancestors).
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        if !path.is_empty() || !matches!(self.entries[0].1.kind, RawKind::Regular { .. }) {
            validate_path(path)?;
        }
        for (i, _) in path.match_indices('/') {
            match self.get(&path.as_bytes()[..i]).map(|v| v.kind) {
                Some(RawKind::Directory) => {}
                Some(_) => return Err(invalid("expected a source directory")),
                None => return Err(io::ErrorKind::NotFound.into()),
            }
        }
        match self.get(path.as_bytes()).map(|v| v.entry(self.backing)) {
            Some(Entry::Regular { contents, .. }) => contents.bytes(),
            Some(_) => Err(invalid("expected a regular source file")),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    /// Iterate over all entries in byte order, including the root at `b""`.
    /// These are raw archive names and must not be joined to a host path.
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], Entry<'a>)> {
        let backing = self.backing;
        self.entries
            .iter()
            .map(move |(path, raw)| (path.as_ref(), raw.entry(backing)))
    }
}

/// The SHA-256 SRI of an uncompressed NAR, as a lock's `narHash` records
/// it. This only hashes bytes. Verify the archive before trusting it.
pub fn nar_hash(nar: &[u8]) -> String {
    sri(&Sha256::digest(nar).into())
}

/// The form of [nar_hash] for a `narHash` that a user or another program
/// wrote, or `None` if it has no SHA-256 digest. As in Nix, the padding and the
/// unused bits of the last digit do not matter. Compare hashes in this form.
pub fn canonical_nar_hash(hash: &str) -> Option<String> {
    if !hash.starts_with("sha256-") {
        return None;
    }
    let parsed = FixedHash::parse_output_hash(hash, None, Some("recursive")).ok()?;
    Some(parsed.sri())
}

fn sri(digest: &[u8; 32]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(digest))
}

fn validate_path(path: &str) -> io::Result<()> {
    if path.len() > MAX_PATH
        || path.contains(['\0', '\\', ':'])
        || path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.len() > 255)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid source path",
        ));
    }
    Ok(())
}

/// Check the confinement of every link in a standalone source NAR.
/// A link that stays inside the original archive can escape a copied
/// subtree. The caller still needs to authenticate the source identity.
pub fn check_local_links(nar: &[u8]) -> io::Result<()> {
    struct LocalLinks;

    impl Sink<&[u8]> for LocalLinks {
        fn directory(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn file(&mut self, _: &[u8], _: bool, input: &mut &[u8], len: u64) -> io::Result<()> {
            let len = usize::try_from(len).map_err(|_| invalid("oversized source file"))?;
            *input = input
                .get(len..)
                .ok_or_else(|| invalid("truncated source file"))?;
            Ok(())
        }

        fn symlink(
            &mut self,
            _: &[u8],
            target: Vec<u8>,
            depth: usize,
            _: &&[u8],
        ) -> io::Result<()> {
            nar::check_link(&target, depth)
        }
    }

    nar::decode(nar, nar::MAX_SOURCE_NODES, |_| Ok(LocalLinks)).map(drop)
}

// Input that knows the archive offset of its next byte. Each indexed
// archive is at most u32::MAX bytes, which callers check before decoding.
pub(crate) trait Positioned: io::Read {
    fn position(&self) -> u64;
    // Consume exactly len bytes without returning them.
    fn skip(&mut self, len: u64) -> io::Result<()>;
}

impl Positioned for io::Cursor<&[u8]> {
    fn position(&self) -> u64 {
        io::Cursor::position(self)
    }

    fn skip(&mut self, len: u64) -> io::Result<()> {
        let end = self
            .position()
            .checked_add(len)
            .filter(|&end| end <= self.get_ref().len() as u64)
            .ok_or_else(|| invalid("truncated NAR file"))?;
        self.set_position(end);
        Ok(())
    }
}

impl<R: Positioned> Positioned for &mut R {
    fn position(&self) -> u64 {
        (**self).position()
    }

    fn skip(&mut self, len: u64) -> io::Result<()> {
        (**self).skip(len)
    }
}

// Length of the standalone NAR header that precedes the root node.
const HEADER: u64 = 8 + MAGIC_LEN + (MAGIC_LEN.wrapping_neg() % 8);
const MAGIC_LEN: u64 = nar::MAGIC.len() as u64;

// The same decoder and budgets index both in-memory archives and cache
// files read once from start to end. The index records byte ranges only.
struct Scan {
    file_only: bool,
    // The start offset and entry slot of each open node, bounded by decoder depth.
    starts: Vec<(u64, usize)>,
    entries: Vec<Node>,
    remaining: usize,
    link_bytes: usize,
    files: u32,
    // A backing that keeps no archive bytes copies link targets here.
    links: Option<Vec<u8>>,
    // Set after decoding: link target bytes charged against the budget.
    link_bytes_used: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootPolicy {
    File,
    Directory,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Output,
}

impl Scan {
    // Decode, sort and complete the root. `input` must start at the NAR
    // header and hold at most u32::MAX bytes.
    fn decode<R: Positioned>(
        input: &mut R,
        link_bytes: usize,
        policy: RootPolicy,
        copy_links: bool,
        max_nodes: usize,
    ) -> io::Result<Self> {
        let mut scan = nar::decode(&mut *input, max_nodes, |root| match root {
            Root::Directory | Root::Symlink if policy == RootPolicy::File => {
                Err(invalid("expected a regular file NAR"))
            }
            Root::File | Root::Symlink if matches!(policy, RootPolicy::Directory) => {
                Err(invalid("expected a source directory"))
            }
            Root::Symlink => Err(invalid("unsupported NAR root")),
            Root::Directory | Root::File => Ok(Self {
                file_only: policy == RootPolicy::File,
                entries: Vec::new(),
                remaining: MAX_PATH_BYTES,
                starts: Vec::new(),
                link_bytes,
                files: 0,
                links: copy_links.then(Vec::new),
                link_bytes_used: 0,
            }),
        })?;
        scan.link_bytes_used = link_bytes - scan.link_bytes;
        let end = u32::try_from(input.position())
            .map_err(|_| invalid("source NAR exceeds size limit"))?;
        // Archive order is depth first. The sibling foo-x sorts between
        // foo and foo/file, for example. The decoder rejects duplicates.
        scan.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        // Decoder child callbacks exclude the root. Its canonical node is
        // the entire verified payload after the NAR header.
        let root = &mut scan.entries[0].1;
        root.start = HEADER as u32;
        root.len = end - HEADER as u32;
        Ok(scan)
    }

    fn insert(&mut self, path: &[u8], kind: RawKind) -> io::Result<()> {
        if path.len() > MAX_PATH || path.len() > self.remaining {
            return Err(invalid("source NAR paths exceed limits"));
        }
        self.remaining -= path.len();
        self.entries.push((
            path.into(),
            Raw {
                start: 0,
                len: 0,
                kind,
            },
        ));
        Ok(())
    }
}

// Offsets of bytes already consumed from an input of at most u32::MAX bytes.
fn offset(position: u64) -> u32 {
    debug_assert!(position <= u32::MAX as u64);
    position as u32
}

impl<R: Positioned> Sink<R> for Scan {
    fn begin_child(&mut self, input: &R) {
        self.starts.push((input.position(), self.entries.len()));
    }

    fn end_child(&mut self, path: &[u8], input: &R) {
        let (start, index) = self.starts.pop().expect("balanced NAR node callbacks");
        let (key, raw) = &mut self.entries[index];
        debug_assert_eq!(key.as_ref(), path);
        raw.start = offset(start);
        raw.len = offset(input.position() - start);
    }

    fn directory(&mut self, path: &[u8]) -> io::Result<()> {
        self.insert(path, RawKind::Directory)
    }

    fn file(&mut self, path: &[u8], executable: bool, input: &mut R, len: u64) -> io::Result<()> {
        if self.file_only && executable {
            return Err(invalid("expected a non-executable regular file"));
        }
        let start = input.position();
        input.skip(len)?;
        let slot = self.files;
        self.files = slot
            .checked_add(1)
            .ok_or_else(|| invalid("NAR tree exceeds limits"))?;
        self.insert(
            path,
            RawKind::Regular {
                executable,
                offset: offset(start),
                len: offset(len),
                slot,
            },
        )
    }

    fn symlink(
        &mut self,
        path: &[u8],
        target: Vec<u8>,
        _depth: usize,
        input: &R,
    ) -> io::Result<()> {
        self.link_bytes = self
            .link_bytes
            .checked_sub(target.len())
            .ok_or_else(|| invalid("source NAR link targets exceed limit"))?;
        let len = offset(target.len() as u64);
        let start = match &mut self.links {
            Some(links) => {
                let start = links.len();
                links.extend_from_slice(&target);
                start as u64
            }
            // The decoder has just consumed the padded target string.
            None => input.position() - nar::padding(target.len() as u64).len() as u64 - len as u64,
        };
        self.insert(
            path,
            RawKind::Symlink {
                offset: offset(start),
                len,
            },
        )
    }
}
