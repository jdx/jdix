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
        // The root sorts first and stripping a common prefix preserves
        // the order of all remaining entries.
        let mut entries = Vec::new();
        let mut insert = |suffix: &[u8], indexed: &Indexed<'a>| -> io::Result<()> {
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
        insert(b"", self.indexed(&resolved)?)?;
        let prefix = format!("{resolved}/").into_bytes();
        for (key, indexed) in self.0.entries_from(&prefix) {
            let Some(suffix) = key.strip_prefix(prefix.as_slice()) else {
                break;
            };
            insert(suffix, indexed)?;
        }
        Ok(Some(Self(VerifiedSource {
            nar_hash: format!("sha256-{}", BASE64_STANDARD.encode(digest)),
            digest,
            nar_size,
            entries,
        })))
    }
}
