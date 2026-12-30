//! Directory and option types for planning and replaying closures.
use super::EarlierBuilds;
use crate::sources::SourceNar;
use crate::{
    BuildError, FetchedSources, FixedOutputNars, LocalFlake, LockedFetches, MaxJobs, PublicGoProxy,
    Request, ShallowGitSources,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::VerifiedObjects;
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// Private store and build directories used to plan, build, or replay a closure.
#[derive(Clone, Copy, Debug)]
pub struct BuildDirs<'a> {
    /// Directory holding verified, verbatim store objects. As in `builds`,
    /// their directories have mode 0555. Remove either one with
    /// [jdix_relocate::remove_tree].
    pub store: &'a Path,
    /// Private directory holding local build and download scratch trees.
    pub builds: &'a Path,
}

impl<'a> BuildDirs<'a> {
    /// Pair the private store and build directories.
    pub const fn new(store: &'a Path, builds: &'a Path) -> Self {
        Self { store, builds }
    }

    pub(crate) const fn as_tuple(self) -> (&'a Path, &'a Path) {
        (self.store, self.builds)
    }
}

/// Optional local inputs and download approvals for [super::ClosurePlan::new]
/// and [super::ClosurePlan::for_dev_shell].
#[derive(Clone, Copy, Default)]
pub struct ClosureOptions<'a> {
    pub(crate) sources: Option<&'a BTreeMap<String, &'a [u8]>>,
    pub(crate) fixed_nars: Option<&'a FixedOutputNars<'a>>,
    pub(crate) public_go_proxy: Option<&'a PublicGoProxy>,
    pub(crate) without_sandbox: bool,
    pub(crate) cores: Option<u32>,
    pub(crate) max_jobs: Option<MaxJobs>,
    pub(crate) fixed_builders: FixedBuilders,
}

impl<'a> ClosureOptions<'a> {
    /// Default options with no extra local sources, fixed NARs, or Go proxy approvals.
    pub const fn new() -> Self {
        Self {
            sources: None,
            fixed_nars: None,
            public_go_proxy: None,
            without_sandbox: false,
            cores: None,
            max_jobs: None,
            fixed_builders: FixedBuilders::Refuse,
        }
    }

    /// Set `NIX_BUILD_CORES` for builders (`0` = every available CPU, as in
    /// Nix). Excluded from build identity. By default, the builds that run
    /// at once share the available CPUs.
    #[must_use]
    pub const fn with_cores(mut self, cores: u32) -> Self {
        self.cores = Some(cores);
        self
    }

    /// Build at most this many derivations at the same time. Excluded from
    /// build identity. See [crate::BuildGraph::with_max_jobs] for the
    /// default. Builds without a sandbox always run one at a time.
    #[must_use]
    pub const fn with_max_jobs(mut self, max_jobs: MaxJobs) -> Self {
        self.max_jobs = Some(max_jobs);
        self
    }

    /// [Self::with_fixed_builders], but run a stand-in for `pasta` from the
    /// cache without a check of its contents.
    #[cfg(feature = "_test-support")]
    #[doc(hidden)]
    #[must_use]
    pub const fn with_unpinned_network_helper(mut self) -> Self {
        self.fixed_builders = FixedBuilders::RunUnpinned;
        self
    }

    /// Plan builds to run on the host without a sandbox, skipping sandbox
    /// `/bin/sh` resolution during planning.
    ///
    /// Has the same Linux, system-store, and non-dev-shell requirements as
    /// [super::ClosurePlan::without_sandbox].
    #[must_use]
    pub const fn without_sandbox(mut self) -> Self {
        self.without_sandbox = true;
        self
    }

    /// Run the builder of an uncached fixed output that no native fetcher
    /// supports, instead of refusing the plan. Such a builder is sandboxed like
    /// any other, but has network access, as in Nix. Its output must match the
    /// pinned hash and refer to no store path. Only derivations that
    /// [super::ClosurePlan::network_builds] lists do this.
    ///
    /// On Linux the builder gets a network of its own, which reaches neither
    /// the host's addresses nor its abstract sockets. That needs `pasta`, from
    /// the binary cache or else at `/usr/bin/pasta`, and `ip` from iproute2 if
    /// the host has more addresses than those of its main interface. A plan
    /// [super::ClosurePlan::without_sandbox] refuses such builders.
    ///
    /// A Go module that a [PublicGoProxy] has yet to allow is never left to a
    /// builder. One that may have Go is refused if the user's Go settings, read
    /// from the environment of this process as in [crate::GoSettings::from_env],
    /// keep any module private. No approval changes that, as the modules it
    /// asks for are unknown.
    #[must_use]
    pub const fn with_fixed_builders(mut self) -> Self {
        self.fixed_builders = FixedBuilders::Run;
        self
    }

    /// Supply caller-authenticated source NARs keyed by original store path.
    ///
    /// Only direct source edges of uncached builds use this map. Each match
    /// is verified against its recursive SHA-256 store identity (no references)
    /// and never falls back to a cache lookup on failure.
    #[must_use]
    pub const fn with_sources(mut self, sources: &'a BTreeMap<String, &'a [u8]>) -> Self {
        self.sources = Some(sources);
        self
    }

    pub(crate) fn source_nars(&self) -> BTreeMap<String, SourceNar<'a>> {
        self.sources.map(SourceNar::all).unwrap_or_default()
    }

    /// Supply recursive fixed-output NARs to use after a definite cache miss.
    ///
    /// Each archive must name a declared fixed output. An invalid NAR stops planning.
    #[must_use]
    pub const fn with_fixed_nars(mut self, fixed_nars: &'a FixedOutputNars<'a>) -> Self {
        self.fixed_nars = Some(fixed_nars);
        self
    }

    /// Enable the reviewed Go-module recipe for explicitly approved public
    /// module versions on signed-cache misses.
    #[must_use]
    pub const fn with_public_go_proxy(mut self, proxy: &'a PublicGoProxy) -> Self {
        self.public_go_proxy = Some(proxy);
        self
    }
}

/// What to do with a fixed output that no native fetcher supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FixedBuilders {
    #[default]
    Refuse,
    /// Run its builder.
    Run,
    /// Run its builder, with whatever the cache has at the path of `pasta`.
    #[cfg(feature = "_test-support")]
    RunUnpinned,
    /// Plan as for [Self::Run], for outputs that a receipt has already. Nothing
    /// runs, so the host may lack what a builder needs.
    Replay,
}

#[cfg(target_os = "linux")]
impl FixedBuilders {
    /// Whether tests stand in for `pasta`.
    pub(crate) fn any_helper(self) -> bool {
        #[cfg(feature = "_test-support")]
        return self == Self::RunUnpinned;
        #[cfg(not(feature = "_test-support"))]
        false
    }
}

/// Type-erased source view over [LockedFetches] for [PlanOptions].
pub(crate) trait PlanFetches {
    fn plan_sources<'s>(
        &'s self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError>;
}

impl<F, R> PlanFetches for LockedFetches<'_, F>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    fn plan_sources<'s>(
        &'s self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        LockedFetches::plan_sources(self, closure)
    }
}

/// What restoring receipts checked in the stores of
/// [PlanOptions::with_signed_store] and [PlanOptions::with_shared_inputs], so that
/// restoring the next one doesn't check the same files again. See
/// [PlanOptions::with_checked_objects].
#[derive(Debug, Default)]
pub struct CheckedObjects(Mutex<Checked>);

/// By store, as both can have an object of the same name.
#[derive(Debug, Default)]
pub(crate) struct Checked {
    pub(crate) signed: VerifiedObjects,
    pub(crate) shared: VerifiedObjects,
    /// How many restores had failed when this was taken.
    pub(crate) failures: u64,
}

impl CheckedObjects {
    /// Nothing is checked yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything, until [Self::put] returns it. Another thread meanwhile checks
    /// everything itself.
    pub(crate) fn take(&self) -> Checked {
        let mut checked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let failures = checked.failures;
        let empty = Checked {
            failures,
            ..Checked::default()
        };
        std::mem::replace(&mut *checked, empty)
    }

    /// Keep what a plan took and added, unless a restore failed meanwhile: it can be
    /// about an object that was checked before. Returns whether it did.
    pub(crate) fn put(&self, new: Checked) -> bool {
        let mut checked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let keep = checked.failures == new.failures;
        if keep {
            *checked = new;
        }
        keep
    }

    /// Run all of a restore, and forget everything unless it succeeds, also after its
    /// plan did: the output that it reads can be damaged, and be an input of the next.
    pub(crate) fn unless_failed<T, E>(
        checked: Option<&Self>,
        restore: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        // Dropped after an error, and by a panic.
        let forget = Forget(checked);
        let restored = restore()?;
        std::mem::forget(forget);
        Ok(restored)
    }
}

struct Forget<'a>(Option<&'a CheckedObjects>);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        if let Some(CheckedObjects(checked)) = self.0 {
            let mut checked = checked.lock().unwrap_or_else(PoisonError::into_inner);
            *checked = Checked {
                failures: checked.failures + 1,
                ..Checked::default()
            };
        }
    }
}

/// Optional locked flake inputs, evaluation-fetched trees, Go module approvals,
/// reviewed Go vendor derivations, and shallow Git sources for planning or
/// replaying a [crate::LocalFlake] closure.
#[derive(Clone, Copy, Default)]
pub struct PlanOptions<'a> {
    pub(crate) inputs: Option<&'a FetchedSources>,
    pub(crate) fetches: Option<&'a (dyn PlanFetches + 'a)>,
    pub(crate) public_go_proxy: Option<&'a PublicGoProxy>,
    pub(crate) shallow_git: Option<&'a ShallowGitSources<'a>>,
    pub(crate) cores: Option<u32>,
    pub(crate) max_jobs: Option<MaxJobs>,
    pub(crate) fixed_builders: FixedBuilders,
    /// What the receipt to replay lists as fetched.
    pub(crate) recorded: &'a [crate::FetchedOutput],
    /// The answers of the binary cache in that receipt.
    pub(crate) narinfos: Option<&'a BTreeMap<String, Option<String>>>,
    pub(crate) signed_store: Option<&'a Path>,
    pub(crate) shared_inputs: Option<&'a Path>,
    pub(crate) present: bool,
    pub(crate) other_sources: bool,
    pub(crate) earlier: Option<&'a EarlierBuilds>,
    pub(crate) checked: Option<&'a CheckedObjects>,
    /// [Self::checked], but only while a receipt is restored.
    pub(crate) restoring: Option<&'a CheckedObjects>,
    #[cfg(target_os = "linux")]
    pub(crate) go_vendors: &'a [crate::GoVendorInput<'a>],
}

impl<'a> PlanOptions<'a> {
    /// Default options with no extra fetched trees, Go proxy approvals,
    /// reviewed Go vendor derivations, or shallow Git trees.
    pub const fn new() -> Self {
        Self {
            inputs: None,
            fetches: None,
            public_go_proxy: None,
            shallow_git: None,
            cores: None,
            max_jobs: None,
            fixed_builders: FixedBuilders::Refuse,
            recorded: &[],
            narinfos: None,
            signed_store: None,
            shared_inputs: None,
            present: false,
            other_sources: false,
            earlier: None,
            checked: None,
            restoring: None,
            #[cfg(target_os = "linux")]
            go_vendors: &[],
        }
    }

    /// Set `NIX_BUILD_CORES` for builders (`0` = every available CPU, as in
    /// Nix). Excluded from build identity. By default, the builds that run
    /// at once share the available CPUs.
    #[must_use]
    pub const fn with_cores(mut self, cores: u32) -> Self {
        self.cores = Some(cores);
        self
    }

    /// Build at most this many derivations at the same time. Excluded from
    /// build identity. See [crate::BuildGraph::with_max_jobs] for the
    /// default. Builds without a sandbox always run one at a time.
    #[must_use]
    pub const fn with_max_jobs(mut self, max_jobs: MaxJobs) -> Self {
        self.max_jobs = Some(max_jobs);
        self
    }

    /// Run the builder of an uncached fixed output that no native fetcher
    /// supports, instead of refusing the plan. Such a builder is sandboxed like
    /// any other, but has network access, as in Nix. Its output must match the
    /// pinned hash and refer to no store path. Only derivations that
    /// [super::ClosurePlan::network_builds] lists do this.
    ///
    /// On Linux the builder gets a network of its own, which reaches neither
    /// the host's addresses nor its abstract sockets. That needs `pasta`, from
    /// the binary cache or else at `/usr/bin/pasta`, and `ip` from iproute2 if
    /// the host has more addresses than those of its main interface. A plan
    /// [super::ClosurePlan::without_sandbox] refuses such builders.
    ///
    /// A Go module that a [PublicGoProxy] has yet to allow is never left to a
    /// builder. One that may have Go is refused if the user's Go settings, read
    /// from the environment of this process as in [crate::GoSettings::from_env],
    /// keep any module private. No approval changes that, as the modules it
    /// asks for are unknown.
    #[must_use]
    pub const fn with_fixed_builders(mut self) -> Self {
        self.fixed_builders = FixedBuilders::Run;
        self
    }

    /// Keep the objects that a binary cache signed in `store`, which plans can
    /// share, instead of [BuildDirs::store]. One that is there already is not
    /// downloaded again. Everything else stays in [BuildDirs]: sources,
    /// derivations and other texts, downloads and outputs, which can be private.
    ///
    /// Each plan checks the signature of every object it uses, and that no file
    /// of it changed since its contents were last hashed: type, inode, size,
    /// mode, owner, links, modification and change time. Otherwise it is hashed
    /// again in full, as in [jdix_store::Client::install_verbatim]. So a plan
    /// does not notice corruption on the disk, nor a change by root that
    /// restores the change time.
    ///
    /// `store` needs the same as [BuildDirs::store], and can't be the system
    /// store. It must stay unchanged until the result of the plan is no longer
    /// used, so other processes may only add to it. Restore a receipt with
    /// the store that it was recorded with. [super::ClosurePlan::signed_objects]
    /// lists what the receipt needs from there.
    #[must_use]
    pub const fn with_signed_store(mut self, store: &'a Path) -> Self {
        self.signed_store = Some(store);
        self
    }

    /// Unpack the large ones of [Self::with_inputs] into `store`, which plans can share,
    /// instead of [BuildDirs::store]: from 16 MiB or 5,000 files and directories on. One
    /// that is there already is not unpacked again. `store` is made if it is needed and
    /// not there.
    ///
    /// Only an input that the caller has itself is looked for there, so nobody gets one by
    /// knowing its hash. A plan checks that no file of it changed, as for
    /// [Self::with_signed_store], and unpacks a changed one again. So no other plan may
    /// use the store at the same time, nor the result of one. [Self::with_present_sources]
    /// only checks them there, too, and fails if one is missing or changed. It can run
    /// meanwhile.
    ///
    /// An input must stay there until the result is no longer used, also that of a
    /// receipt. [super::ClosurePlan::shared_inputs] lists which ones a plan uses.
    /// [jdix_store::detach_object] takes one out.
    #[must_use]
    pub const fn with_shared_inputs(mut self, store: &'a Path) -> Self {
        self.shared_inputs = Some(store);
        self
    }

    /// Only check the sources and texts in [BuildDirs::store], and fail if one is
    /// missing there instead of adding it. With [Self::with_signed_store],
    /// restoring a receipt then writes nothing in [BuildDirs]. So it is safe while
    /// another process builds there or removes them: either it fails, or everything
    /// that it returns was there and correct.
    #[must_use]
    pub const fn with_present_sources(mut self) -> Self {
        self.present = true;
        self
    }

    /// Also restore a receipt that was recorded for a flake with other files, if it has
    /// the same selection: attribute, derivation, target and Go vendors. Without this, any
    /// edit of the flake needs a new receipt, also one that no derivation depends on.
    ///
    /// A plan [Self::with_shallow_git] still needs a new one after any edit, as
    /// [ShallowGitSources::selection_key] covers the hash of the flake.
    ///
    /// The path of the derivation covers all recipes and the contents of all sources that
    /// they use, and nothing else is different: the plan is made again from the current
    /// flake, which has to supply the sources that came from it, and must give the recorded
    /// inputs. Every output is checked against its recorded hash. Only restoring a receipt
    /// uses this.
    #[must_use]
    pub const fn with_other_sources(mut self) -> Self {
        self.other_sources = true;
        self
    }

    /// While receipts are restored one after the other, check each object in the
    /// stores of [Self::with_signed_store] and [Self::with_shared_inputs] only for the
    /// first one that needs it. For the others, its signature or hash, its root
    /// directory and the record of its files must be the same as then. If they are not,
    /// it is checked as always. If restoring one fails, `checked` forgets everything.
    ///
    /// So a change of a file deep in an object between two of them is not noticed.
    /// Keep `checked` only for a moment, such as one evaluation, and hold the lock that
    /// protects the stores all that time. Only restoring a receipt uses it: planning a
    /// build checks everything, as does [Self::with_present_sources].
    #[must_use]
    pub const fn with_checked_objects(mut self, checked: &'a CheckedObjects) -> Self {
        self.checked = Some(checked);
        self
    }

    /// Take a fixed output from an earlier build of the same project instead of
    /// fetching it again, as an edited source changes the derivation but not the
    /// pinned hash. Only outputs that the binary cache lacks, with a SHA-256 or
    /// SHA-512 pin, are looked for, and only planning a new build does. The
    /// contents must match the pin, both in planning and in the copy that the
    /// new build gets for itself. Otherwise the output is fetched as usual.
    ///
    /// Such an output needs no builder and no download, so the plan lists it in
    /// [super::ClosurePlan::reused] only. If it has a native fetcher, the plan
    /// still needs what that would read, such as a mirrors list. One that no
    /// native fetcher supports is taken only [Self::with_fixed_builders], and
    /// one from the public Go proxy still needs a [PublicGoProxy], which is not
    /// asked. The receipt lists it among the fetched outputs. Restore it with the
    /// same options.
    #[must_use]
    pub const fn with_earlier_builds(mut self, builds: &'a EarlierBuilds) -> Self {
        self.earlier = Some(builds);
        self
    }

    /// Supply the verified locked flake inputs evaluated for the closure.
    ///
    /// Supply the same inputs when restoring or replaying a recorded receipt.
    #[must_use]
    pub const fn with_inputs(mut self, inputs: &'a FetchedSources) -> Self {
        self.inputs = Some(inputs);
        self
    }

    /// Supply the verified trees fetched while evaluating the closure.
    ///
    /// Supply the same trees when restoring or replaying a recorded receipt.
    #[must_use]
    pub fn with_fetches<'f, F, R>(mut self, fetches: &'a LockedFetches<'f, F>) -> Self
    where
        'f: 'a,
        F: FnMut(&Request<'_>) -> io::Result<R> + Send + 'a,
        R: Read + 'a,
    {
        self.fetches = Some(fetches);
        self
    }

    /// Supply the host's explicit public Go module approvals.
    ///
    /// Receipts grant no approvals on their own; reapply current approvals on
    /// replay or restoration.
    #[must_use]
    pub const fn with_public_go_proxy(mut self, proxy: &'a PublicGoProxy) -> Self {
        self.public_go_proxy = Some(proxy);
        self
    }

    /// Supply the demand-verified shallow Git trees authenticated by
    /// [crate::LocalFlake::resolve_with_sources_trusted].
    ///
    /// Every grant must have been demanded by the unchanged selection.
    #[must_use]
    pub const fn with_shallow_git(mut self, git: &'a ShallowGitSources<'a>) -> Self {
        self.shallow_git = Some(git);
        self
    }

    /// Supply reviewed Go vendor derivations (`*-go-modules.drv`) whose signed
    /// Go toolchain and `go.sum` modules have been explicitly approved.
    ///
    /// For cold planning, pass these options to
    /// [LocalFlake::plan_recorded_with_go_vendors] or
    /// [LocalFlake::plan_dev_shell_recorded_with_go_vendors] along with the
    /// restricted module-proxy transport and resource limits. For offline
    /// replay or restoration, pass the same current approvals to
    /// [crate::LocalBuildReceipt::replay],
    /// [crate::LocalBuildReceipt::restore_package], or
    /// [crate::LocalBuildReceipt::restore_dev_shell]; receipts grant no
    /// approvals on their own.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub const fn with_go_vendors(mut self, vendors: &'a [crate::GoVendorInput<'a>]) -> Self {
        self.go_vendors = vendors;
        self
    }

    pub(crate) fn plan_sources(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, SourceNar<'a>>, BuildError> {
        let mut sources = match self.inputs {
            Some(inputs) => {
                if root.lock() != inputs.lock() {
                    return Err(BuildError::Invalid(
                        "flake.lock does not match the fetched inputs".into(),
                    ));
                }
                inputs.plan_sources(closure)?
            }
            None => BTreeMap::new(),
        };
        if let Some(fetches) = self.fetches {
            for (path, nar) in fetches.plan_sources(closure)? {
                sources.entry(path).or_insert(nar.into());
            }
        }
        Ok(sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_restore_forgets_what_others_had_taken() {
        let objects = CheckedObjects::new();
        let restore = |result: Result<(), ()>| {
            let _ = CheckedObjects::unless_failed(Some(&objects), || result);
        };
        let taken = objects.take();
        restore(Ok(()));
        assert!(objects.put(taken));

        let taken = objects.take();
        restore(Err(()));
        assert!(!objects.put(taken));

        let taken = objects.take();
        let panic =
            || CheckedObjects::unless_failed(Some(&objects), || -> Result<(), ()> { panic!() });
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(panic)).is_err());
        assert!(!objects.put(taken));
        assert!(objects.put(objects.take()));
    }
}
