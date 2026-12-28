//! The complete NAR of a source that a plan may install.
#[cfg(target_os = "linux")]
use crate::BuildError;
use jdix_store::source::{PinnedArchive, nar_hash};
use jdix_store::{
    InstalledSource, Present, VerifiedObjects, install_pinned_source_verbatim,
    install_pinned_source_verbatim_after, install_source_verbatim, remove_damaged,
};
#[cfg(target_os = "linux")]
use jdix_store::{identity, source::LargeSource};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

/// A source NAR. Installing it checks its identity.
#[derive(Clone, Copy)]
pub(crate) enum SourceNar<'a> {
    Bytes(&'a [u8]),
    /// Bytes in a file. A [PinnedArchive] records the hash of the whole file and
    /// checks each block again when it is read. Without an expected hash, that
    /// hash is only computed; the install requires it to give the store path.
    Archive(&'a PinnedArchive),
    /// A locked flake input that is large enough to be shared, in memory or not. See
    /// [crate::PlanOptions::with_shared_inputs].
    Input(&'a PinnedArchive),
}

impl<'a> From<&'a [u8]> for SourceNar<'a> {
    fn from(nar: &'a [u8]) -> Self {
        Self::Bytes(nar)
    }
}

impl<'a> From<&'a PinnedArchive> for SourceNar<'a> {
    fn from(archive: &'a PinnedArchive) -> Self {
        match archive.resident_nar() {
            Some(nar) => Self::Bytes(nar),
            None => Self::Archive(archive),
        }
    }
}

/// From this size on an input can be shared. Unpacking less takes about 0.2 seconds, so
/// that a project without large inputs has one directory less to care for.
const SHARED_BYTES: usize = 16 << 20;
/// The same for its files and directories.
const SHARED_ENTRIES: usize = 5_000;

impl<'a> SourceNar<'a> {
    /// The locked flake input `archive`.
    pub(crate) fn input(archive: &'a PinnedArchive) -> Self {
        match archive.nar_size() >= SHARED_BYTES || archive.entries() >= SHARED_ENTRIES {
            true => Self::Input(archive),
            false => archive.into(),
        }
    }

    pub(crate) fn all(nars: &BTreeMap<String, &'a [u8]>) -> BTreeMap<String, Self> {
        nars.iter()
            .map(|(path, nar)| (path.clone(), Self::from(*nar)))
            .collect()
    }

    /// The bytes, if they are in memory. Those of a single file always are.
    pub(crate) fn bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(nar) => Some(nar),
            Self::Input(archive) => archive.resident_nar(),
            Self::Archive(_) => None,
        }
    }

    /// Whether this is in a file and has this SHA-256 SRI.
    #[cfg(target_os = "linux")]
    pub(crate) fn is_archive_of(self, hash: &str) -> bool {
        match self {
            Self::Bytes(_) => false,
            Self::Archive(archive) | Self::Input(archive) => archive.nar_hash() == hash,
        }
    }

    /// Materialize the source at `path` of a private store, or only check it if it
    /// has to be `present`.
    pub(crate) fn install(
        self,
        store: &Path,
        path: &str,
        present: bool,
    ) -> io::Result<InstalledSource> {
        let there = Present::new(store);
        match self {
            Self::Bytes(nar) if present => there.source_verbatim(path, nar),
            Self::Archive(archive) | Self::Input(archive) if present => {
                there.pinned_source_verbatim(path, archive)
            }
            Self::Bytes(nar) => install_source_verbatim(store, path, nar),
            Self::Archive(archive) | Self::Input(archive) => {
                install_pinned_source_verbatim(store, path, archive)
            }
        }
    }

    /// As [Self::install], for the store that plans share: it is made if it is not there, and
    /// an input that changed is unpacked again. If it has to be `present`, others can use the
    /// store meanwhile. So then it is only checked, too. One that `verified` has is not
    /// checked again, see [jdix_store::install_pinned_source_verbatim_after].
    pub(crate) fn install_shared(
        self,
        store: &Path,
        path: &str,
        present: bool,
        verified: Option<&mut VerifiedObjects>,
    ) -> io::Result<InstalledSource> {
        if !present {
            let mut dirs = fs::DirBuilder::new();
            dirs.recursive(true).mode(0o700).create(store)?;
            // Every install refuses it, and nothing in it is damaged because of that.
            if store.canonicalize()?.as_os_str() != store.as_os_str() {
                let message = "expected a canonical directory for shared inputs";
                return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
            }
        }
        let installed = match (self, verified) {
            (Self::Input(archive), Some(verified)) if !present => {
                install_pinned_source_verbatim_after(store, path, archive, verified)
            }
            _ => self.install(store, path, present),
        };
        match installed {
            Err(err) if !present && remove_damaged(store, path)? => {
                jdix_core::checks::judge(path, &err);
                self.install(store, path, false)
            }
            installed => installed,
        }
    }

    /// Whether this is the NAR `other`.
    pub(crate) fn is(self, other: &[u8]) -> bool {
        match self {
            Self::Bytes(nar) => nar == other,
            Self::Archive(archive) | Self::Input(archive) => archive.nar_hash() == nar_hash(other),
        }
    }

    /// The store path of this source under `name`.
    #[cfg(target_os = "linux")]
    pub(crate) fn store_path(self, name: &str) -> Result<String, BuildError> {
        match self {
            Self::Bytes(nar) => Ok(identity::nar(name, Sha256::digest(nar).into(), &[])?),
            Self::Archive(archive) | Self::Input(archive) => {
                Ok(archive.index()?.named_source_path(name)?)
            }
        }
    }

    /// Index the archive to read its files.
    #[cfg(target_os = "linux")]
    pub(crate) fn index(self) -> io::Result<LargeSource<'a>> {
        match self {
            Self::Bytes(nar) => LargeSource::verify(nar, &nar_hash(nar)),
            Self::Archive(archive) | Self::Input(archive) => archive.index(),
        }
    }
}
