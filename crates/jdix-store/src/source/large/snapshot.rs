use super::{LargeSource, MAX_LINK_BYTES, VerifiedSource};
use crate::source::{ClosureFiles, RootPolicy, nar_from_directory_with_empty_dirs};
use base64::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Immutable bytes from a local source tree or generated output. The
/// SHA-256 identity describes these bytes and is not an external trust pin.
pub struct SourceSnapshot {
    nar: Vec<u8>,
    digest: [u8; 32],
    hash: String,
    references: Option<BTreeSet<String>>,
    closure: Option<ClosureFiles>,
}

impl SourceSnapshot {
    /// Capture the same selection as [nar_from_directory_with_empty_dirs].
    /// Keep the digest with the exact bytes used to compute it. External
    /// archives must still use [LargeSource::verify] with a trusted pin.
    pub fn capture(
        root: &Path,
        include: impl FnMut(&Path) -> bool,
        empty_dirs: &BTreeSet<PathBuf>,
    ) -> io::Result<Self> {
        let nar = nar_from_directory_with_empty_dirs(root, include, empty_dirs)?;
        Ok(Self::from_nar(nar))
    }

    /// Capture an entire private derivation output, including a single
    /// regular file written directly to the output path. The caller must
    /// keep the parent stable and check the digest against the expected
    /// output before trusting it. Symlink roots are rejected.
    pub fn capture_output(root: &Path) -> io::Result<Self> {
        crate::source::directory::output_nar(root).map(Self::from_nar)
    }

    /// Wrap a verified [super::PinnedArchive] as a snapshot without re-hashing
    /// its bytes.
    pub fn from_pinned(archive: super::PinnedArchive) -> io::Result<Self> {
        let digest = archive.digest();
        let hash = archive.nar_hash();
        let nar = archive.into_nar()?;
        Ok(Self {
            nar,
            digest,
            hash,
            references: None,
            closure: None,
        })
    }

    fn from_nar(nar: Vec<u8>) -> Self {
        let digest = Sha256::digest(&nar).into();
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(digest));
        Self {
            nar,
            digest,
            hash,
            references: None,
            closure: None,
        }
    }

    /// Attach the store paths that the captured output references, including
    /// itself if it does. Take them from the authenticated record of the
    /// output, such as its signed narinfo or the audit of its build, and
    /// never from the text of its files. An empty set says that the output
    /// has no references, which differs from not attaching any.
    #[must_use]
    pub fn with_references(mut self, references: BTreeSet<String>) -> Self {
        self.references = Some(references);
        self
    }

    /// The references from [Self::with_references]. `None` if they are
    /// unknown, as for every fresh capture.
    pub fn references(&self) -> Option<&BTreeSet<String>> {
        self.references.as_ref()
    }

    /// Attach the verified runtime closure of a realized output, including
    /// the output itself. Evaluation can then read the other objects, which
    /// must stay in place until it finishes.
    #[must_use]
    pub fn with_closure(mut self, closure: ClosureFiles) -> Self {
        self.closure = Some(closure);
        self
    }

    /// The verified runtime closure recorded for this output, if any.
    pub fn closure(&self) -> Option<&ClosureFiles> {
        self.closure.as_ref()
    }

    /// The exact canonical archive, independent of subsequent filesystem edits.
    pub fn nar(&self) -> &[u8] {
        &self.nar
    }

    /// Raw SHA-256 digest of the canonical archive, computed during capture.
    pub fn nar_digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// SHA-256 SRI of the complete local archive.
    pub fn nar_hash(&self) -> &str {
        &self.hash
    }

    /// Rebuild a bounded index borrowing the immutable snapshot. Capture
    /// already enforced the large archive byte limit and hashed these bytes.
    pub fn index(&self) -> io::Result<LargeSource<'_>> {
        VerifiedSource::index(&self.nar, self.digest, MAX_LINK_BYTES, RootPolicy::Output)
            .map(LargeSource::untraced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{Entry, TarballLimits};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn generated_files_keep_their_own_nar_and_do_not_become_flake_directories() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("generated");
        let bytes = b"\0foo\xff";
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        let archive = SourceSnapshot::capture_output(&file).unwrap();
        assert!(SourceSnapshot::capture(&file, |_| true, &BTreeSet::new()).is_err());
        let parent = SourceSnapshot::capture_output(dir.path()).unwrap();
        let copy = parent
            .index()
            .unwrap()
            .copied_nar_metered("generated", |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(archive.nar(), copy);
        fs::write(&file, b"changed").unwrap();
        let source = archive.index().unwrap();
        assert_eq!(
            source.resolve("").unwrap().1,
            Entry::Regular {
                contents: bytes.as_slice().into(),
                executable: true
            }
        );
        assert!(source.file("default.nix").is_err());
        assert!(LargeSource::verify(archive.nar(), archive.nar_hash()).is_err());
        assert!(VerifiedSource::verify(archive.nar(), archive.nar_hash()).is_err());
        assert!(
            TarballLimits::default()
                .read_nar(archive.nar(), archive.nar_hash())
                .is_err()
        );
        assert!(
            TarballLimits::default()
                .verify_nar(copy, archive.nar_hash())
                .is_err()
        );
        let link = dir.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(SourceSnapshot::capture_output(&link).is_err());
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(SourceSnapshot::capture_output(&socket).is_err());
        fs::File::create(&file)
            .unwrap()
            .set_len(LargeSource::MAX_NAR as u64 + 1)
            .unwrap();
        assert!(SourceSnapshot::capture_output(&file).is_err());
    }
}
