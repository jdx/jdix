//! What all inputs of one lock may use together.
use super::failure::Failure;
use crate::BuildError;
use jdix_store::source::{LargeSource, PinnedArchive, TarballLimits};

/// The size of the smallest archive, an empty directory.
const MIN_NAR: usize = 96;

/// From this many entries on, an input is a *large* one as well.
pub(super) const ORDINARY_ENTRIES: usize = 400_000;

/// What is left for the inputs that follow.
///
/// An input over [LargeSource::MAX_NAR] stays in a file and is a *large* one. So is
/// one with more than [ORDINARY_ENTRIES], wherever it is. The
/// others come first: a project may do without a large input, so that input must not
/// take what a needed one has to have. One that is large by its size therefore costs the
/// others only what a refused input costs. One that is large by its entries costs them
/// nothing, so that it makes no difference whether it is in the cache already. Both have
/// to fit into what the others leave ([Self::reserve], [Self::admit]).
pub(super) struct Budget {
    nar_bytes: usize,
    entries: usize,
    /// The size from which an input is a large one.
    ordinary: usize,
    /// The most entries of an input that is not a large one.
    pub(super) ordinary_entries: usize,
    /// What may still be unpacked for large inputs, whether or not they fit.
    large: usize,
    /// How many entries downloads that are large by them may still have, whether or not
    /// they fit.
    large_entries: usize,
    /// What large inputs cost the others until [Self::settle].
    reserved: Work,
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
        Self::with_ordinary(nar_bytes, entries, LargeSource::MAX_NAR)
    }

    pub(super) fn with_ordinary(nar_bytes: usize, entries: usize, ordinary: usize) -> Self {
        Self {
            nar_bytes,
            entries,
            ordinary,
            ordinary_entries: ORDINARY_ENTRIES,
            large: nar_bytes,
            large_entries: entries,
            reserved: Work::default(),
        }
    }

    /// The limits of the next input, which `copies` labels share. Each input
    /// also keeps to the store's bounds for one archive (LargeSource::MAX_NAR,
    /// TarballLimits::MAX_ENTRIES).
    pub(super) fn limits(&self, copies: usize) -> TarballLimits {
        TarballLimits {
            nar_bytes: (self.nar_bytes / copies).min(self.ordinary),
            entries: (self.entries / copies).min(TarballLimits::MAX_ENTRIES),
        }
    }

    /// Like [Self::limits], for an input that stays in a file if it is large.
    pub(super) fn file_limits(&self, copies: usize) -> TarballLimits {
        self.limits_with(self.nar_bytes, self.limits(copies), copies)
    }

    /// Like [Self::file_limits], for a large input in the cache. It is admitted before
    /// the downloads, so what those have reserved is still free for it.
    pub(super) fn cached_limits(&self, copies: usize) -> TarballLimits {
        let mut limits = self.limits(copies);
        let entries = self.entries + self.reserved.entries;
        limits.entries = (entries / copies).min(TarballLimits::MAX_ENTRIES);
        self.limits_with(self.nar_bytes + self.reserved.bytes, limits, copies)
    }

    /// The limits to read an input with that has `limits`. A `cached` one may be read
    /// whatever is left, to see whether it is a large one. For a download, what large
    /// inputs have only reserved counts as free, because they may not get it. The cost of
    /// an input that is refused still follows from `limits`.
    pub(super) fn read_limits(
        &self,
        limits: TarballLimits,
        copies: usize,
        cached: bool,
    ) -> TarballLimits {
        let entries = match (limits.entries, cached) {
            (0, _) => 0,
            (_, true) => TarballLimits::MAX_ENTRIES,
            (_, false) => ((self.entries + self.reserved.entries) / copies)
                .min(self.large_entries.max(self.ordinary_entries)),
        };
        TarballLimits {
            entries: entries.min(TarballLimits::MAX_ENTRIES),
            ..limits
        }
    }

    /// Count a download that is large by its entries.
    pub(super) fn downloaded_large(&mut self, entries: usize) {
        self.large_entries = self.large_entries.saturating_sub(entries);
    }

    fn limits_with(&self, left: usize, limits: TarballLimits, copies: usize) -> TarballLimits {
        // What is left now cannot grow, so a larger input could never fit.
        let most = (left / copies)
            .min(self.large)
            .min(LargeSource::MAX_FILE_NAR);
        TarballLimits {
            nar_bytes: limits.nar_bytes.max(most),
            ..limits
        }
    }

    pub(super) fn is_large(&self, archive: &PinnedArchive) -> bool {
        self.is_large_size(archive.nar_size()) || archive.entries() > self.ordinary_entries
    }

    pub(super) fn is_large_size(&self, nar_size: usize) -> bool {
        nar_size > self.ordinary
    }

    /// Hold what a large input of this size may read, until [Self::give_back]. Return
    /// how much that is. One that can't be accepted gets nothing.
    pub(super) fn hold(&mut self, nar_size: usize) -> usize {
        if !self.is_large_size(nar_size) || nar_size > LargeSource::MAX_FILE_NAR {
            return 0;
        }
        let held = nar_size.min(self.large);
        self.large = self.large.saturating_sub(held);
        held
    }

    pub(super) fn give_back(&mut self, held: usize) {
        self.large += held;
    }

    /// Whether an input that took this much `work`, or `received` bytes, is over what an
    /// ordinary one may use.
    pub(super) fn is_large_work(&self, work: Work, received: usize) -> bool {
        work.bytes > self.ordinary || received > transfer_limit(self.ordinary)
    }

    /// Set aside what a large input costs the others, until [Self::settle].
    pub(super) fn reserve(&mut self, archive: &PinnedArchive, copies: usize) {
        self.large = self.large.saturating_sub(archive.nar_size());
        let most = self.limits(copies);
        let cost = Work {
            bytes: archive.nar_size().min(most.nar_bytes),
            entries: archive
                .entries()
                .min(most.entries)
                .min(self.ordinary_entries),
        };
        self.charge(cost);
        self.reserved.bytes += cost.bytes;
        self.reserved.entries += cost.entries;
    }

    /// Give back what was reserved, once all inputs are read.
    pub(super) fn settle(&mut self) {
        let reserved = std::mem::take(&mut self.reserved);
        self.nar_bytes += reserved.bytes;
        self.entries += reserved.entries;
    }

    /// Charge a large input that `copies` labels use in full, if it fits into what
    /// is left after [Self::settle]. Return whether it did.
    pub(super) fn admit(&mut self, archive: &PinnedArchive, copies: usize) -> bool {
        self.keep(archive, archive.entries(), copies)
    }

    /// Charge an archive that `copies` labels use. One that kept to its limits always
    /// fits. Return false and charge nothing if it does not.
    #[must_use]
    pub(super) fn keep(&mut self, archive: &PinnedArchive, entries: usize, copies: usize) -> bool {
        let left = |have: usize, one: usize| have.checked_sub(one.checked_mul(copies)?);
        let (Some(nar_bytes), Some(entries)) = (
            left(self.nar_bytes, archive.nar_size()),
            left(self.entries, entries),
        ) else {
            return false;
        };
        (self.nar_bytes, self.entries) = (nar_bytes, entries);
        true
    }

    /// Like [Self::keep], for an input that is only stored for now, in any order. A
    /// large one costs the others what a refused one does: [Self::admit] checks later
    /// whether all of them fit.
    #[must_use]
    pub(super) fn keep_stored(
        &mut self,
        archive: &PinnedArchive,
        entries: usize,
        copies: usize,
    ) -> bool {
        if entries <= self.ordinary_entries {
            return self.keep(archive, entries, copies);
        }
        self.charge(Work {
            bytes: archive.nar_size(),
            entries,
        });
        true
    }

    /// Charge an input that gave no archive.
    pub(super) fn waste(&mut self, work: Work) {
        self.charge(work);
    }

    /// Like [Self::waste], for an input that was read under `limits` from `received`
    /// bytes. If it could have been a large one, it costs the others at most what an
    /// ordinary one can: no more than if it had been refused at that size.
    pub(super) fn waste_read(&mut self, limits: TarballLimits, mut work: Work, received: usize) {
        let read = work.bytes.max(received);
        // It may have been read with [Self::read_limits].
        work.entries = work.entries.min(limits.entries);
        if limits.nar_bytes > self.ordinary {
            if read > self.ordinary {
                self.large = self.large.saturating_sub(read);
            }
            work.bytes = work.bytes.min(self.ordinary).max(received);
            work.bytes = work.bytes.min(transfer_limit(self.ordinary));
        } else {
            work.bytes = read;
        }
        self.charge(work);
    }

    /// Charge an input that is over `limits`, after `received` bytes. Which limit it is
    /// over is not known, so charge all that it was allowed.
    pub(super) fn waste_limits(&mut self, limits: TarballLimits, received: usize) {
        let mut work = Work::all(limits);
        if limits.nar_bytes > self.ordinary {
            self.large = self.large.saturating_sub(limits.nar_bytes);
            work.bytes = self.ordinary;
        }
        work.bytes = work.bytes.max(received);
        if limits.nar_bytes > self.ordinary {
            work.bytes = work.bytes.min(transfer_limit(self.ordinary));
        }
        self.charge(work);
    }

    // For an input that is not kept. It costs the others no more entries than an
    // ordinary one can.
    fn charge(&mut self, work: Work) {
        self.nar_bytes = self.nar_bytes.saturating_sub(work.bytes);
        self.entries = self
            .entries
            .saturating_sub(work.entries.min(self.ordinary_entries));
    }
}

/// The transfer that an archive of `nar_bytes` may take. A compressed archive can
/// exceed its NAR through headers, padding and incompressible content.
pub(super) fn transfer_limit(nar_bytes: usize) -> usize {
    nar_bytes + nar_bytes / 4 + (1 << 20)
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
        let one = Budget::new(usize::MAX, usize::MAX).limits(1);
        // One that may have more entries than an ordinary input costs no more.
        assert!(one.entries > ORDINARY_ENTRIES);
        let mut budget = Budget::new(one.nar_bytes * 10, ORDINARY_ENTRIES + 5);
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

    #[test]
    fn every_read_over_the_ordinary_size_counts_as_a_large_one() {
        let (ordinary, large) = (4 << 20, 100 << 20);
        let mib = |mib: usize| mib << 20;
        for (bytes, received, cost, large_cost) in [
            (ordinary, 0, ordinary, 0),
            (ordinary + 1, 0, ordinary, ordinary + 1),
            (mib(50), mib(1), ordinary, mib(50)),
            // Bytes received count up to what an ordinary download may have.
            (0, ordinary + 1, ordinary + 1, ordinary + 1),
            (mib(50), mib(5), mib(5), mib(50)),
            (mib(7), mib(50), mib(6), mib(50)),
        ] {
            let work = Work { bytes, entries: 0 };
            let mut budget = Budget::with_ordinary(large, 10, ordinary);
            budget.waste_read(budget.file_limits(1), work, received);
            let left = (budget.nar_bytes, budget.large);
            let expected = (large - cost, large - large_cost);
            assert_eq!(left, expected, "{bytes} {received}");
            // An input that can't be large has nothing to do with this.
            let mut budget = Budget::with_ordinary(large, 10, ordinary);
            budget.waste_read(budget.limits(1), work, received);
            let left = (budget.nar_bytes, budget.large);
            assert_eq!(left, (large - bytes.max(received), large));
        }
    }

    #[test]
    fn an_archive_that_does_not_fit_is_refused_and_costs_nothing() {
        let nar = jdix_store::source::nar_from_files([]).unwrap();
        let hash = jdix_store::source::nar_hash(&nar);
        let archive = TarballLimits::default().verify_nar(nar, &hash).unwrap();
        for (nar_bytes, entries, copies, fits) in [
            (2 * MIN_NAR, 2, 2, true),
            (2 * MIN_NAR - 1, 2, 2, false),
            (2 * MIN_NAR, 1, 2, false),
            (2 * MIN_NAR, 2, usize::MAX / 2, false),
        ] {
            let mut budget = Budget::new(nar_bytes, entries);
            assert_eq!(budget.keep(&archive, 1, copies), fits);
            let left = if fits { (0, 0) } else { (nar_bytes, entries) };
            assert_eq!((budget.nar_bytes, budget.entries), left);
        }
    }

    #[test]
    fn a_large_input_that_is_only_stored_leaves_room_for_the_others() {
        let nar = jdix_store::source::nar_from_files([]).unwrap();
        let hash = jdix_store::source::nar_hash(&nar);
        let archive = TarballLimits::default().verify_nar(nar, &hash).unwrap();
        // The large one comes first, and all together are over the total.
        for (large, copies) in [(900_000, 1), (ORDINARY_ENTRIES + 1, 2)] {
            let mut budget = Budget::new(usize::MAX, 4 * ORDINARY_ENTRIES);
            assert!(budget.keep_stored(&archive, large, copies));
            for _ in 0..3 {
                assert!(budget.keep_stored(&archive, ORDINARY_ENTRIES, 1));
            }
            assert_eq!(budget.entries, 0);
            assert!(!budget.keep_stored(&archive, 1, 1));
        }
    }

    #[test]
    fn a_large_input_may_be_read_into_what_others_reserved() {
        let nar = jdix_store::source::nar_from_files([]).unwrap();
        let hash = jdix_store::source::nar_hash(&nar);
        let archive = TarballLimits::default().verify_nar(nar, &hash).unwrap();
        let mut budget = Budget::new(usize::MAX, 10);
        budget.reserve(&archive, 1);
        let limits = budget.limits(3);
        assert_eq!(limits.entries, 3);
        assert_eq!(budget.read_limits(limits, 1, false).entries, 10);
        assert_eq!(budget.read_limits(limits, 3, false).entries, 3);
        // One that is refused after that costs the others what `limits` allow.
        let work = Work {
            bytes: 0,
            entries: 10,
        };
        budget.waste_read(limits, work, 0);
        assert_eq!(budget.entries, 6);
        // Large downloads have an end of their own.
        let mut budget = Budget::new(usize::MAX, 2_000_000);
        let read = |budget: &Budget| budget.read_limits(budget.limits(1), 1, false).entries;
        for left in [1_000_000, 1_000_000, ORDINARY_ENTRIES, ORDINARY_ENTRIES] {
            assert_eq!(read(&budget), left);
            budget.downloaded_large(900_000);
        }
        // They cost the others nothing.
        assert_eq!(budget.limits(1).entries, 1_000_000);
        // With nothing left for the others, no more is read.
        budget.entries = 0;
        let limits = budget.limits(1);
        assert_eq!(budget.read_limits(limits, 1, true).entries, 0);
    }

    #[test]
    fn a_held_share_is_only_for_the_input_that_has_it() {
        let mut budget = Budget::with_ordinary(100, 10, 10);
        assert_eq!(budget.hold(10), 0);
        assert_eq!(budget.hold(LargeSource::MAX_FILE_NAR + 1), 0);
        let held = [budget.hold(70), budget.hold(70)];
        assert_eq!(held, [70, 30]);
        // Others are ordinary ones now, with all of their room.
        assert_eq!(budget.file_limits(1).nar_bytes, 10);
        assert_eq!(budget.nar_bytes, 100);
        budget.give_back(held[0]);
        assert_eq!(budget.file_limits(1).nar_bytes, 70);
        budget.give_back(held[1]);
        assert_eq!(budget.large, 100);
    }

    #[test]
    fn only_an_input_in_a_file_may_be_large() {
        let all = crate::sources::fetch::MAX_FILE_NAR_BYTES;
        let mut budget = Budget::new(all, 2_000_000);
        assert_eq!(budget.limits(1).nar_bytes, LargeSource::MAX_NAR);
        assert_eq!(budget.file_limits(1).nar_bytes, LargeSource::MAX_FILE_NAR);
        assert_eq!(budget.file_limits(1).entries, budget.limits(1).entries);
        let work = |bytes| Work { bytes, entries: 0 };
        let most = LargeSource::MAX_NAR;
        assert!(!budget.is_large_work(work(most), transfer_limit(most)));
        assert!(budget.is_large_work(work(most + 1), 0));
        assert!(budget.is_large_work(work(0), transfer_limit(most) + 1));
        // Labels that share an input are charged for each.
        let shared = (all / 2).min(LargeSource::MAX_FILE_NAR);
        assert_eq!(budget.file_limits(2).nar_bytes, shared);
        // Reading one that is refused costs the others no more than an ordinary input.
        let left = all - LargeSource::MAX_NAR;
        budget.waste_limits(budget.file_limits(1), 0);
        assert_eq!(budget.nar_bytes, left);
        // The work for large inputs has its own end.
        if LargeSource::MAX_FILE_NAR > LargeSource::MAX_NAR {
            assert_eq!(budget.large, all - LargeSource::MAX_FILE_NAR);
            budget.waste_limits(budget.file_limits(1), 0);
        }
        assert_eq!(budget.file_limits(1), budget.limits(1));
    }
}
