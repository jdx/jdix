//! Share the signed input closure between sandboxed and relocated runs.
//! Conversion moves metadata only. Replay always rechecks the selection,
//! trusted cache signatures and each object before using the store.
use super::{CachedProgramReceipt, Narinfo};
use crate::{BuildError, SubstitutionReceipt};

impl From<SubstitutionReceipt> for CachedProgramReceipt {
    /// A substitution uses one cache. Supply its client at position zero
    /// when calling [CachedProgramReceipt::replay].
    fn from(receipt: SubstitutionReceipt) -> Self {
        Self {
            root: receipt.root,
            narinfos: receipt
                .narinfos
                .into_iter()
                .map(|(key, text)| (key, Narinfo { cache: 0, text }))
                .collect(),
        }
    }
}

impl TryFrom<CachedProgramReceipt> for SubstitutionReceipt {
    type Error = BuildError;

    /// Only metadata from the first cache can be represented in the
    /// single-client format. Never silently reassign a fallback signature.
    fn try_from(receipt: CachedProgramReceipt) -> Result<Self, Self::Error> {
        let narinfos = receipt
            .narinfos
            .into_iter()
            .map(|(key, info)| {
                if info.cache != 0 {
                    return Err(BuildError::Invalid("program used a fallback cache".into()));
                }
                Ok((key, info.text))
            })
            .collect::<Result<_, _>>()?;
        // A program run relocates nothing, so no prefix can be reused
        // until a replay records its version.
        Ok(Self {
            root: receipt.root,
            narinfos,
            transform_version: 0,
        })
    }
}
