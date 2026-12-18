use super::{Entry, Indexed, LargeSource, VerifiedSource, io};
use base64::prelude::*;

impl<'a> LargeSource<'a> {
    /// Re-root an interpolated directory copy at its own NAR boundary.
    /// Contents borrow the verified bytes. A fresh index confines every
    /// lookup and symlink hop to the copied subtree, even for nested copies.
    /// An empty path, regular file or final symlink is not a subdirectory.
    ///
    /// Share the index allowance across calls. Each entry spends 192 bytes
    /// plus relative name and link storage before allocation. The work callback
    /// additionally covers path resolution and hashing the standalone NAR.
    pub fn copied_directory_metered(
        &self,
        path: &str,
        index_budget: &mut usize,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Option<Self>> {
        let (resolved, entry) = self.resolve_metered(path, false, &mut charge)?;
        if resolved.is_empty() || !matches!(entry, Entry::Directory) {
            return Ok(None);
        }
        let (digest, nar_size) = self.node_digest(&resolved, &mut charge)?;
        self.rebased(&resolved, digest, nar_size, |_| true, index_budget, charge)
            .map(Some)
    }

    /// A read-only view of the copy that [Self::filtered_path] made from
    /// the directory at `path`, so evaluation can read the copy. `digest`
    /// and `nar_size` describe that copy's archive and set the view's
    /// identity. Pass the SHA-256 of exactly those bytes. `kept` must
    /// return true for exactly the canonical archive-relative paths the
    /// filter accepted. As in the copy, a rejected directory hides its
    /// whole subtree. Contents borrow the verified bytes. Directories
    /// below the root keep no NAR bytes, so their copies and archives fail
    /// instead of exposing entries the filter removed.
    ///
    /// Charges as for [Self::copied_directory_metered]. A final symlink at
    /// `path` is followed, and a path that resolves to anything other than
    /// a directory returns `None`.
    pub fn filtered_directory_metered(
        &self,
        path: &str,
        digest: [u8; 32],
        nar_size: usize,
        mut kept: impl FnMut(&[u8]) -> bool,
        index_budget: &mut usize,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Option<Self>> {
        let (resolved, entry) = self.resolve_metered(path, true, &mut charge)?;
        if !matches!(entry, Entry::Directory) {
            return Ok(None);
        }
        let mut prefix = resolved.as_bytes().to_vec();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        let view = self.rebased(
            &resolved,
            digest,
            nar_size,
            |suffix| {
                prefix.truncate(resolved.len() + usize::from(!resolved.is_empty()));
                prefix.extend_from_slice(suffix);
                kept(&prefix)
            },
            index_budget,
            charge,
        )?;
        Ok(Some(Self(VerifiedSource {
            entries: view
                .0
                .entries
                .into_iter()
                .map(|(key, mut indexed)| {
                    if matches!(indexed.entry, Entry::Directory) {
                        indexed.node = &[];
                    }
                    (key, indexed)
                })
                .collect(),
            ..view.0
        })))
    }

    // Index the subtree at a resolved directory as its own archive, keeping
    // the root and the descendants `include` selects by relative path.
    fn rebased(
        &self,
        resolved: &str,
        digest: [u8; 32],
        nar_size: usize,
        mut include: impl FnMut(&[u8]) -> bool,
        index_budget: &mut usize,
        mut charge: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Self> {
        // The root sorts first and stripping a common prefix preserves
        // the order of all remaining entries.
        let mut entries = Vec::new();
        let mut insert = |suffix: &[u8],
                          indexed: &Indexed<'a>,
                          charge: &mut dyn FnMut(usize) -> io::Result<()>|
         -> io::Result<()> {
            let link_bytes = match &indexed.entry {
                Entry::Symlink { target } => target.len(),
                _ => 0,
            };
            let bytes = 192 + suffix.len() + link_bytes;
            *index_budget = index_budget
                .checked_sub(bytes)
                .ok_or(io::ErrorKind::QuotaExceeded)?;
            charge(bytes)?;
            let entry = match &indexed.entry {
                Entry::Directory => Entry::Directory,
                Entry::Regular {
                    contents,
                    executable,
                } => Entry::Regular {
                    contents,
                    executable: *executable,
                },
                Entry::Symlink { target } => Entry::Symlink {
                    target: target.clone(),
                },
            };
            entries.push((
                Box::<[u8]>::from(suffix),
                Indexed {
                    entry,
                    node: indexed.node,
                },
            ));
            Ok(())
        };
        insert(b"", self.indexed(resolved)?, &mut charge)?;
        let prefix = match resolved {
            "" => Vec::new(),
            dir => format!("{dir}/").into_bytes(),
        };
        for (key, indexed) in self.0.entries_from(&prefix) {
            let Some(suffix) = key.strip_prefix(prefix.as_slice()) else {
                break;
            };
            // The archive root sorts first and was inserted above.
            if suffix.is_empty() {
                continue;
            }
            if include(suffix) {
                insert(suffix, indexed, &mut charge)?;
            } else {
                // A filtered view still scans what the filter removed.
                charge(32 + suffix.len())?;
            }
        }
        Ok(Self(VerifiedSource {
            nar_hash: format!("sha256-{}", BASE64_STANDARD.encode(digest)),
            digest,
            nar_size,
            entries,
        }))
    }
}
