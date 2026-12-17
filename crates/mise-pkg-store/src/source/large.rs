use super::{Entry, MAX_PATH, VerifiedSource, invalid, io, validate_path};
use std::collections::VecDeque;

const MAX_LINK_BYTES: usize = 8 << 20;

/// Opt-in reader for large pinned source trees such as nixpkgs. The whole NAR
/// is verified and indexed up front. File bodies stay in the caller's buffer.
/// Lookups never consult a host path or follow a link outside this archive.
///
/// This is a separate type so a large source cannot bypass the ordinary
/// [`VerifiedSource`] size and exact-path restrictions.
pub struct LargeSource<'a>(VerifiedSource<'a>);

impl<'a> LargeSource<'a> {
    /// Maximum uncompressed NAR size. Bound the transfer before buffering it.
    pub const MAX_NAR: usize = 256 << 20;

    /// Require a caller-trusted SHA-256 SRI of the entire canonical archive.
    /// The node, depth, name and indexed path limits of [`VerifiedSource::verify`]
    /// still apply. Copied link targets have a separate 8 MiB aggregate limit.
    pub fn verify(nar: &'a [u8], nar_hash: &str) -> io::Result<Self> {
        VerifiedSource::verify_bounded(nar, nar_hash, Self::MAX_NAR, MAX_LINK_BYTES).map(Self)
    }

    /// Canonical SHA-256 SRI of the complete NAR, before any link resolution.
    pub fn nar_hash(&self) -> &str {
        self.0.nar_hash()
    }

    /// Logical path of the complete archive with Nix's default fetchTree name.
    /// This computes an identity without writing to the host store.
    pub fn source_path(&self) -> Result<String, crate::Error> {
        crate::identity::nar("source", self.0.digest, &[])
    }

    /// Uncompressed bytes charged to a caller's aggregate archive budget.
    pub fn nar_size(&self) -> usize {
        self.0.nar_size()
    }

    /// Resolve a slash-separated relative path, or `""` for the archive root.
    /// Return its canonical archive path and node. Only link targets may use
    /// `.` or `..`. They must be relative UTF-8 paths. Follow at most 40 links
    /// and limit each expanded path to 4096 bytes.
    pub fn resolve(&self, path: &str) -> io::Result<(String, &Entry<'a>)> {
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
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<(String, &Entry<'a>)> {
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
            match self.lookup(&current)? {
                Entry::Directory => {}
                Entry::Regular { .. } if pending.is_empty() => {}
                Entry::Regular { .. } => return Err(io::ErrorKind::NotADirectory.into()),
                Entry::Symlink { .. } if !follow_final && pending.is_empty() => {}
                Entry::Symlink { target } => {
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
                    if expanded > MAX_PATH || target.contains(['\\', ':']) {
                        return Err(invalid("invalid source link"));
                    }
                    for component in target.rsplit('/') {
                        if component.is_empty() || component.len() > 255 {
                            return Err(invalid("invalid source link component"));
                        }
                        pending.push_front(component);
                    }
                }
            }
        }
        charge(current.len())?;
        let entry = self.lookup(&current)?;
        Ok((current, entry))
    }

    fn lookup(&self, path: &str) -> io::Result<&Entry<'a>> {
        self.0
            .entries
            .get(path.as_bytes())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Read a single regular file, following confined relative links. Callers
    /// should budget the bytes they parse or copy across multiple lookups.
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        match self.resolve(path)?.1 {
            Entry::Regular { contents, .. } => Ok(contents),
            _ => Err(invalid("expected a regular source file")),
        }
    }

    /// List immediate children in byte order. Resolve the directory itself
    /// but leave child links as data. Names are raw bytes, never host paths.
    pub fn read_dir(&self, path: &str) -> io::Result<impl Iterator<Item = (&[u8], &Entry<'a>)>> {
        let (mut dir, entry) = self.resolve(path)?;
        if !matches!(entry, Entry::Directory) {
            return Err(invalid("expected a source directory"));
        }
        if !dir.is_empty() {
            dir.push('/');
        }
        let prefix = dir.into_bytes().into_boxed_slice();
        let entries = &self.0.entries;
        let mut range = entries.range(prefix.clone()..);
        Ok(std::iter::from_fn(move || {
            loop {
                let (key, entry) = range.next()?;
                let name = key.strip_prefix(prefix.as_ref())?;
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
                range = entries.range(next.into_boxed_slice()..);
            }
        }))
    }
}
