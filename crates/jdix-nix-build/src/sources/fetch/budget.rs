//! What all inputs of one lock may use together.
use super::failure::Failure;
use crate::BuildError;
use jdix_store::source::{PinnedArchive, TarballLimits};

/// The size of the smallest archive, an empty directory.
const MIN_NAR: usize = 96;

/// What is left for the inputs that follow.
pub(super) struct Budget {
    nar_bytes: usize,
    entries: usize,
}

/// What reading one input cost, whether or not that gave an archive.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Work {
    /// Bytes unpacked, or received if that is more.
    pub bytes: usize,
    pub entries: usize,
}

impl Work {
    /// Everything that one input may use.
    pub(super) fn all(limits: TarballLimits) -> Self {
        Self {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        }
    }
}

impl Budget {
    pub(super) fn new(nar_bytes: usize, entries: usize) -> Self {
        Self { nar_bytes, entries }
    }

    /// The limits of the next input, which `copies` labels share. Each input
    /// also keeps to the store's bounds for one archive (LargeSource::MAX_NAR,
    /// 400,000 entries).
    pub(super) fn limits(&self, copies: usize) -> TarballLimits {
        let per_archive = TarballLimits::default();
        TarballLimits {
            nar_bytes: (self.nar_bytes / copies).min(per_archive.nar_bytes),
            entries: (self.entries / copies).min(per_archive.entries),
        }
    }

    /// Charge an archive that `copies` labels use. It kept to [Self::limits].
    pub(super) fn keep(&mut self, archive: &PinnedArchive, entries: usize, copies: usize) {
        self.nar_bytes -= archive.nar_size() * copies;
        self.entries -= entries * copies;
    }

    /// Charge an input that gave no archive.
    pub(super) fn waste(&mut self, work: Work) {
        self.nar_bytes = self.nar_bytes.saturating_sub(work.bytes);
        self.entries = self.entries.saturating_sub(work.entries);
    }
}

/// Refuse to request an input if no archive could be within its limits.
pub(super) fn check_room(limits: TarballLimits, label: &str) -> Result<(), Failure> {
    if limits.nar_bytes < MIN_NAR || limits.entries == 0 {
        return Err(Failure::limit(BuildError::Invalid(format!(
            "source node {label:?}: not requested, because other inputs used up the limits that all inputs share"
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_archive_still_has_room() {
        let nar = jdix_store::source::nar_from_files([]).unwrap();
        assert_eq!(nar.len(), MIN_NAR);
        let limits = TarballLimits {
            nar_bytes: MIN_NAR,
            entries: 1,
        };
        let hash = jdix_store::source::nar_hash(&nar);
        let archive = limits.verify_nar(nar, &hash).unwrap();
        assert_eq!(archive.entries(), 1);
        check_room(limits, "a").unwrap();
        for (nar_bytes, entries) in [(MIN_NAR - 1, 1), (MIN_NAR, 0)] {
            let limits = TarballLimits { nar_bytes, entries };
            assert!(check_room(limits, "a").is_err());
        }
    }

    #[test]
    fn a_failed_input_lowers_what_the_next_ones_may_use() {
        let one = TarballLimits::default();
        let mut budget = Budget::new(one.nar_bytes * 10, one.entries + 5);
        budget.waste(Work::all(budget.limits(1)));
        assert_eq!(budget.limits(1).entries, 5);
        assert_eq!(budget.limits(1).nar_bytes, one.nar_bytes);
        // A failure can cost more than what is left.
        budget.waste(Work {
            bytes: 0,
            entries: 6,
        });
        assert_eq!(budget.limits(1).entries, 0);
    }
}
