//! Authenticate a complete directory NAR without retaining unselected bodies.
use super::{Kind, LargeSource, MAX_LINK_BYTES, ReadNarError, resolve_path};
use crate::nar::{self, Root, Sink, invalid, too_large};
use crate::source::{
    LimitExceeded, MAX_PATH, MAX_PATH_BYTES, TarballLimits, VerifiedSource, validate_path,
};
use sha2::{Digest, Sha256};
use std::io::{self, BufReader, Read};

enum Metadata {
    Directory,
    File(usize),
    Link(Box<[u8]>),
}

/// Verified metadata for a directory NAR. Construct with [TarballLimits::inspect_nar].
/// This index cannot serve as an archive for evaluation or installation.
pub struct SourceIndex {
    nodes: Vec<(Box<[u8]>, Metadata)>,
    bytes: usize,
    pin: String,
    file: Option<Vec<u8>>,
}

impl SourceIndex {
    /// SHA-256 SRI of the complete uncompressed NAR.
    pub fn nar_hash(&self) -> &str {
        &self.pin
    }

    /// Bytes to charge to the caller's aggregate NAR budget.
    pub fn nar_size(&self) -> usize {
        self.bytes
    }

    /// Number of nodes, including the root.
    pub fn entries(&self) -> usize {
        self.nodes.len()
    }

    /// The requested regular file, if present. This never follows links.
    pub fn into_file(self) -> Option<Vec<u8>> {
        self.file
    }

    fn get(&self, name: &str) -> io::Result<&Metadata> {
        let pos = self
            .nodes
            .binary_search_by(|(p, _)| p.as_ref().cmp(name.as_bytes()))
            .map_err(|_| io::ErrorKind::NotFound)?;
        Ok(&self.nodes[pos].1)
    }

    fn resolve(&self, path: &str) -> io::Result<String> {
        resolve_path(
            path,
            true,
            |_| Ok(()),
            |p| {
                Ok(match self.get(p)? {
                    Metadata::Directory => Kind::Directory,
                    Metadata::File(_) => Kind::File,
                    Metadata::Link(target) => Kind::Link(target),
                })
            },
        )
    }

    /// Canonical path and length after resolving links inside the archive.
    pub fn file_info(&self, path: &str) -> io::Result<(String, usize)> {
        let name = self.resolve(path)?;
        match self.get(&name)? {
            Metadata::File(len) => Ok((name, *len)),
            _ => Err(invalid("expected a regular source file")),
        }
    }

    /// Whether this exact raw path names a directory, without following links.
    pub fn is_directory(&self, path: &str) -> bool {
        matches!(self.get(path), Ok(Metadata::Directory))
    }

    /// Count immediate children, including links, after resolving the directory.
    pub fn directory_len(&self, path: &str) -> io::Result<usize> {
        let name = self.resolve(path)?;
        if !matches!(self.get(&name)?, Metadata::Directory) {
            return Err(invalid("expected a source directory"));
        }
        let mut prefix = name.into_bytes();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        let start = self
            .nodes
            .partition_point(|(p, _)| p.as_ref() < prefix.as_slice());
        Ok(self.nodes[start..]
            .iter()
            .map_while(|(path, _)| path.strip_prefix(prefix.as_slice()))
            .filter(|name| !name.is_empty() && !name.contains(&b'/'))
            .count())
    }
}

impl TarballLimits {
    /// Verify a canonical directory NAR and index its metadata in one pass.
    /// Supply an independently authenticated SHA-256 SRI. The limits and link
    /// policy of [LargeSource] apply, along with these byte and entry budgets.
    /// At most one extra byte is read to detect overflow. An archive over the
    /// entry budget is still read to its end and must match the pin.
    ///
    /// Optionally retain one exact relative regular file up to the given size.
    /// No component may be a symlink. A missing file yields no contents. An
    /// invalid or oversized selection fails. No callback observes unverified data.
    pub fn inspect_nar(
        self,
        reader: impl Read,
        pin: &str,
        select: Option<(&str, usize)>,
    ) -> Result<SourceIndex, ReadNarError> {
        if let Some((path, _)) = select {
            validate_path(path).map_err(ReadNarError::Invalid)?;
        }
        let max = self.nar_bytes.min(LargeSource::MAX_NAR);
        let mut stream = HashReader {
            inner: reader.take(max as u64 + 1),
            hash: Sha256::new(),
            failed: false,
            cut_off: false,
        };
        let decoded = nar::decode(
            BufReader::with_capacity(64 << 10, &mut stream),
            self.max_nodes(),
            |root| {
                if !matches!(root, Root::Directory) {
                    return Err(invalid("expected a source directory"));
                }
                Ok(Scan {
                    nodes: Vec::new(),
                    select,
                    file: None,
                    entries: self.entries,
                    paths: MAX_PATH_BYTES,
                    links: MAX_LINK_BYTES,
                })
            },
        );
        // Report too many entries only for the pinned archive.
        let decoded = match decoded {
            Err(limit) if LimitExceeded::is_in(&limit) && !stream.failed => {
                io::copy(&mut stream, &mut io::sink()).map(|_| Err(limit))
            }
            decoded => decoded.map(Ok),
        };
        let oversized = || ReadNarError::Invalid(too_large("source NAR exceeds size limit"));
        let index = match decoded {
            Ok(index) => index,
            Err(err) if stream.failed => return Err(ReadNarError::Read(err)),
            // The missing bytes are the ones past the limit.
            Err(_) if stream.cut_off => return Err(oversized()),
            Err(err) => return Err(ReadNarError::Invalid(err)),
        };
        let bytes = max + 1 - stream.inner.limit() as usize;
        if bytes > max {
            return Err(oversized());
        }
        VerifiedSource::check_pin(stream.hash.finalize().into(), pin)
            .map_err(ReadNarError::Invalid)?;
        let mut index = index.map_err(ReadNarError::Invalid)?;
        index.nodes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let result = SourceIndex {
            nodes: index.nodes,
            pin: pin.to_owned(),
            bytes,
            file: index.file,
        };
        if let Some((path, _)) = select {
            for (i, _) in path.match_indices('/') {
                match result.get(&path[..i]) {
                    Ok(Metadata::Directory) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    _ => {
                        return Err(ReadNarError::Invalid(invalid(
                            "expected an exact source directory",
                        )));
                    }
                }
            }
        }
        Ok(result)
    }
}

struct HashReader<R> {
    inner: io::Take<R>,
    hash: Sha256,
    // The decoder also reports invalid data as io::Error. Distinguish
    // an error from the reader even when the kinds are identical.
    failed: bool,
    // The decoder used every byte up to the limit and asked for more.
    // Malformed data in the bytes it did get is found before that.
    cut_off: bool,
}
impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = loop {
            match self.inner.read(buf) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    self.failed = true;
                    return Err(err);
                }
                Ok(n) => break n,
            }
        };
        self.cut_off |= n == 0 && !buf.is_empty() && self.inner.limit() == 0;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

struct Scan<'a> {
    nodes: Vec<(Box<[u8]>, Metadata)>,
    entries: usize,
    paths: usize,
    links: usize,
    select: Option<(&'a str, usize)>,
    file: Option<Vec<u8>>,
}

impl Scan<'_> {
    fn insert(&mut self, path: &[u8], kind: Metadata) -> io::Result<()> {
        if path.len() > MAX_PATH || path.len() > self.paths {
            return Err(invalid("source NAR paths exceed limits"));
        }
        if self.nodes.len() >= self.entries {
            return Err(too_large("source archive exceeds entry limit"));
        }
        if !matches!(kind, Metadata::File(_))
            && self.select.is_some_and(|(name, _)| name.as_bytes() == path)
        {
            return Err(invalid("expected a regular source file"));
        }
        self.paths -= path.len();
        self.nodes.push((path.into(), kind));
        Ok(())
    }
}

impl<R: Read> Sink<R> for Scan<'_> {
    fn directory(&mut self, path: &[u8]) -> io::Result<()> {
        self.insert(path, Metadata::Directory)
    }
    fn symlink(&mut self, path: &[u8], target: Vec<u8>, _: usize, _: &R) -> io::Result<()> {
        self.links = self
            .links
            .checked_sub(target.len())
            .ok_or_else(|| invalid("source NAR link targets exceed limit"))?;
        self.insert(path, Metadata::Link(target.into()))
    }
    fn file(&mut self, path: &[u8], _: bool, input: &mut R, len: u64) -> io::Result<()> {
        // The reader stops at the size limit, whatever length this claims.
        self.insert(path, Metadata::File(len as usize))?;
        if let Some((name, limit)) = self.select
            && name.as_bytes() == path
        {
            if len > limit as u64 {
                return Err(invalid("selected source file exceeds limit"));
            }
            let mut file = Vec::new();
            input.take(len).read_to_end(&mut file)?;
            if file.len() as u64 != len {
                return Err(invalid("truncated source file"));
            }
            self.file = Some(file);
        } else if io::copy(&mut input.take(len), &mut io::sink())? != len {
            return Err(invalid("truncated source file"));
        }
        Ok(())
    }
}
