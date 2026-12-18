//! Verify the complete source NAR before selecting a flake subdirectory.
//! A match authenticates bytes relative to a caller-trusted pin, not the
//! lock or repository itself. Archive verification never reads the host filesystem.
//! Local snapshots read only the selected source tree.
//!
//! ```
//! use mise_pkg_store::source::VerifiedSource;
//!
//! fn flake<'a>(nar: &'a [u8], pin: &str) -> std::io::Result<&'a [u8]> {
//!     VerifiedSource::verify(nar, pin)?.file("lib/flake.nix")
//! }
//! ```

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod directory;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use directory::{nar_from_directory, nar_from_directory_with_empty_dirs};
mod large;
mod tarball;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use large::SourceSnapshot;
pub use large::{LargeSource, PinnedArchive, ReadNarError, SourceIndex};
pub use tarball::{
    TarballLimits, TarballNar, nar_from_files, nar_from_tarball, nar_from_unpinned_tarball,
};

use crate::nar::{self, Root, Sink, invalid};
use base64::prelude::*;
use sha2::{Digest, Sha256};
use std::io;

const MAX_NAR: usize = 64 << 20;
const MAX_PATH: usize = 4096;
const MAX_PATH_BYTES: usize = 8 << 20;

struct Limited {
    bytes: Vec<u8>,
    max: usize,
}

impl io::Write for Limited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > self.max {
            return Err(invalid("source NAR exceeds size limit"));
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
#[derive(Debug, PartialEq, Eq)]
pub enum Entry<'a> {
    Directory,
    Regular {
        contents: &'a [u8],
        executable: bool,
    },
    Symlink {
        target: Box<[u8]>,
    },
}

struct Indexed<'a> {
    entry: Entry<'a>,
    // All bytes needed after the standalone NAR header.
    node: &'a [u8],
}

// Build by appending in decoder order so end_child can complete a node
// by position. After decoding, sort by raw path for lookups and ranges.
type Node<'a> = (Box<[u8]>, Indexed<'a>);

/// Read-only index over a verified directory archive. Regular file contents
/// borrow the input and retain their original bytes, including NULs.
pub struct VerifiedSource<'a> {
    nar_hash: String,
    digest: [u8; 32],
    nar_size: usize,
    entries: Vec<Node<'a>>,
}

impl<'a> VerifiedSource<'a> {
    /// Check a caller-pinned SHA-256 SRI string (the lock's `narHash`) against
    /// the entire uncompressed NAR. Reject noncanonical archives, including
    /// duplicate entries, unordered names, nonzero padding and trailing data.
    ///
    /// Limits are 64 MiB of NAR bytes, 100,000 nodes, 64 directory levels,
    /// 255 bytes per name, 4096 bytes per relative path or link target, and
    /// 8 MiB total indexed path bytes. Bound incoming transfers independently.
    pub fn verify(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        // Preserve the original bound. Targets are already part of the NAR.
        Self::verify_bounded(nar, nar_hash, MAX_NAR, nar.len())
    }

    /// Verify a NAR containing exactly one non-executable regular file.
    /// Read its contents with `file("")`.
    pub fn verify_file(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        let digest = Self::check_digest(nar, nar_hash, MAX_NAR)?;
        Self::index(nar, digest, 0, RootPolicy::File)
    }

    fn verify_bounded(
        nar: &'a [u8],
        nar_hash: &str,
        max_nar: usize,
        link_bytes: usize,
    ) -> io::Result<Self> {
        let digest = Self::check_digest(nar, nar_hash, max_nar)?;
        Self::index(nar, digest, link_bytes, RootPolicy::Directory)
    }

    fn check_digest(nar: &[u8], nar_hash: &str, max_nar: usize) -> io::Result<[u8; 32]> {
        if nar.len() > max_nar {
            return Err(invalid("source NAR exceeds size limit"));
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
    ) -> io::Result<Self> {
        let mut index = Scan::<true>::decode(nar, link_bytes, policy)?;
        // Archive order is depth first. The sibling foo-x sorts between
        // foo and foo/file, for example. The decoder rejects duplicates.
        index.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        // Decoder child callbacks exclude the root. Its canonical node is
        // the entire verified payload after the NAR header.
        let header = 8 + nar::MAGIC.len() + nar::padding(nar::MAGIC.len() as u64).len();
        index.entries[0].1.node = &nar[header..];
        Ok(Self {
            nar_hash: format!("sha256-{}", BASE64_STANDARD.encode(digest)),
            digest,
            nar_size: nar.len(),
            entries: index.entries,
        })
    }

    /// Canonical SHA-256 SRI of the entire verified, uncompressed archive.
    pub fn nar_hash(&self) -> &str {
        &self.nar_hash
    }

    /// Uncompressed bytes charged to a caller's aggregate archive budget.
    pub fn nar_size(&self) -> usize {
        self.nar_size
    }

    fn get(&self, path: &[u8]) -> Option<&Indexed<'a>> {
        self.entries
            .binary_search_by(|(key, _)| key.as_ref().cmp(path))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    fn entries_from(&self, path: &[u8]) -> std::slice::Iter<'_, Node<'a>> {
        let start = self.entries.partition_point(|(key, _)| key.as_ref() < path);
        self.entries[start..].iter()
    }

    /// Look up a regular file by its exact slash-separated relative path.
    /// Reject aliases, traversal, directories and links (including ancestors).
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        if !path.is_empty() || !matches!(self.entries[0].1.entry, Entry::Regular { .. }) {
            validate_path(path)?;
        }
        for (i, _) in path.match_indices('/') {
            match self.get(&path.as_bytes()[..i]).map(|v| &v.entry) {
                Some(Entry::Directory) => {}
                Some(_) => return Err(invalid("expected a source directory")),
                None => return Err(io::ErrorKind::NotFound.into()),
            }
        }
        match self.get(path.as_bytes()).map(|v| &v.entry) {
            Some(Entry::Regular { contents, .. }) => Ok(contents),
            Some(_) => Err(invalid("expected a regular source file")),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    /// Iterate over all entries in byte order, including the root at `b""`.
    /// These are raw archive names and must not be joined to a host path.
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], &Entry<'a>)> {
        self.entries
            .iter()
            .map(|(path, entry)| (path.as_ref(), &entry.entry))
    }
}

/// The SHA-256 SRI of an uncompressed NAR, as a lock's `narHash` records
/// it. This only hashes bytes. Verify the archive before trusting it.
pub fn nar_hash(nar: &[u8]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(nar)))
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

        fn symlink(&mut self, _: &[u8], target: Vec<u8>, depth: usize) -> io::Result<()> {
            nar::check_link(&target, depth)
        }
    }

    nar::decode(nar, |_| Ok(LocalLinks)).map(drop)
}

// The same decoder and budgets validate both passes. When checking a
// download, count the entries without allocating an index that would be
// immediately discarded. Only evaluation needs the borrowed tree.
struct Scan<'a, const INDEX: bool> {
    file_only: bool,
    count: usize,
    // The start slice and entry slot of each open node, bounded by decoder depth.
    starts: Vec<(&'a [u8], usize)>,
    entries: Vec<Node<'a>>,
    remaining: usize,
    link_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootPolicy {
    File,
    Directory,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Output,
}

impl<'a, const INDEX: bool> Scan<'a, INDEX> {
    fn decode(nar: &'a [u8], link_bytes: usize, policy: RootPolicy) -> io::Result<Self> {
        nar::decode(nar, |root| match root {
            Root::Directory if policy == RootPolicy::File => {
                Err(invalid("expected a regular file NAR"))
            }
            Root::File if matches!(policy, RootPolicy::Directory) => {
                Err(invalid("expected a source directory"))
            }
            Root::Directory | Root::File => Ok(Self {
                file_only: policy == RootPolicy::File,
                count: 0,
                entries: Vec::new(),
                remaining: MAX_PATH_BYTES,
                starts: Vec::new(),
                link_bytes,
            }),
        })
    }

    fn insert(&mut self, path: &[u8], entry: Entry<'a>) -> io::Result<()> {
        if path.len() > MAX_PATH || path.len() > self.remaining {
            return Err(invalid("source NAR paths exceed limits"));
        }
        self.remaining -= path.len();
        self.count += 1;
        if INDEX {
            self.entries
                .push((path.into(), Indexed { entry, node: &[] }));
        }
        Ok(())
    }
}

impl<'a, const INDEX: bool> Sink<&'a [u8]> for Scan<'a, INDEX> {
    fn begin_child(&mut self, input: &&'a [u8]) {
        if INDEX {
            self.starts.push((input, self.entries.len()));
        }
    }

    fn end_child(&mut self, path: &[u8], input: &&'a [u8]) {
        if !INDEX {
            return;
        }
        let (start, index) = self.starts.pop().expect("balanced NAR node callbacks");
        let (key, indexed) = &mut self.entries[index];
        debug_assert_eq!(key.as_ref(), path);
        indexed.node = &start[..start.len() - input.len()];
    }

    fn directory(&mut self, path: &[u8]) -> io::Result<()> {
        self.insert(path, Entry::Directory)
    }

    fn file(
        &mut self,
        path: &[u8],
        executable: bool,
        input: &mut &'a [u8],
        len: u64,
    ) -> io::Result<()> {
        if self.file_only && executable {
            return Err(invalid("expected a non-executable regular file"));
        }
        let (contents, rest) = usize::try_from(len)
            .ok()
            .and_then(|len| input.split_at_checked(len))
            .ok_or_else(|| invalid("truncated NAR file"))?;
        *input = rest;
        self.insert(
            path,
            Entry::Regular {
                contents,
                executable,
            },
        )
    }

    fn symlink(&mut self, path: &[u8], target: Vec<u8>, _depth: usize) -> io::Result<()> {
        self.link_bytes = self
            .link_bytes
            .checked_sub(target.len())
            .ok_or_else(|| invalid("source NAR link targets exceed limit"))?;
        self.insert(
            path,
            Entry::Symlink {
                target: target.into(),
            },
        )
    }
}
