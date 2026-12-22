mod directory;
mod inspection;
mod trace;
pub use inspection::SourceIndex;
pub use trace::{SourceReads, SourceTrace};

use super::{
    Entry, HEADER, Limited, MAX_PATH, Raw, RawKind, VerifiedSource, Window, invalid, io, too_large,
    validate_path,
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
pub(super) use pinned::{Ahead, FileNar};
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

    /// Require a caller-trusted SHA-256 SRI of the entire canonical archive.
    /// The node, depth, name and indexed path limits of [`VerifiedSource::verify`]
    /// still apply. Copied link targets have a separate 8 MiB aggregate limit.
    pub fn verify(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        VerifiedSource::verify_bounded(nar, nar_hash, Self::MAX_NAR, MAX_LINK_BYTES)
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
        mut include: impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<(String, Vec<u8>)> {
        let mut out = Limited {
            bytes: Vec::new(),
            max: self.nar_size(),
        };
        self.write_filtered(path, &mut out, &mut include)?;
        let path = crate::identity::nar(name, Sha256::digest(&out.bytes).into(), &[])
            .map_err(|_| invalid("invalid copied source name"))?;
        Ok((path, out.bytes))
    }

    /// Like [Self::filtered_path], but hash the canonical NAR as it is
    /// written instead of keeping it. Return the store path, the NAR's
    /// SHA-256 and its size. Calling [Self::filtered_path] later with an
    /// `include` that repeats each decision reproduces exactly these bytes.
    pub fn filtered_digest(
        &self,
        path: &str,
        name: &str,
        mut include: impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<(String, [u8; 32], usize)> {
        let mut out = Digesting {
            hash: Sha256::new(),
            len: 0,
            max: self.nar_size(),
        };
        self.write_filtered(path, &mut out, &mut include)?;
        let digest = out.hash.finalize().into();
        let path = crate::identity::nar(name, digest, &[])
            .map_err(|_| invalid("invalid copied source name"))?;
        Ok((path, digest, out.len))
    }

    fn write_filtered(
        &self,
        path: &str,
        out: &mut impl Write,
        include: &mut impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
    ) -> io::Result<()> {
        let (resolved, entry) = self.resolve(path)?;
        nar::write_string(out, nar::MAGIC)?;
        let node = self.indexed(&resolved)?;
        if !matches!(entry, Entry::Directory) {
            return self.write_node(node, out);
        }
        // Children follow their directory in archive order. Read ahead to
        // the end of its node, or as far as needed when a filtered view
        // kept no node for it.
        let limit = match node.len {
            0 => u32::MAX,
            len => node.start + len,
        };
        let mut window = Window::new(self.0.backing, limit);
        self.write_filtered_dir(resolved.as_bytes(), out, include, &mut window)
    }

    fn write_filtered_dir(
        &self,
        dir: &[u8],
        out: &mut impl Write,
        include: &mut impl FnMut(&[u8], &Entry<'a>, usize) -> io::Result<bool>,
        window: &mut Window<'a>,
    ) -> io::Result<()> {
        for token in [b"(".as_slice(), b"type", b"directory"] {
            nar::write_string(out, token)?;
        }
        let mut child_path = dir.to_vec();
        if !dir.is_empty() {
            child_path.push(b'/');
        }
        let prefix = child_path.len();
        for (name, child) in self.children(dir) {
            child_path.truncate(prefix);
            child_path.extend_from_slice(name);
            let is_dir = matches!(child.kind, RawKind::Directory);
            let leaf_bytes = if is_dir { 0 } else { child.len as usize };
            if !include(&child_path, &child.entry(self.0.backing), leaf_bytes)? {
                continue;
            }
            for token in [b"entry".as_slice(), b"(", b"name", name, b"node"] {
                nar::write_string(out, token)?;
            }
            if is_dir {
                self.write_filtered_dir(&child_path, out, include, window)?;
            } else {
                self.trace(|trace| trace.entry(&child_path));
                window.each(child.start, child.len, |bytes| out.write_all(bytes))?;
            }
            nar::write_string(out, b")")?;
        }
        nar::write_string(out, b")")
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
        crate::identity::nar(name, digest, &[]).map_err(|_| invalid("invalid copied source name"))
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
        match self.resolve(path)?.1 {
            Entry::Regular { contents, .. } => contents.bytes(),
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

    fn children(&self, dir: &[u8]) -> impl Iterator<Item = (&[u8], &Raw)> + use<'_, 'a> {
        self.trace(|trace| trace.listing(dir));
        let mut prefix = dir.to_vec();
        if !dir.is_empty() {
            prefix.push(b'/');
        }
        let mut range = self.0.entries_from(&prefix);
        std::iter::from_fn(move || {
            loop {
                let (key, entry) = range.next()?;
                let name = key.strip_prefix(prefix.as_slice())?;
                if name.is_empty() {
                    continue; // archive root
                }
                let Some(slash) = name.iter().position(|&byte| byte == b'/') else {
                    return Some((name, entry));
                };
                // Seek only after encountering a descendant. Siblings such
                // as foo-file and foo.z sort between foo and foo/sub. The
                // first possible key after foo/… is foo0 (inclusive).
                let mut next = key[..prefix.len() + slash].to_vec();
                next.push(b'/' + 1);
                range = self.0.entries_from(&next);
            }
        })
    }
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
