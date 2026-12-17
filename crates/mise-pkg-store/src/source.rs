//! Verify the complete source NAR before selecting a flake subdirectory.
//! A match authenticates bytes relative to a caller-trusted pin, not the
//! lock or repository itself. No filesystem lookup or extraction occurs.
//!
//! ```
//! use mise_pkg_store::source::VerifiedSource;
//!
//! fn flake<'a>(nar: &'a [u8], pin: &str) -> std::io::Result<&'a [u8]> {
//!     VerifiedSource::verify(nar, pin)?.file("lib/flake.nix")
//! }
//! ```

mod large;
pub use large::LargeSource;

use crate::nar::{self, Root, Sink, invalid};
use base64::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;

const MAX_NAR: usize = 64 << 20;
const MAX_PATH: usize = 4096;
const MAX_PATH_BYTES: usize = 8 << 20;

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

/// Read-only index over a verified directory archive. Regular file contents
/// borrow the input and retain their original bytes, including NULs.
pub struct VerifiedSource<'a> {
    nar_hash: String,
    digest: [u8; 32],
    nar_size: usize,
    entries: BTreeMap<Box<[u8]>, Entry<'a>>,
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

    fn verify_bounded(
        nar: &'a [u8],
        nar_hash: &str,
        max_nar: usize,
        link_bytes: usize,
    ) -> io::Result<Self> {
        if nar.len() > max_nar {
            return Err(invalid("source NAR exceeds size limit"));
        }
        let digest = Sha256::digest(nar);
        let actual = BASE64_STANDARD.encode(digest);
        if nar_hash.strip_prefix("sha256-") != Some(&actual) {
            return Err(invalid("source NAR SHA-256 mismatch"));
        }
        let index = nar::decode(nar, |root| match root {
            Root::Directory => Ok(Index {
                entries: BTreeMap::new(),
                remaining: MAX_PATH_BYTES,
                link_bytes,
            }),
            Root::File => Err(invalid("expected a source directory")),
        })?;
        Ok(Self {
            nar_hash: format!("sha256-{actual}"),
            digest: digest.into(),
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

    /// Look up a regular file by its exact slash-separated relative path.
    /// Reject aliases, traversal, directories and links (including ancestors).
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        validate_path(path)?;
        for (i, _) in path.match_indices('/') {
            match self.entries.get(&path.as_bytes()[..i]) {
                Some(Entry::Directory) => {}
                Some(_) => return Err(invalid("expected a source directory")),
                None => return Err(io::ErrorKind::NotFound.into()),
            }
        }
        match self.entries.get(path.as_bytes()) {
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
            .map(|(path, entry)| (path.as_ref(), entry))
    }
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

struct Index<'a> {
    entries: BTreeMap<Box<[u8]>, Entry<'a>>,
    remaining: usize,
    link_bytes: usize,
}

impl<'a> Index<'a> {
    fn insert(&mut self, path: &[u8], entry: Entry<'a>) -> io::Result<()> {
        if path.len() > MAX_PATH || path.len() > self.remaining {
            return Err(invalid("source NAR paths exceed limits"));
        }
        self.remaining -= path.len();
        self.entries.insert(path.into(), entry);
        Ok(())
    }
}

impl<'a> Sink<&'a [u8]> for Index<'a> {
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
