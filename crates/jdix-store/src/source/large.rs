mod directory;
mod inspection;
mod trace;
pub use inspection::SourceIndex;
pub use trace::{SourceReads, SourceTrace};

use super::{
    Entry, HEADER, Limited, MAX_PATH, Node, Raw, RawKind, VerifiedSource, Window, invalid, io,
    too_large, validate_path,
};
use crate::nar;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Write;

pub(super) const MAX_LINK_BYTES: usize = 8 << 20;

/// Opt-in reader for large pinned source trees such as nixpkgs. The whole NAR
/// is verified and indexed up front. File bodies stay in the caller's buffer,
/// or in a cache file read on demand (see [PinnedArchive]).
/// Lookups never consult a host path or follow a link outside this archive.
///
/// This is a separate type so a large source cannot bypass the ordinary
/// [`VerifiedSource`] size and exact-path restrictions.
pub struct LargeSource<'a>(VerifiedSource<'a>, Option<&'a SourceTrace>);

mod pinned;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use pinned::{Ahead, FileNar, Recorder};
pub use pinned::{PinnedArchive, ReadNarError};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod snapshot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use snapshot::SourceSnapshot;

impl<'a> LargeSource<'a> {
    /// Maximum uncompressed NAR size. Bound the transfer before buffering it.
    #[cfg(target_pointer_width = "64")]
    pub const MAX_NAR: usize = 1 << 30;
    /// Maximum uncompressed NAR size. Bound the transfer before buffering it.
    #[cfg(not(target_pointer_width = "64"))]
    pub const MAX_NAR: usize = 512 << 20;
    /// Maximum uncompressed size of a NAR that stays in a file and is never in
    /// memory as a whole. Only the functions that name it accept more than
    /// [Self::MAX_NAR]: [`Download::unpack_large`] and
    /// [`TarballLimits::read_large_nar_file`].
    ///
    /// [`Download::unpack_large`]: super::Download::unpack_large
    /// [`TarballLimits::read_large_nar_file`]: super::TarballLimits::read_large_nar_file
    #[cfg(all(
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos")
    ))]
    pub const MAX_FILE_NAR: usize = 3 << 30;
    /// Maximum uncompressed size of a NAR that stays in a file. The same as
    /// [Self::MAX_NAR] here.
    #[cfg(not(all(
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos")
    )))]
    pub const MAX_FILE_NAR: usize = Self::MAX_NAR;

    /// Require a caller-trusted SHA-256 SRI of the entire canonical archive.
    /// It may have [`TarballLimits::MAX_ENTRIES`] nodes. The depth, name and
    /// indexed path limits of [`VerifiedSource::verify`] still apply. Copied link
    /// targets have a separate 8 MiB aggregate limit.
    ///
    /// [`TarballLimits::MAX_ENTRIES`]: super::TarballLimits::MAX_ENTRIES
    pub fn verify(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        Self::verify_with_entries(nar, nar_hash, super::TarballLimits::MAX_ENTRIES)
    }

    /// As [Self::verify], but stop at the first node after `entries`. The root is a
    /// node. More than [`TarballLimits::MAX_ENTRIES`] has no effect.
    ///
    /// [`TarballLimits::MAX_ENTRIES`]: super::TarballLimits::MAX_ENTRIES
    pub fn verify_with_entries(nar: &'a [u8], nar_hash: &str, entries: usize) -> io::Result<Self> {
        VerifiedSource::verify_bounded(
            nar,
            nar_hash,
            Self::MAX_NAR,
            MAX_LINK_BYTES,
            entries.min(super::TarballLimits::MAX_ENTRIES),
        )
        .map(Self::untraced)
    }

    /// Verify a NAR whose root is one non-executable regular file, as
    /// [`VerifiedSource::verify_file`] does. Read it with `file("")`.
    pub fn verify_file(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        VerifiedSource::verify_file(nar, nar_hash).map(Self::untraced)
    }

    pub(super) fn untraced(source: VerifiedSource<'a>) -> Self {
        Self(source, None)
    }

    /// Record every read through this index in `trace`, as described by
    /// [SourceTrace]. Reads through earlier or derived indices are not
    /// recorded.
    #[must_use]
    pub fn traced(self, trace: &'a SourceTrace) -> Self {
        Self(self.0, Some(trace))
    }

    /// Note that a reader exposed the identity of the whole archive, such as
    /// its store path or hash, to code that can depend on it. This does
    /// nothing for an untraced index.
    pub fn record_identity(&self) {
        if let Some(trace) = self.1 {
            trace.identity();
        }
    }

    /// Note that a reader exposed metadata supplied alongside this archive,
    /// such as a Git revision, that its bytes do not determine. This does
    /// nothing for an untraced index.
    pub fn record_metadata(&self) {
        if let Some(trace) = self.1 {
            trace.metadata();
        }
    }

    /// Note that a reader fails because this archive has no `path`, unlike a
    /// reader that only asked whether it exists. This does nothing for an
    /// untraced index.
    pub fn record_missing(&self, path: &str) {
        if let Some(trace) = self.1 {
            trace.miss(path);
        }
    }

    /// Whether reads through this index are recorded.
    pub fn is_traced(&self) -> bool {
        self.1.is_some()
    }

    fn trace(&self, record: impl FnOnce(&SourceTrace)) {
        if let Some(trace) = self.1 {
            record(trace);
        }
    }

    /// Canonical SHA-256 SRI of the complete NAR, before any link resolution.
    pub fn nar_hash(&self) -> &str {
        self.0.nar_hash()
    }

    /// Canonical SHA-256 of the complete NAR in Nix's `sha256:<base32>` store format.
    pub fn nix_nar_hash(&self) -> String {
        let mut hash = String::from("sha256:");
        crate::identity::append_nix32(&mut hash, &self.0.digest);
        hash
    }

    /// Logical path of the complete archive with Nix's default fetchTree name.
    /// This computes an identity without writing to the host store.
    pub fn source_path(&self) -> Result<String, crate::Error> {
        self.named_source_path("source")
    }

    /// Logical path of the complete archive under another store name, as
    /// `builtins.fetchTarball { name; }` adds it. The name must be valid.
    pub fn named_source_path(&self, name: &str) -> Result<String, crate::Error> {
        crate::identity::nar(name, self.0.digest, &[])
    }

    /// Logical store path from copying a node by its basename. Resolve
    /// parent links inside the archive but copy a final symlink as link data.
    /// The empty path denotes the complete archive named `source`.
    /// Each call hashes the selected subtree; use [Self::copied_path_metered]
    /// for a shared work budget across multiple calls.
    pub fn copied_path(&self, path: &str) -> io::Result<String> {
        self.copied_path_metered(path, |_| Ok(()))
    }

    /// Charge lookup work as in [Self::resolve_metered] and the complete
    /// standalone NAR byte count before hashing. The root digest is cached.
    pub fn copied_path_metered(
        &self,
        path: &str,
        charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<String> {
        let name = if path.is_empty() {
            "source"
        } else {
            path.rsplit('/').next().expect("nonempty source path")
        };
        self.copy_node(path, name, false, charge)
    }

    /// Serialize a copied regular file or directory, including a whole root.
    /// Resolve parent links exactly as [Self::copied_path_metered] does and
    /// charge for the standalone NAR before allocating it. A final symlink
    /// cannot root an installed source, so it produces no archive here.
    pub fn copied_nar_metered(
        &self,
        path: &str,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Option<Vec<u8>>> {
        let (resolved, entry) = self.resolve_metered(path, false, &mut charge)?;
        if matches!(entry, Entry::Symlink { .. }) {
            return Ok(None);
        }
        let node = self.node(&resolved)?;
        let len = HEADER as usize + node.len as usize;
        charge(len)?;
        let mut bytes = Vec::with_capacity(len);
        nar::write_string(&mut bytes, nar::MAGIC)?;
        self.write_node(&node, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// Compute the recursive copy identity with a caller-supplied store name.
    /// `builtins.path` follows a final link inside the verified tree and
    /// hashes its target. Ordinary interpolation preserves the link data.
    /// The root digest is cached even if the name changes.
    pub fn named_path_metered(
        &self,
        path: &str,
        name: &str,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<String> {
        charge(name.len())?;
        self.copy_node(path, name, true, charge)
    }

    /// Make a canonical NAR from a path inside this archive. The
    /// callback sees canonical archive-relative child paths in traversal
    /// order, with the leaf encoding size for metering. Rejecting a
    /// directory skips its whole subtree. The root is always included.
    pub fn filtered_path(
        &self,
        path: &str,
        name: &str,
        include: impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<(String, Vec<u8>)> {
        let mut out = Limited {
            bytes: Vec::new(),
            max: Self::MAX_NAR,
        };
        self.write_filtered(path, &mut out, include)?;
        let digest = Sha256::digest(&out.bytes).into();
        Ok((copy_identity(name, digest)?, out.bytes))
    }

    /// Like [Self::filtered_path], but hash the canonical NAR as it is
    /// written instead of keeping it. Return the store path, the NAR's
    /// SHA-256 and its size. Calling [Self::filtered_path] later with an
    /// `include` that repeats each decision reproduces exactly these bytes.
    pub fn filtered_digest(
        &self,
        path: &str,
        name: &str,
        include: impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<(String, [u8; 32], usize)> {
        let mut out = Digesting {
            hash: Sha256::new(),
            len: 0,
            max: Self::MAX_NAR,
        };
        self.write_filtered(path, &mut out, include)?;
        let digest = out.hash.finalize().into();
        Ok((copy_identity(name, digest)?, digest, out.len))
    }

    // Encode the node at `path` without the entries `include` rejects. Each
    // accepted entry is written before `include` sees the next one, and an
    // accepted directory is entered before its next sibling.
    fn write_filtered(
        &self,
        path: &str,
        out: &mut impl Write,
        mut include: impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<()> {
        let (resolved, _) = self.resolve(path)?;
        let root = *self.indexed(&resolved)?;
        let mut window = Window::new(self.0.backing, root.start + root.len);
        nar::write_string(out, nar::MAGIC)?;
        if !matches!(root.kind, RawKind::Directory) {
            return window.each(root.start, root.len, |bytes| out.write_all(bytes));
        }
        write_tokens(out, &[b"(", b"type", b"directory"])?;
        let mut path = resolved.into_bytes();
        // Keep the open directories here rather than on the call stack,
        // since `include` can evaluate deeply nested code.
        let mut open = vec![(path.len(), self.children(&path))];
        while let Some((parent, children)) = open.last_mut() {
            path.truncate(*parent);
            let Some((name, node)) = children.next() else {
                open.pop();
                nar::write_string(out, b")")?;
                // A nested directory also ends its entry in the parent.
                if !open.is_empty() {
                    nar::write_string(out, b")")?;
                }
                continue;
            };
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            let directory = matches!(node.kind, RawKind::Directory);
            let size = if directory { 0 } else { node.len as usize };
            if !include(&path, &node.entry(self.0.backing), size)? {
                continue;
            }
            write_tokens(out, &[b"entry", b"(", b"name", name, b"node"])?;
            if directory {
                write_tokens(out, &[b"(", b"type", b"directory"])?;
                open.push((path.len(), self.children(&path)));
            } else {
                // The parent's listing covers the name and type of every
                // entry. Only an accepted leaf exposes its contents.
                self.trace(|trace| trace.entry(&path));
                window.each(node.start, node.len, |bytes| out.write_all(bytes))?;
                nar::write_string(out, b")")?;
            }
        }
        Ok(())
    }

    fn copy_node(
        &self,
        path: &str,
        name: &str,
        follow_final: bool,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<String> {
        let (resolved, _) = self.resolve_metered(path, follow_final, &mut charge)?;
        let (digest, _) = self.node_digest(&resolved, charge)?;
        copy_identity(name, digest)
    }

    fn node_digest(
        &self,
        resolved: &str,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<([u8; 32], usize)> {
        // Reuse the verified digest for the root, even when a confined
        // symlink resolved to it.
        if resolved.is_empty() {
            self.trace(|trace| trace.subtree(b""));
            return Ok((self.0.digest, self.0.nar_size));
        }
        let node = self.node(resolved)?;
        let size = HEADER as usize + node.len as usize;
        // Charge even when the digest is already known.
        charge(size)?;
        let digest = self.0.backing.node_digest(node.start, node.len)?;
        Ok((digest, size))
    }

    // Copy the verified bytes of a node, which must have some.
    fn write_node(&self, node: &Raw, out: &mut impl Write) -> io::Result<()> {
        self.0
            .backing
            .each(node.start, node.len, |bytes| out.write_all(bytes))
    }

    /// Uncompressed bytes charged to a caller's aggregate archive budget.
    pub fn nar_size(&self) -> usize {
        self.0.nar_size()
    }

    /// Every node in byte order of its raw path, the root first at `b""`.
    /// A directory precedes its children. Names can be non-UTF-8 and must
    /// not be joined to a host path without care.
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], Entry<'a>)> {
        self.trace(|trace| trace.subtree(b""));
        self.0.entries()
    }

    /// Resolve a slash-separated relative path, or `""` for the archive root.
    /// Return its canonical archive path and node. Only link targets may use
    /// `.` or `..`. They must be relative UTF-8 paths. Follow at most 40 links
    /// and limit each expanded path to 4096 bytes.
    pub fn resolve(&self, path: &str) -> io::Result<(String, Entry<'a>)> {
        self.resolve_metered(path, true, |_| Ok(()))
    }

    /// As [Self::resolve], but optionally leave the final symlink untouched.
    /// Charge each index key and link expansion by its length before use.
    /// Returning an error from the callback stops the lookup immediately.
    /// Missing entries and non-directory parents are reported separately
    /// from invalid input, escaping links and cycles.
    pub fn resolve_metered(
        &self,
        path: &str,
        follow_final: bool,
        charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<(String, Entry<'a>)> {
        let current = resolve_path(path, follow_final, charge, |name| {
            Ok(match self.lookup(name)? {
                Entry::Directory => Kind::Directory,
                Entry::Regular { .. } => Kind::File,
                Entry::Symlink { target } => Kind::Link(target),
            })
        })?;
        let entry = self.lookup(&current)?;
        Ok((current, entry))
    }

    fn lookup(&self, path: &str) -> io::Result<Entry<'a>> {
        Ok(self.indexed(path)?.entry(self.0.backing))
    }

    // A filtered view keeps no bytes for its directories.
    fn node(&self, path: &str) -> io::Result<Raw> {
        self.trace(|trace| trace.subtree(path.as_bytes()));
        match *self.indexed(path)? {
            Raw { len: 0, .. } => Err(invalid("cannot copy a directory of a filtered source")),
            node => Ok(node),
        }
    }

    fn indexed(&self, path: &str) -> io::Result<&Raw> {
        self.trace(|trace| trace.entry(path.as_bytes()));
        self.0
            .get(path.as_bytes())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Read a single regular file, following confined relative links. Callers
    /// should budget the bytes they parse or copy across multiple lookups.
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        self.file_contents(path)?.bytes()
    }

    /// Like [Self::file], without reading the file. Check [super::Contents::len] first if
    /// there is a limit: an archive can hold a file of several GiB.
    pub fn file_contents(&self, path: &str) -> io::Result<super::Contents<'a>> {
        match self.resolve(path)?.1 {
            Entry::Regular { contents, .. } => Ok(contents),
            _ => Err(invalid("expected a regular source file")),
        }
    }

    /// List immediate children in byte order. Resolve the directory itself
    /// but leave child links as data. Names are raw bytes, never host paths.
    pub fn read_dir(&self, path: &str) -> io::Result<impl Iterator<Item = (&[u8], Entry<'a>)>> {
        let (dir, entry) = self.resolve(path)?;
        if !matches!(entry, Entry::Directory) {
            return Err(invalid("expected a source directory"));
        }
        let backing = self.0.backing;
        Ok(self
            .children(dir.as_bytes())
            .map(move |(name, node)| (name, node.entry(backing))))
    }

    // Children share a prefix and no name contains a slash, so the index
    // already holds them in name order. The descendants of `foo` start at
    // `foo/`, after a sibling such as `foo-bar`. Jump over each such run.
    fn children(&self, dir: &[u8]) -> impl Iterator<Item = (&[u8], &Raw)> + use<'_, 'a> {
        self.trace(|trace| trace.listing(dir));
        let mut prefix = dir.to_vec();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        let mut rest = self.0.entries_from(&prefix).as_slice();
        std::iter::from_fn(move || {
            loop {
                let ((key, node), tail) = rest.split_first()?;
                let name = key.strip_prefix(prefix.as_slice())?;
                if let Some(slash) = name.iter().position(|b| *b == b'/') {
                    rest = skip_prefix(rest, &key[..=prefix.len() + slash]);
                    continue;
                }
                rest = tail;
                // The archive root sorts before its own children.
                if !name.is_empty() {
                    return Some((name, node));
                }
            }
        })
    }
}

// Drop the leading nodes below `prefix`, which the first node is. Double the
// step before searching, so a short run costs no search of the whole index.
fn skip_prefix<'n>(nodes: &'n [Node], prefix: &[u8]) -> &'n [Node] {
    let below = |(key, _): &Node| key.starts_with(prefix);
    let mut end = 1;
    while nodes.get(end).is_some_and(below) {
        end *= 2;
    }
    let start = end / 2;
    let run = &nodes[start..end.min(nodes.len())];
    &nodes[start + run.partition_point(below)..]
}

fn copy_identity(name: &str, digest: [u8; 32]) -> io::Result<String> {
    crate::identity::nar(name, digest, &[]).map_err(|_| invalid("invalid copied source name"))
}

fn write_tokens(out: &mut impl Write, tokens: &[&[u8]]) -> io::Result<()> {
    tokens
        .iter()
        .try_for_each(|token| nar::write_string(out, token))
}

enum Kind<'a> {
    Directory,
    File,
    Link(&'a [u8]),
}

// Both indexes use exactly the same path validation, link expansion and metering.
fn resolve_path<'a>(
    path: &str,
    follow_final: bool,
    mut charge: impl FnMut(usize) -> io::Result<()>,
    lookup: impl Fn(&str) -> io::Result<Kind<'a>>,
) -> io::Result<String> {
    charge(path.len())?;
    let mut pending = VecDeque::new();
    if !path.is_empty() {
        validate_path(path)?;
        pending.extend(path.split('/'));
    }
    let mut current = String::new();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        match part {
            "." => continue,
            ".." => {
                if current.is_empty() {
                    return Err(invalid("source link escapes archive"));
                }
                current.truncate(current.rfind('/').unwrap_or(0));
                continue;
            }
            _ => {}
        }
        let parent = current.len();
        if parent != 0 {
            current.push('/');
        }
        current.push_str(part);
        charge(current.len())?;
        match lookup(&current)? {
            Kind::Directory => {}
            Kind::File if pending.is_empty() => {}
            Kind::File => return Err(io::ErrorKind::NotADirectory.into()),
            Kind::Link(_) if !follow_final && pending.is_empty() => {}
            Kind::Link(target) => {
                links += 1;
                if links > 40 {
                    return Err(invalid("too many source links"));
                }
                if target.len() > MAX_PATH {
                    return Err(invalid("invalid source link"));
                }
                charge(target.len() + pending.len())?;
                let target =
                    std::str::from_utf8(target).map_err(|_| invalid("invalid source link"))?;
                current.truncate(parent);
                let expanded = parent
                    + usize::from(parent != 0)
                    + target.len()
                    + pending.iter().map(|s| s.len() + 1).sum::<usize>();
                if target.is_empty()
                    || target.starts_with('/')
                    || expanded > MAX_PATH
                    || target.contains(['\0', '\\', ':'])
                {
                    return Err(invalid("invalid source link"));
                }
                if target.ends_with('/') && pending.is_empty() {
                    pending.push_front(".");
                }
                for component in target.rsplit('/') {
                    if component.is_empty() {
                        continue;
                    }
                    if component.len() > 255 {
                        return Err(invalid("invalid source link component"));
                    }
                    pending.push_front(component);
                }
            }
        }
    }
    charge(current.len())?;
    Ok(current)
}

// Hash a NAR as it is written, under the same size limit as [Limited].
struct Digesting {
    hash: Sha256,
    len: usize,
    max: usize,
}

impl Write for Digesting {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.len + buf.len() > self.max {
            return Err(too_large("source NAR exceeds size limit"));
        }
        self.hash.update(buf);
        self.len += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
