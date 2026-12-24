//! The complete NAR of a source that a plan may install.
#[cfg(target_os = "linux")]
use crate::BuildError;
use jdix_store::{InstalledSource, install_source_verbatim};
#[cfg(target_os = "linux")]
use jdix_store::{
    identity,
    source::{LargeSource, nar_hash},
};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// A source NAR. Installing it checks its identity.
#[derive(Clone, Copy)]
pub(crate) enum SourceNar<'a> {
    Bytes(&'a [u8]),
}

impl<'a> From<&'a [u8]> for SourceNar<'a> {
    fn from(nar: &'a [u8]) -> Self {
        Self::Bytes(nar)
    }
}

impl<'a> SourceNar<'a> {
    pub(crate) fn all(nars: &BTreeMap<String, &'a [u8]>) -> BTreeMap<String, Self> {
        nars.iter()
            .map(|(path, nar)| (path.clone(), Self::from(*nar)))
            .collect()
    }

    /// The bytes, if they are in memory. Those of a single file always are.
    pub(crate) fn bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(nar) => Some(nar),
        }
    }

    /// Materialize the source at `path` of a private store.
    pub(crate) fn install(self, store: &Path, path: &str) -> io::Result<InstalledSource> {
        match self {
            Self::Bytes(nar) => install_source_verbatim(store, path, nar),
        }
    }

    /// Whether this is the NAR `other`.
    pub(crate) fn is(self, other: &[u8]) -> bool {
        match self {
            Self::Bytes(nar) => nar == other,
        }
    }

    /// The store path of this source under `name`.
    #[cfg(target_os = "linux")]
    pub(crate) fn store_path(self, name: &str) -> Result<String, BuildError> {
        match self {
            Self::Bytes(nar) => Ok(identity::nar(name, Sha256::digest(nar).into(), &[])?),
        }
    }

    /// Index the archive to read its files.
    #[cfg(target_os = "linux")]
    pub(crate) fn index(self) -> io::Result<LargeSource<'a>> {
        match self {
            Self::Bytes(nar) => LargeSource::verify(nar, &nar_hash(nar)),
        }
    }
}
