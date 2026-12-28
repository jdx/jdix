//! The files of a flake: captured from this machine, or a verified archive.
use crate::BuildError;
use crate::sources::SourceNar;
use jdix_store::derivation::FixedHash;
use jdix_store::source::{LargeSource, PinnedArchive, SourceSnapshot};
use std::io;
use std::sync::{Arc, OnceLock};

/// Clones share the contents.
#[derive(Clone)]
pub(super) enum Contents {
    /// A small tree is in memory, and a large one in a temporary file without a name.
    Captured(Arc<Archive>),
    /// An archive that is all in memory, so nothing can happen to it.
    Loaded(SourceSnapshot),
    Archive(Arc<Archive>),
}

/// An archive that can stay in its file. Its index was made while its hash was
/// checked, and each later read of the file is checked too.
pub(super) struct Archive {
    archive: PinnedArchive,
    nar_hash: String,
    // All of the file, once something needs that.
    loaded: OnceLock<Vec<u8>>,
}

impl Archive {
    fn new(archive: PinnedArchive) -> Self {
        Self {
            nar_hash: archive.nar_hash(),
            archive,
            loaded: OnceLock::new(),
        }
    }
}

impl Contents {
    pub(super) fn archive(archive: PinnedArchive) -> Self {
        Self::Archive(Arc::new(Archive::new(archive)))
    }

    pub(super) fn captured(archive: PinnedArchive) -> Self {
        Self::Captured(Arc::new(Archive::new(archive)))
    }

    pub(super) fn kept_in_memory(&self) -> Option<&str> {
        match self {
            Self::Loaded(_) => None,
            Self::Captured(archive) | Self::Archive(archive) => archive.archive.kept_in_memory(),
        }
    }

    pub(super) fn is_archive(&self) -> bool {
        !matches!(self, Self::Captured(_))
    }

    pub(super) fn nar_hash(&self) -> &str {
        match self {
            Self::Loaded(snapshot) => snapshot.nar_hash(),
            Self::Captured(archive) | Self::Archive(archive) => &archive.nar_hash,
        }
    }

    pub(super) fn nar_digest(&self) -> Result<[u8; 32], BuildError> {
        match FixedHash::parse(self.nar_hash(), None, Some("recursive"))? {
            FixedHash::Nar(digest) => Ok(digest),
            _ => Err(BuildError::Invalid("expected a SHA-256 NAR hash".into())),
        }
    }

    pub(super) fn index(&self) -> io::Result<LargeSource<'_>> {
        match self {
            Self::Loaded(snapshot) => snapshot.index(),
            Self::Captured(archive) | Self::Archive(archive) => archive.archive.index(),
        }
    }

    /// The NAR to install, read from its file if it is in one.
    pub(super) fn source_nar(&self) -> SourceNar<'_> {
        match self {
            Self::Loaded(snapshot) => snapshot.nar().into(),
            Self::Captured(archive) | Self::Archive(archive) => match archive.loaded.get() {
                Some(nar) => nar.as_slice().into(),
                None => (&archive.archive).into(),
            },
        }
    }

    /// The whole NAR, in memory from then on.
    pub(super) fn nar(&self) -> io::Result<&[u8]> {
        let archive = match self {
            Self::Loaded(snapshot) => return Ok(snapshot.nar()),
            Self::Captured(archive) | Self::Archive(archive) => archive,
        };
        if let Some(nar) = archive
            .archive
            .resident_nar()
            .or(archive.loaded.get().map(Vec::as_slice))
        {
            return Ok(nar);
        }
        let nar = archive.archive.nar()?.into_owned();
        Ok(archive.loaded.get_or_init(|| nar))
    }
}
