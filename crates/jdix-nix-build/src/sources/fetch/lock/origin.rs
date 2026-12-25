//! Who supplied the reference of an entry in the new lock. It is recorded once, when
//! the entry is made, and everything that depends on whose reference it is asks for
//! this record. The lock on disk does not have it, so for an entry that only an old
//! lock names, [super::Resolver::recorded_origin] works it out from the root down.

use super::graph::KeptPath;

/// The flake whose text, or whose lock, supplied a reference.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Origin {
    /// The input path of that flake, where a relative path starts and which its
    /// `parent` names. `None` for an option, and if an old lock does not say.
    pub flake: Option<KeptPath>,
    /// The flake was downloaded, or it is not certain that it is the user's own.
    pub downloaded: bool,
    /// The text of the flake has the reference. Otherwise only an old lock does, and
    /// its `parent` can be wrong.
    pub declared: bool,
}

impl Origin {
    /// From the text of the flake at `flake`.
    pub(super) fn declared(flake: KeptPath, downloaded: bool) -> Self {
        Self {
            flake: Some(flake),
            downloaded,
            declared: true,
        }
    }
}

/// What the locker knows about an entry besides what the lock has.
#[derive(Debug, Clone, Default)]
pub(super) struct Entry {
    pub origin: Origin,
    /// The flake at this entry is not one of the user's own. Only a local path in a
    /// reference of the user leads to one of those. This never goes back to `false`.
    pub downloaded: bool,
}
