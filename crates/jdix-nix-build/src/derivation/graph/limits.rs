//! How many derivations build at once, and how many cores each one gets.

use std::num::NonZeroU32;

/// The most builds the default runs at once. Beyond this, what builds have
/// in common, such as memory, the disk and the linker, limits them before
/// the CPUs do.
const DEFAULT_JOBS: usize = 8;

/// The cores the default gives each of several builds, where there are
/// enough CPUs for more than one.
const DEFAULT_CORES: usize = 2;

/// The stack of a thread that runs builds, that of a usual main thread:
/// audits and copies recurse into the trees they read.
const STACK_BYTES: usize = 8 << 20;

/// How many derivations may build at the same time, Nix's `max-jobs`.
/// There is no zero: it forbids local builds, and there are no remote
/// builders to take them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaxJobs {
    /// One build per available CPU, as `max-jobs = auto`.
    Auto,
    /// At most this many builds.
    Limit(NonZeroU32),
}

/// The parallelism of one graph's builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub jobs: usize,
    /// `NIX_BUILD_CORES` for every builder of the graph.
    pub cores: u32,
    /// The stack of each thread that runs builds, in bytes.
    pub stack: usize,
}

impl Limits {
    /// Limits for a graph of `builds` derivations on this host.
    pub fn new(max_jobs: Option<MaxJobs>, cores: Option<u32>, builds: usize) -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        Self::resolve(max_jobs, cores, builds, cpus)
    }

    /// Settings the caller chose are kept as they are, even when their
    /// product is more than `cpus`, as in Nix. Whatever they left open is
    /// chosen so that the product isn't: jobs times cores is then at most
    /// `cpus`, so all builds together start no more processes than one
    /// build does with Nix's default of every core. A graph never has more
    /// jobs than builds, which leaves a lone build every core.
    fn resolve(max_jobs: Option<MaxJobs>, cores: Option<u32>, builds: usize, cpus: usize) -> Self {
        let jobs = match max_jobs {
            Some(MaxJobs::Auto) => cpus,
            Some(MaxJobs::Limit(jobs)) => usize::try_from(jobs.get()).unwrap_or(usize::MAX),
            None => {
                let each = match cores {
                    Some(0) => cpus,
                    Some(cores) => usize::try_from(cores).unwrap_or(usize::MAX),
                    None => DEFAULT_CORES,
                };
                (cpus / each).clamp(1, DEFAULT_JOBS)
            }
        }
        .min(builds.max(1));
        let share = |cpus: usize| u32::try_from(cpus.max(1)).unwrap_or(u32::MAX);
        let cores = match cores {
            Some(0) => share(cpus),
            Some(cores) => cores,
            None => share(cpus / jobs),
        };
        Self {
            jobs,
            cores,
            stack: STACK_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(jobs: u32) -> Option<MaxJobs> {
        Some(MaxJobs::Limit(NonZeroU32::new(jobs).unwrap()))
    }

    fn resolve(
        max_jobs: Option<MaxJobs>,
        cores: Option<u32>,
        builds: usize,
        cpus: usize,
    ) -> (usize, u32) {
        let limits = Limits::resolve(max_jobs, cores, builds, cpus);
        (limits.jobs, limits.cores)
    }

    #[test]
    fn the_default_shares_the_cpus_between_the_builds() {
        for (cpus, expected) in [
            (1, (1, 1)),
            (2, (1, 2)),
            (4, (2, 2)),
            (6, (3, 2)),
            (8, (4, 2)),
            (16, (8, 2)),
            (32, (8, 4)),
            (128, (8, 16)),
        ] {
            assert_eq!(resolve(None, None, 100, cpus), expected, "{cpus} CPUs");
        }
        // Never more jobs than builds, and what they leave goes to the rest.
        assert_eq!(resolve(None, None, 1, 32), (1, 32));
        assert_eq!(resolve(None, None, 3, 32), (3, 10));
        assert_eq!(resolve(None, None, 0, 32), (1, 32));
    }

    #[test]
    fn one_setting_decides_the_other() {
        // Nix's own defaults: every core, so one job.
        assert_eq!(resolve(None, Some(0), 100, 32), (1, 32));
        assert_eq!(resolve(None, Some(1), 100, 4), (4, 1));
        assert_eq!(resolve(None, Some(8), 100, 32), (4, 8));
        assert_eq!(resolve(None, Some(64), 100, 32), (1, 64));
        assert_eq!(resolve(limit(1), None, 100, 32), (1, 32));
        assert_eq!(resolve(limit(4), None, 100, 32), (4, 8));
        assert_eq!(resolve(limit(100), None, 100, 32), (100, 1));
        assert_eq!(resolve(Some(MaxJobs::Auto), None, 100, 32), (32, 1));
    }

    #[test]
    fn explicit_settings_are_kept() {
        assert_eq!(resolve(limit(1), Some(1), 100, 32), (1, 1));
        assert_eq!(
            resolve(Some(MaxJobs::Auto), Some(0), 100, 32),
            (32, 32),
            "as in Nix, asking for both oversubscribes"
        );
    }
}
