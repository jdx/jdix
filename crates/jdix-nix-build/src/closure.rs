//! Realise a flake closure: substitute what a binary cache has, build the rest.

use crate::derivation::store::{private_dir, relocate_objects, store_dir, store_name};
use crate::derivation::{
    Download, InlineMirrors, Known, Recorded, Refusal, check_fixed_builder, check_signed,
    fetch_input, supplied_nar_hash, validate_fixed_build_json,
};
#[cfg(target_os = "linux")]
use crate::sandbox::NetworkHelper;
use crate::sources::SourceNar;
use crate::{BuildError, BuildGraph, Input, LocalObject, MaxJobs, PublicGoProxy, StoreInputs};
use BuildError::{Invalid, Unsupported};
use execute::Realization;
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::{
    Client, InstalledSource, VerifiedObjects, derivation::FixedHash, source::LargeSource,
    system::is_system_store,
};
use serde::Serialize;
use serde_json::Value;
use siblings::{MirrorOrigin, PlanState, Present, Siblings};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

mod develop;
mod execute;
mod options;
pub(crate) mod pins;
#[cfg(target_os = "linux")]
mod program;
mod receipt;
mod replay;
mod siblings;
mod system;
pub use develop::{DevShellInputs, dev_shell_inputs};
mod earlier_builds;
pub use earlier_builds::{EarlierBuilds, FinishedBuilds};
use options::Checked;
use options::FixedBuilders;
pub use options::{BuildDirs, CheckedObjects, ClosureOptions, PlanOptions};
#[cfg(target_os = "linux")]
pub(crate) use program::GoVendorEnv;
#[cfg(target_os = "linux")]
pub use program::{
    CachedProgram, CachedProgramReceipt, GoVendorLimits, GoVendorOutput, SandboxedProgram,
};
pub use receipt::DevShellReceipt;
pub use receipt::SubstitutionReceipt;
pub use replay::{DerivationImports, LocalBuildReceipt, LocalPackage, RecordedPlan};
#[cfg(target_os = "linux")]
pub use replay::{GoVendorInput, GoVendorPackage};
#[cfg(all(target_os = "linux", test))]
pub(crate) use system::publish_into as publish_in_system_store;

pub(crate) fn local_object(entry: jdix_store::Installed) -> LocalObject {
    LocalObject {
        store_path: entry.object.store_path,
        nar_hash: entry.object.nar_hash,
        path: entry.path,
        references: entry.object.references.into_iter().collect(),
    }
}

const STORE: &str = "/nix/store/";
/// The client rejects larger narinfos. Read one byte more so it can.
const MAX_NARINFO: u64 = 64 * 1024 + 1;
const MAX_SOURCE_DRVS: usize = 4096;
const MAX_SOURCE_DRV_BYTES: usize = 64 << 20;
const MAX_GENERATED_TEXTS: usize = MAX_SOURCE_DRVS;
const MAX_GENERATED_TEXT_BYTES: usize = MAX_SOURCE_DRV_BYTES;

/// Decides, for every derivation output a flake package needs, whether to
/// install it from a binary cache, fetch it or build it locally, as Nix's
/// substitution does. Planning installs the cached outputs and validates the
/// remaining [BuildGraph]. Nothing runs until [Self::execute_trusted].
pub struct ClosurePlan {
    output: String,
    store_path: String,
    objects: BTreeMap<String, LocalObject>,
    local_sources: BTreeSet<String>,
    shared_inputs: BTreeSet<String>,
    cached: Vec<CachedOutput>,
    fetches: Vec<String>,
    reused: Vec<String>,
    damaged: Vec<PathBuf>,
    refused: BTreeMap<String, String>,
    builds: Vec<String>,
    network_builds: Vec<String>,
    graph: Option<BuildGraph>,
    public_go_proxy: Option<PublicGoProxy>,
    /// For a development shell, the store paths it uses directly: the
    /// outputs of its input derivations, its sources and the stdenv shell.
    /// `None` for a package.
    shell_inputs: Option<BTreeSet<String>>,
    /// The store is the user's system store, see [jdix_store::system].
    /// Realization then publishes local outputs there too.
    system: bool,
    /// Builds run in the sandbox, unless the caller asked for
    /// [Self::without_sandbox].
    sandboxed: bool,
}

/// Why [ClosurePlan::without_sandbox] refuses a private store.
const NO_SYSTEM_STORE: &str = "building without a sandbox needs the system store at /nix/store. \
     A build must see its inputs at /nix/store, and for a private store only the sandbox \
     can put them there. Set up the system store with `mise-pkg store system setup`, or \
     build where the sandbox can start";

/// What a plan realizes: one package output, or a development shell's inputs.
#[derive(Clone, Copy)]
pub(crate) enum Goal<'a> {
    /// The named output, or the closure's [FlakeClosure::output_name].
    Package(Option<&'a str>),
    DevShell,
}

/// Uncompressed NARs supplied for recursive fixed-output derivations.
/// The plan verifies each needed archive against the authenticated
/// derivation's full digest and store identity after a binary-cache miss.
#[derive(Default)]
pub struct FixedOutputNars<'a>(BTreeMap<String, &'a [u8]>);

pub(crate) struct LocalInputs<'a> {
    pub(crate) sources: Cow<'a, BTreeMap<String, SourceNar<'a>>>,
    pub(crate) git: Option<&'a crate::ShallowGitSources<'a>>,
    pub(crate) fixed_nars: &'a FixedOutputNars<'a>,
    pub(crate) public_go_proxy: Option<&'a PublicGoProxy>,
    pub(crate) sandboxed: bool,
    pub(crate) cores: Option<u32>,
    pub(crate) max_jobs: Option<MaxJobs>,
    /// See [ClosureOptions::with_fixed_builders].
    pub(crate) fixed_builders: FixedBuilders,
    /// What the receipt to replay lists as fetched. None is fetched again.
    pub(crate) recorded: &'a [FetchedOutput],
    /// See [PlanOptions::with_signed_store].
    pub(crate) signed_store: Option<&'a Path>,
    /// See [PlanOptions::with_shared_inputs].
    pub(crate) shared_inputs: Option<&'a Path>,
    /// See [PlanOptions::with_present_sources].
    pub(crate) present: bool,
    /// See [PlanOptions::with_earlier_builds].
    pub(crate) earlier: Option<&'a EarlierBuilds>,
    /// See [PlanOptions::with_checked_objects]. None for a build.
    pub(crate) restoring: Option<&'a CheckedObjects>,
    /// See [PlanOptions::with_refusal_flag].
    pub(crate) refusal: Option<&'a AtomicBool>,
}

impl<'a> FixedOutputNars<'a> {
    /// Key the archives by their full output paths. Set the aggregate byte
    /// budget for this operation and bound any reads before collecting these
    /// slices. Individual archives are also limited to [LargeSource::MAX_NAR].
    pub fn new(
        archives: BTreeMap<String, &'a [u8]>,
        mut remaining_bytes: usize,
    ) -> Result<Self, BuildError> {
        for (path, nar) in &archives {
            store_name(path)?;
            if nar.len() > LargeSource::MAX_NAR {
                return Err(Invalid(format!("fixed output NAR is too large: {path}")));
            }
            remaining_bytes = remaining_bytes.checked_sub(nar.len()).ok_or_else(|| {
                Invalid(format!(
                    "fixed output NARs exceed the byte budget at {path}"
                ))
            })?;
        }
        Ok(Self(archives))
    }
}

/// A derivation output installed from the binary cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CachedOutput {
    /// The full `.drv` store path.
    pub drv: String,
    pub output: String,
    pub store_path: String,
}

/// A fixed output downloaded and checked against its pinned hash, by this
/// execution or an earlier one that shared the [crate::BuildCache].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchedOutput {
    /// The full `.drv` store path of the derivation this plan realized the
    /// output for. When the bytes come from an earlier execution's download,
    /// that may have been a sibling with the same output path and other URLs.
    /// The output itself is the same, as it is pinned by its hash.
    pub drv: String,
    pub store_path: String,
    /// The NAR hash of the checked output.
    pub nar_hash: String,
}

/// A derivation output built locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalBuild {
    /// The full `.drv` store path.
    pub drv: String,
    pub output: String,
    pub store_path: String,
    /// See [crate::StorePlan::recipe_id].
    pub recipe_id: String,
    /// The NAR hash of the local output. It is not an upstream identity.
    pub nar_hash: String,
}

/// Where a relocated object came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Origin {
    /// Verified through the signed cache, even if also supplied locally.
    Cache,
    /// An uncached fixed output, downloaded and checked against its hash.
    Fetched,
    /// A caller-supplied NAR bound by its recursive store identity.
    LocalSource,
    /// Built locally by the recipe with this ID.
    Built { recipe_id: String },
}

/// The result of [ClosurePlan::execute_in_system_store_trusted]: the
/// package in the user's system store, where nothing is relocated.
#[derive(Debug)]
pub struct SystemReport {
    /// The package output and its runtime closure, the package output
    /// first, each at its original store path.
    pub objects: Vec<LocalObject>,
    /// As in [ClosureReport].
    pub origins: BTreeMap<String, Origin>,
    pub cached: Vec<CachedOutput>,
    pub fetched: Vec<FetchedOutput>,
    pub built: Vec<LocalBuild>,
}

impl SystemReport {
    /// A caller root for each object the report keeps. Outputs built or
    /// fetched here are local outputs, which GC removes once nothing roots
    /// them if the system store has a GC registry. Pass these to
    /// [jdix_store::gc::Registry::reclaim] for as long as the package is
    /// installed, as for an install receipt.
    pub fn roots(&self) -> Vec<jdix_store::gc::Root<'_>> {
        system::roots(&self.objects)
    }
}

/// The result of [ClosurePlan::execute_trusted].
#[derive(Debug)]
pub struct ClosureReport {
    /// The package output and its runtime closure in the private prefix,
    /// the package output first.
    pub relocation: jdix_relocate::Report,
    /// The origin of every relocated object, by original store path.
    pub origins: BTreeMap<String, Origin>,
    /// Every derivation output installed from the cache: those planned, then
    /// any planned fetch that reused a [crate::BuildCache] receipt from a binary cache.
    pub cached: Vec<CachedOutput>,
    /// Every planned fetch whose bytes were downloaded, before its consumers.
    pub fetched: Vec<FetchedOutput>,
    /// Every derivation output built locally, dependencies first. An output
    /// the cache had is not listed even if its derivation was built.
    pub built: Vec<LocalBuild>,
}

impl ClosurePlan {
    /// Walk `closure` from the package. Each needed derivation output whose
    /// narinfo the cache has is installed into `store` with
    /// [Client::install_verbatim], which checks signatures and NAR hashes,
    /// along with its runtime closure. Inputs of a derivation whose needed outputs are
    /// all cached are never looked up. The remaining derivations, which
    /// always include the package itself, form the build graph, where each
    /// one builds all of its outputs. As in Nix, outputs the cache has are
    /// installed even then, and the build keeps them in place of its own
    /// copies once it has checked that both have the same store path. Their
    /// sources must be in the cache unless supplied via [ClosureOptions::with_sources].
    /// An uncached fixed output joins the graph to be downloaded by
    /// [crate::Fetcher] at execution. Its builder does not run, unless
    /// [ClosureOptions::with_fixed_builders] allows that and nothing else in the
    /// closure can fetch the output, so its inputs are not looked up, apart from a `mirror://` URL's mirrors list, which
    /// must be in the cache. Builds see `/bin/sh` as the shell of the
    /// package's `stdenv`, like Nix's `sandbox-paths`. The shell must be in
    /// the closure and the cache. On macOS, where Seatbelt cannot place it
    /// there, builds use the host's `/bin/sh`, as Nix's Darwin sandbox does.
    ///
    /// `output` names the package output to relocate later, by default the
    /// closure's [FlakeClosure::output_name], which a package whose
    /// `outputName` is not a string or throws lacks. `store` and `builds` must be existing, canonical,
    /// private directories. Dedicate `store` to verbatim objects. `fetch`
    /// gets cache keys as for [Client::install]. It must return [io::ErrorKind::NotFound] only for
    /// a key the cache definitely does not have, such as an HTTP 404. A
    /// missing narinfo for a needed output means "build it". Any other
    /// failure, a missing reference of a cached object, or a failed
    /// verification stops planning.
    ///
    /// Pass [ClosureOptions] to supply caller-authenticated source NARs,
    /// recursive fixed-output NARs, or explicit public Go module approvals.
    ///
    /// An uncached fixed output that no derivation with its output path can
    /// fetch, because none has a supported `fetchurl` or `fetchzip` (with any
    /// mirrors list cached), uncached sources, content-addressed and dynamic
    /// outputs and the other limits of [BuildGraph] fail with
    /// [BuildError::Unsupported] before any builder runs.
    pub fn new<R: Read>(
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: ClosureOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let empty_fixed = FixedOutputNars::default();
        Self::for_goal(
            closure,
            Goal::Package(output),
            client,
            dirs.as_tuple(),
            LocalInputs {
                sources: Cow::Owned(options.source_nars()),
                git: None,
                fixed_nars: options.fixed_nars.unwrap_or(&empty_fixed),
                public_go_proxy: options.public_go_proxy,
                sandboxed: !options.without_sandbox,
                cores: options.cores,
                max_jobs: options.max_jobs,
                fixed_builders: options.fixed_builders,
                recorded: &[],
                signed_store: None,
                shared_inputs: None,
                present: false,
                earlier: None,
                restoring: None,
                refusal: None,
            },
            fetch,
        )
    }

    pub(crate) fn for_goal<R: Read>(
        closure: &FlakeClosure,
        goal: Goal<'_>,
        client: &Client,
        directories: (&Path, &Path),
        inputs: LocalInputs<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::for_goal_with_transport(
            closure,
            goal,
            client,
            directories,
            inputs,
            Transport::new(fetch),
        )
    }

    pub(super) fn for_goal_with_transport(
        closure: &FlakeClosure,
        goal: Goal<'_>,
        client: &Client,
        directories: (&Path, &Path),
        inputs: LocalInputs<'_>,
        transport: impl CacheTransport,
    ) -> Result<Self, BuildError> {
        let LocalInputs {
            mut sources,
            git,
            fixed_nars,
            public_go_proxy,
            sandboxed,
            cores,
            max_jobs,
            fixed_builders,
            recorded,
            signed_store,
            shared_inputs,
            present,
            earlier,
            restoring,
            refusal,
        } = inputs;
        for path in sources.keys() {
            if !closure.sources.contains(path)
                || closure.derivations.contains_key(path)
                || closure.source_derivations.contains_key(path)
                || closure.generated_texts.contains_key(path)
            {
                return Err(Invalid(format!("undeclared local source {path}")));
            }
        }
        validate_imported_outputs(&closure.imported_outputs)?;
        let (store, builds) = directories;
        let system = store_dir(store)?;
        if !sandboxed {
            check_unsandboxed(system, matches!(goal, Goal::DevShell))?;
        }
        private_dir(builds)?;
        if let Some(signed) = signed_store
            && (system || store_dir(signed)?)
        {
            return Err(Invalid("the system store holds every object itself".into()));
        }
        if shared_inputs.is_some_and(|shared| system || is_system_store(shared)) {
            return Err(Invalid("the system store holds every input itself".into()));
        }
        let output = match goal {
            Goal::Package(output) => {
                let Some(output) = output.or(closure.output_name.as_deref()) else {
                    return Err(Unsupported(format!(
                        "{}: outputName is not a string, so name the output to relocate",
                        closure.attribute
                    )));
                };
                Some(output)
            }
            Goal::DevShell => {
                // Reject a shell that could never run before building
                // anything for it.
                crate::derivation::DevShellPlan::preflight(closure)?;
                None
            }
        };
        let root = closure.drv_path.as_str();
        let derivations = Derivations::new(closure)?;
        validate_source_derivations(closure, &derivations.edges)?;
        validate_generated_texts(closure)?;
        for path in fixed_nars.0.keys() {
            if !derivations.order.iter().any(|drv| {
                derivations.is_fixed(drv)
                    && derivations.output(drv, "out").is_ok_and(|out| out == path)
            }) {
                return Err(Invalid(format!("undeclared fixed output NAR {path}")));
            }
        }
        let recorded = Recorded {
            drvs: recorded.iter().map(|output| base(&output.drv)).collect(),
            known: match fixed_builders {
                FixedBuilders::Refuse => Known::Earlier,
                _ => Known::All,
            },
        };
        let expected = pins::Expected::new(closure, output);
        let client = expected.client(closure, client);
        let checked = restoring.map(CheckedObjects::take).unwrap_or_default();
        let failures = checked.failures;
        let mut cache = Cache {
            expected,
            refused: BTreeMap::new(),
            refusal,
            client: &client,
            store,
            signed_store: signed_store.unwrap_or(store),
            shared: shared_inputs.map(|store| (store, BTreeSet::new())),
            present,
            transport,
            objects: BTreeMap::new(),
            verified: checked.signed,
            inputs: restoring.map(|_| checked.shared),
        };

        // Parents come first, so every consumer has added the outputs it
        // needs before a derivation is decided. A development shell is never
        // built, so its inputs are the roots.
        let mut wanted: BTreeMap<&str, BTreeSet<&str>> = match output {
            Some(output) => BTreeMap::from([(root, [output].into())]),
            None => {
                let edges = &derivations.edges[root];
                if let Some(input) = &edges.dynamic {
                    return Err(Unsupported(format!(
                        "development shell {root} requires dynamic outputs of {input}"
                    )));
                }
                edges
                    .drvs
                    .iter()
                    .map(|(drv, names)| (drv.as_str(), names.iter().map(String::as_str).collect()))
                    .collect()
            }
        };
        let mut cached = Vec::new();
        let mut seen_cached: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut local: Vec<&str> = Vec::new();
        let mut seen_local: BTreeSet<&str> = BTreeSet::new();
        // Uncached fixed outputs, with the mirrors list each one reads, or
        // why its fetcher is unsupported. A sibling with the same output may
        // still be fetchable, so that is decided per output path below.
        let mut fixed: BTreeMap<&str, Result<Download, Refusal>> = BTreeMap::new();
        // Fixed outputs whose own builder runs, by base name.
        let mut run = BTreeSet::new();
        let mut supplied = BTreeMap::new();
        let mut required_sources = BTreeSet::new();
        let mut bindings = BTreeMap::new();
        // The chosen derivation per fixed output path, so a source bound for
        // another build cannot change BuildGraph's choice and unused siblings
        // never force the src derivations they read to be planned.
        let mut preferred = BTreeSet::new();
        let mut chosen_outs: BTreeMap<&str, &str> = BTreeMap::new();
        let mut inline_mirrors = InlineMirrors::new();
        let mut fetchable = Siblings::new(
            &derivations,
            fixed_nars,
            git,
            public_go_proxy,
            Present::new(recorded, earlier),
        );
        loop {
            let mut found_paths: Vec<(&str, &str, &str)> = Vec::new();
            for &drv in derivations.order.iter().rev() {
                let Some(outputs) = wanted.remove(drv) else {
                    continue;
                };
                let mut paths = Vec::new();
                for &name in &outputs {
                    paths.push((name, derivations.output(drv, name)?));
                }
                let mut found = Vec::new();
                for (name, path) in &paths {
                    if cache.probe(path)? {
                        found.push((*name, *path));
                    }
                }
                let substitutable = found.len() == paths.len();
                // A fixed output has only `out`, so a miss is never partial.
                if !substitutable && !derivations.is_fixed(drv) {
                    derivations.check_buildable(drv).map_err(|err| match err {
                        Unsupported(reason) => Unsupported(cache.explain(reason)),
                        err => err,
                    })?;
                }
                for (name, path) in found {
                    if seen_cached.insert((drv, name)) {
                        found_paths.push((drv, name, path));
                        cached.push(CachedOutput {
                            drv: drv.to_owned(),
                            output: name.to_owned(),
                            store_path: path.to_owned(),
                        });
                    }
                }
                if substitutable || !seen_local.insert(drv) {
                    continue;
                }
                // Only a definite miss reaches here. Fetch the pinned output
                // instead of running its builder, so its inputs are not needed.
                if derivations.is_fixed(drv) {
                    let declared = derivations.output(drv, "out")?;
                    if let Some(&nar) = fixed_nars.0.get(declared) {
                        if outputs.len() != 1 || !outputs.contains("out") {
                            return Err(Invalid(format!(
                                "{drv}: expected only the fixed out output"
                            )));
                        }
                        let json = serde_json::to_string(&closure.derivations[drv].json)?;
                        let hash = supplied_nar_hash(base(drv), &json, declared)?;
                        if supplied
                            .insert(declared, (hash, nar))
                            .is_some_and(|(other, _)| other != hash)
                        {
                            return Err(Invalid(format!(
                                "conflicting fixed output digests for {declared}"
                            )));
                        }
                        continue;
                    }
                    // Only an unsupported fetcher can be left to a sibling with
                    // the same output path.
                    fixed.insert(drv, fetchable.recipe(drv)?);
                    local.push(drv);
                    continue;
                }
                for (input, names) in &derivations.edges[drv].drvs {
                    wanted
                        .entry(input.as_str())
                        .or_default()
                        .extend(names.iter().map(String::as_str));
                }
                local.push(drv);
            }
            loop {
                let paths: Vec<&str> = found_paths.iter().map(|(_, _, path)| *path).collect();
                let Err(err) = cache.install_many_or_each(&paths) else {
                    break;
                };
                // What needs a wrong fixed output is built like any other miss.
                let (refused, rest): (Vec<_>, Vec<_>) = found_paths
                    .into_iter()
                    .partition(|(_, _, path)| cache.refused.contains_key(*path));
                if refused.is_empty() {
                    return Err(err);
                }
                for (drv, name, path) in refused {
                    seen_cached.remove(&(drv, name));
                    cached.retain(|output| output.drv != drv || output.store_path != path);
                    wanted.entry(drv).or_default().insert(name);
                }
                found_paths = rest;
            }
            if !wanted.is_empty() {
                continue;
            }
            // Before anything can use what was asked for.
            if let Some(output) = output
                && derivations.is_fixed(root)
                && let Some(object) = cache.objects.get(derivations.output(root, output)?)
            {
                check_cached_pin(root, &closure.derivations[root].json, object)?;
            }

            // Derivations with the same fixed output path are fetched once. Pick
            // the first, by .drv path and with fallbacks last, with a supported
            // fetcher and a URL it may download, after expanding mirror:// URLs
            // with a cached mirrors list. Only the chosen sibling expands the
            // `src` input derivation it reads into `wanted`. That can reveal
            // siblings, so an output that none can fetch yet stays open until
            // nothing else is wanted.
            let mut by_out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for &drv in fixed.keys() {
                let out_path = derivations.output(drv, "out")?;
                if !chosen_outs.contains_key(out_path) {
                    by_out.entry(out_path).or_default().push(drv);
                }
            }
            if by_out.is_empty() {
                break;
            }
            let mut refused = None;
            let mut started = Vec::new();
            fetchable.retry();
            for (&out_path, siblings) in &by_out {
                // A fallback recipe only if no other sibling works, and prefer
                // direct fetchers over siblings that read a lockfile from
                // extra inputs.
                let mut siblings = siblings.clone();
                siblings.sort_by_key(|drv| {
                    (
                        matches!(&fixed[drv], Ok(d) if d.fallback()),
                        matches!(&fixed[drv], Ok(d) if d.sources().next().is_some()),
                    )
                });
                if fetchable.runs_builders() {
                    // Any other derivation that the package needs with this
                    // output may have a native fetcher, which comes first. The
                    // builder may even depend on it.
                    let mut others = derivations.with_fixed_output(out_path);
                    others.retain(|drv| !fixed.contains_key(drv));
                    if !others.is_empty() {
                        for drv in others {
                            wanted.entry(drv).or_default().insert("out");
                        }
                        continue;
                    }
                }
                let mut reason = None;
                let mut chosen: Option<(&str, _)> = None;
                let state = PlanState {
                    supplied: &supplied,
                    needed: &fixed,
                    chosen: &chosen_outs,
                    by_out: &by_out,
                };
                for drv in siblings {
                    match fetchable.check(drv, &state, &mut sources, &mut cache)? {
                        Ok(reads) if reads.builder => {
                            // A native fetcher may follow. Of two builders, the
                            // one that the other needs has to run.
                            if chosen
                                .as_ref()
                                .is_none_or(|&(other, _)| derivations.needs(other, drv))
                            {
                                chosen = Some((drv, reads));
                            }
                        }
                        Ok(reads) => {
                            chosen = Some((drv, reads));
                            break;
                        }
                        Err(e) => {
                            reason.get_or_insert(e);
                        }
                    }
                }
                let Some((drv, reads)) = chosen else {
                    refused = refused.or(reason);
                    continue;
                };
                if reads.builder {
                    started.push(drv);
                }
                if let Some(list) = &reads.mirrors {
                    let path = format!("{STORE}{}", list.name);
                    match list.origin {
                        MirrorOrigin::LocalSource => {
                            required_sources.insert(path.clone());
                            bindings.insert(list.input.clone(), path);
                        }
                        MirrorOrigin::Cached => {
                            if let Input::Output { drv, output } = &list.input {
                                let full_drv = format!("{STORE}{drv}");
                                if !cached.iter().any(|c| {
                                    c.drv == full_drv && c.output == *output && c.store_path == path
                                }) {
                                    cached.push(CachedOutput {
                                        drv: full_drv,
                                        output: output.clone(),
                                        store_path: path.clone(),
                                    });
                                }
                            }
                            bindings.insert(list.input.clone(), path);
                        }
                        MirrorOrigin::Inline => {
                            inline_mirrors
                                .insert(list.input.clone(), (list.name.clone(), list.text.clone()));
                        }
                    }
                }
                for &(src_drv, output) in &reads.outputs {
                    wanted.entry(src_drv).or_default().insert(output);
                }
                preferred.insert(base(drv).to_owned());
                chosen_outs.insert(out_path, drv);
            }
            for drv in started {
                // Before anything is installed for it. A replay starts none.
                if fixed_builders != FixedBuilders::Replay {
                    let json = serde_json::to_string(&closure.derivations[drv].json)?;
                    check_fixed_builder(drv, base(drv), &json)?;
                }
                // From here on this is a build like any other.
                fixed.remove(drv);
                run.insert(base(drv).to_owned());
                for (input, names) in &derivations.edges[drv].drvs {
                    wanted
                        .entry(input.as_str())
                        .or_default()
                        .extend(names.iter().map(String::as_str));
                }
            }
            if wanted.is_empty() {
                match refused {
                    // Everything a native fetcher can do is planned, so
                    // builders may now provide the rest.
                    Some(_)
                        if fixed_builders != FixedBuilders::Refuse
                            && !fetchable.runs_builders() =>
                    {
                        fetchable.run_builders();
                    }
                    Some(reason) => return Err(Unsupported(cache.explain(reason))),
                    None => break,
                }
            }
        }

        // The outputs to take from earlier builds, by base name.
        let (recorded, reuse, damaged) = fetchable.present.into_parts();

        let store_path = match output {
            Some(output) => derivations.output(root, output)?.to_owned(),
            None => String::new(),
        };
        if output.is_none() {
            for src in &derivations.edges[root].srcs {
                let path = format!("{STORE}{src}");
                if !closure.sources.contains(&path) {
                    return Err(Invalid(format!("undeclared shell source {path}")));
                }
            }
        }
        let shell_srcs: &[String] = match output {
            Some(_) => &[],
            None => &derivations.edges[root].srcs,
        };
        let fixed_srcs: Vec<&str> = fixed
            .iter()
            .filter(|(drv, _)| preferred.contains(base(drv)))
            .filter_map(|(_, res)| res.as_ref().ok())
            .flat_map(|download| download.sources())
            .filter_map(|input| match input {
                Input::Source(src) => Some(src.as_str()),
                Input::Output { .. } => None,
            })
            .collect();
        let SourceTexts {
            items: needed_texts,
            extra_sources,
        } = collect_source_texts(
            closure,
            &derivations.edges,
            local
                .iter()
                .filter(|&&drv| !fixed.contains_key(drv))
                .flat_map(|&drv| &derivations.edges[drv].srcs)
                .chain(shell_srcs)
                .map(String::as_str)
                .chain(fixed_srcs.iter().copied()),
        )?;
        // Only uncached, non-fixed builds, development shells, and
        // fixed outputs that read their `src` stage their source edges. Count a
        // shared Git path once, even if several builders or the shell need it.
        if let Some(trees) = git {
            let paths: BTreeSet<String> = local
                .iter()
                .filter(|&&drv| !fixed.contains_key(drv))
                .flat_map(|&drv| &derivations.edges[drv].srcs)
                .chain(shell_srcs)
                .map(|src| format!("{STORE}{src}"))
                .chain(fixed_srcs.iter().map(|src| format!("{STORE}{src}")))
                .chain(extra_sources.iter().map(|(_, path)| path.clone()))
                .filter(|path| {
                    !supplied.contains_key(path.as_str())
                        && !closure.derivations.contains_key(path)
                        && !closure.generated_texts.contains_key(path)
                })
                .collect();
            if !paths.is_empty() {
                trees.add_copies(sources.to_mut(), &paths)?;
            }
        }
        let mut cached_sources = Vec::new();
        // A development shell also mounts its own sources and runs stdenv's
        // shell, even when nothing is built.
        let shell_inputs = match output {
            Some(_) => None,
            None => {
                let edges = &derivations.edges[root];
                let mut paths = BTreeSet::new();
                for (drv, names) in &edges.drvs {
                    for name in names {
                        paths.insert(derivations.output(drv, name)?.to_owned());
                    }
                }
                for src in &edges.srcs {
                    let path = format!("{STORE}{src}");
                    if !closure.derivations.contains_key(&path)
                        && !closure.generated_texts.contains_key(&path)
                    {
                        cache.source(
                            &path,
                            root,
                            &sources,
                            &mut required_sources,
                            &mut cached_sources,
                        )?;
                    }
                    paths.insert(path);
                }
                let shell = derivations.shell(root)?;
                paths.insert(format!("{STORE}{}", object_name(&shell)?));
                Some(paths)
            }
        };
        let Some(&first) = local.first() else {
            for (owner, src_path) in &extra_sources {
                if !supplied.contains_key(src_path.as_str()) {
                    cache.source(
                        src_path,
                        owner,
                        &sources,
                        &mut required_sources,
                        &mut cached_sources,
                    )?;
                }
            }
            let shell = match output {
                Some(_) => None,
                None => Some(derivations.shell(root)?),
            };
            let mut local_sources = cache.finish_inputs(
                shell.as_deref(),
                cached_sources,
                required_sources,
                &sources,
            )?;
            cache.install_fixed_nars(supplied, &mut local_sources)?;
            cache.install_source_texts(
                &needed_texts,
                closure,
                &derivations.edges,
                &mut local_sources,
            )?;
            cache.keep_checked(restoring, failures);
            return Ok(Self {
                output: output.unwrap_or_default().to_owned(),
                store_path,
                objects: cache.objects,
                local_sources,
                shared_inputs: cache.shared.map(|(_, used)| used).unwrap_or_default(),
                cached,
                fetches: Vec::new(),
                reused: Vec::new(),
                damaged,
                refused: cache.refused,
                builds: Vec::new(),
                network_builds: Vec::new(),
                graph: None,
                public_go_proxy: None,
                shell_inputs,
                system,
                sandboxed,
            });
        };
        debug_assert!(output.is_none() || first == root);
        let building: BTreeSet<&str> = local.iter().copied().collect();
        let mut document = serde_json::Map::new();
        let sources = sources.as_ref();
        for &drv in &local {
            document.insert(base(drv).to_owned(), closure.derivations[drv].json.clone());
            if let Some(res) = fixed.get(drv) {
                if preferred.contains(base(drv))
                    && let Ok(download) = res
                {
                    for src_input in download.sources() {
                        match src_input {
                            Input::Source(src) => {
                                let path = format!("{STORE}{src}");
                                if !closure.derivations.contains_key(&path)
                                    && !closure.generated_texts.contains_key(&path)
                                    && !supplied.contains_key(path.as_str())
                                {
                                    cache.source(
                                        &path,
                                        drv,
                                        sources,
                                        &mut required_sources,
                                        &mut cached_sources,
                                    )?;
                                }
                                bindings.insert(Input::Source(src.clone()), path);
                            }
                            Input::Output {
                                drv: src_drv,
                                output: src_out,
                            } => {
                                let full_src_drv = format!("{STORE}{src_drv}");
                                if !building.contains(full_src_drv.as_str()) {
                                    bindings.insert(
                                        src_input.clone(),
                                        derivations.output(&full_src_drv, src_out)?.to_owned(),
                                    );
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let edges = &derivations.edges[drv];
            for src in &edges.srcs {
                let path = format!("{STORE}{src}");
                if !closure.derivations.contains_key(&path)
                    && !closure.generated_texts.contains_key(&path)
                    && !supplied.contains_key(path.as_str())
                {
                    cache.source(
                        &path,
                        drv,
                        sources,
                        &mut required_sources,
                        &mut cached_sources,
                    )?;
                }
                bindings.insert(Input::Source(src.clone()), path);
            }
            for (input, names) in &edges.drvs {
                if building.contains(input.as_str()) {
                    continue;
                }
                for name in names {
                    let edge = Input::Output {
                        drv: base(input).to_owned(),
                        output: name.clone(),
                    };
                    bindings.insert(edge, derivations.output(input, name)?.to_owned());
                }
            }
        }
        for (owner, src_path) in &extra_sources {
            if !supplied.contains_key(src_path.as_str()) {
                cache.source(
                    src_path,
                    owner,
                    sources,
                    &mut required_sources,
                    &mut cached_sources,
                )?;
            }
        }
        check_network_builds(sandboxed, !run.is_empty())?;
        // Only a sandboxed build or a development shell needs a shell.
        let shell = match needs_sandbox_shell(
            output.is_none(),
            sandboxed,
            local.iter().any(|drv| !fixed.contains_key(drv)),
        ) {
            true => Some(derivations.shell(root)?),
            false => None,
        };
        let mut local_sources =
            cache.finish_inputs(shell.as_deref(), cached_sources, required_sources, sources)?;
        cache.install_fixed_nars(supplied, &mut local_sources)?;
        cache.install_source_texts(
            &needed_texts,
            closure,
            &derivations.edges,
            &mut local_sources,
        )?;
        #[cfg(target_os = "linux")]
        let network = match run.is_empty() {
            true => None,
            false => {
                let helper = cache.network_helper(fixed_builders)?;
                // A replay starts no builder.
                (fixed_builders != FixedBuilders::Replay).then_some(helper)
            }
        };
        let sandbox_paths = shell
            .into_iter()
            .map(|shell| ("/bin/sh".to_owned(), shell))
            .collect();
        // Outputs of a local build that the cache already supplied, as needed
        // outputs or in the closure of any installed object (the shell and
        // sources included), stay valid. Bind them only once every input is
        // installed, so none enters the pool unbound.
        for &drv in local.iter().filter(|drv| !fixed.contains_key(*drv)) {
            for (name, path) in &closure.derivations[drv].outputs {
                if cache.objects.contains_key(path) {
                    let edge = Input::Output {
                        drv: base(drv).to_owned(),
                        output: name.clone(),
                    };
                    bindings.insert(edge, path.clone());
                    // One that came in another object's closure is cached too.
                    if !cached.iter().any(|c| c.store_path == *path) {
                        cached.push(CachedOutput {
                            drv: drv.to_owned(),
                            output: name.clone(),
                            store_path: path.clone(),
                        });
                    }
                }
            }
        }
        let inputs = StoreInputs {
            objects: cache.objects.values().cloned().collect(),
            bindings,
            sandbox_paths,
            cores,
        };
        let json = serde_json::to_vec(&serde_json::json!({
            "version": 4,
            "derivations": document,
        }))?;
        // A development shell's uncached inputs are the graph's roots.
        let roots: Vec<&str> = match output {
            Some(_) => vec![base(root)],
            None => derivations.edges[root]
                .drvs
                .keys()
                .filter(|drv| building.contains(drv.as_str()))
                .map(|drv| base(drv))
                .collect(),
        };
        let graph = BuildGraph::from_json_roots(
            &json,
            &roots,
            builds,
            &inputs,
            &preferred,
            (&run, &recorded),
            &inline_mirrors,
        )?
        .with_pinned_outputs(closure.imported_outputs.clone())?
        .with_earlier(reuse.clone())
        .with_input_addressed(input_addressed_outputs(closure));
        let graph = match max_jobs {
            Some(max_jobs) => graph.with_max_jobs(max_jobs),
            None => graph,
        };
        #[cfg(target_os = "linux")]
        let graph = graph.with_network(network);
        let network_builds = graph
            .order()
            .filter(|name| run.contains(*name))
            .map(|name| format!("{STORE}{name}"))
            .collect();
        let (fetches, builds): (Vec<_>, Vec<_>) = graph
            .order()
            .map(|name| format!("{STORE}{name}"))
            .partition(|drv| fixed.contains_key(drv.as_str()));
        let (reused, fetches) = fetches.into_iter().partition(|drv| {
            let out = derivations.output(drv, "out");
            out.is_ok_and(|out| reuse.contains_key(base(out)))
        });
        cache.keep_checked(restoring, failures);
        Ok(Self {
            output: output.unwrap_or_default().to_owned(),
            store_path,
            objects: cache.objects,
            local_sources,
            shared_inputs: cache.shared.map(|(_, used)| used).unwrap_or_default(),
            cached,
            fetches,
            reused,
            damaged,
            refused: cache.refused,
            builds,
            network_builds,
            graph: Some(graph),
            public_go_proxy: public_go_proxy.cloned(),
            shell_inputs,
            system,
            sandboxed,
        })
    }

    /// The package output to relocate.
    pub fn output(&self) -> &str {
        &self.output
    }

    /// The original store path of the requested package output.
    pub fn store_path(&self) -> &str {
        &self.store_path
    }

    /// Every needed derivation output found in the cache, parents first, then
    /// every other output of a locally built derivation that the cache
    /// supplied in another object's closure and the build keeps.
    pub fn cached(&self) -> &[CachedOutput] {
        &self.cached
    }

    /// The full `.drv` paths of uncached fixed outputs to download, in
    /// execution order. Derivations sharing one output path are listed once.
    pub fn fetches(&self) -> &[String] {
        &self.fetches
    }

    /// The full `.drv` paths of uncached fixed outputs to take from earlier
    /// builds, in execution order. See [PlanOptions::with_earlier_builds].
    pub fn reused(&self) -> &[String] {
        &self.reused
    }

    /// Outputs of earlier builds that this plan could have taken if they still
    /// had the pinned contents. They are left as they are, for the caller to
    /// report.
    pub fn damaged_downloads(&self) -> &[PathBuf] {
        &self.damaged
    }

    /// Fixed outputs whose signed metadata in the binary cache is not for what
    /// their derivation pins, and cached outputs that need such an object, by
    /// store path, with the reason. The plan gets them as if the cache did not
    /// have them, and the caller should say so.
    pub fn refused_from_cache(&self) -> &BTreeMap<String, String> {
        &self.refused
    }

    /// The full `.drv` paths to build in the sandbox, dependencies first and
    /// the package last. Empty when the package itself is cached.
    pub fn builds(&self) -> &[String] {
        &self.builds
    }

    /// Take over what `finished` has of [Self::builds]. See
    /// [RecordedPlan::take_finished].
    fn take_finished(
        &mut self,
        finished: &FinishedBuilds,
    ) -> Result<crate::BuildCache, BuildError> {
        let mut cache = crate::BuildCache::recording();
        if let Some(graph) = self.graph.as_ref().filter(|_| self.sandboxed) {
            let taken = graph.take_finished(finished, &mut cache)?;
            let left = |drv: &String| !taken.contains(base(drv));
            self.builds.retain(left);
            self.network_builds.retain(left);
        }
        Ok(cache)
    }

    /// Those of [Self::builds] whose builders have network access: fixed
    /// outputs that no native fetcher supports. Empty unless
    /// [ClosureOptions::with_fixed_builders] or
    /// [PlanOptions::with_fixed_builders] allows them.
    pub fn network_builds(&self) -> &[String] {
        &self.network_builds
    }

    /// Every installed object, including cached outputs, their runtime
    /// closures, sources of local builds and the sandbox shell.
    pub fn objects(&self) -> impl Iterator<Item = &LocalObject> {
        self.objects.values()
    }

    /// Those of [Self::objects] that a binary cache signed, which are the ones
    /// in the directory of [PlanOptions::with_signed_store].
    pub fn signed_objects(&self) -> impl Iterator<Item = &LocalObject> {
        self.objects
            .values()
            .filter(|object| !self.local_sources.contains(&object.store_path))
    }

    /// The store paths of those of [Self::objects] that are in the directory of
    /// [PlanOptions::with_shared_inputs].
    pub fn shared_inputs(&self) -> impl Iterator<Item = &str> {
        self.shared_inputs.iter().map(String::as_str)
    }

    /// Whether the plan's store is the user's system store, where every
    /// realized object ends up at its original path.
    pub fn in_system_store(&self) -> bool {
        self.system
    }

    /// Build without any sandbox, for a host where none can start and the
    /// container or machine is itself the isolation, such as Docker with its
    /// default profiles. Nothing turns this on but this call.
    ///
    /// Only Linux, and only with the system store at `/nix/store`: a build
    /// must see its inputs at their store paths, and for a private store only
    /// the sandbox can mount them there, so a private store refuses with
    /// [BuildError::Unsupported] naming `mise-pkg store system setup`. macOS
    /// needs no privileges for its sandbox and refuses too.
    ///
    /// Each builder then runs on the host as this user, with the host's
    /// files, network, users and `/bin/sh`, and its outputs go straight into
    /// `/nix/store`. It can change anything this user can, the whole system
    /// store included. Its environment is the derivation's alone, with
    /// `/build` replaced by a fresh private build directory. Every build
    /// prints a warning to stderr. An output's store path must be empty
    /// before its build, which claims it (see
    /// [jdix_store::system::SystemStore::claim]). If this process is
    /// killed, the claim and the build directory stay locked only while some
    /// process keeps the descriptors the builder received; one that closed
    /// them is not tracked, in its process group or not, and the next build
    /// and sweep may remove what it is still writing. When a builder exits,
    /// its process group and every process sharing those locks are killed
    /// before the claim is released; a store operation that merely opens a
    /// claim's marker is left alone. Older programs that write to the store without checking
    /// claims must not run meanwhile. Until the audit passes
    /// and realization imports it by its NAR hash, the output is held in the
    /// build directory, never at its store path. A failed build removes what
    /// it wrote there, and the next claim removes what a killed one left.
    /// An input the store lacks, such as a local output, is likewise copied
    /// to its store path under a claim for that build alone and removed
    /// when it ends, so no input stays in the store.
    /// Unsandboxed builds have their own recipe IDs, so a sandboxed plan
    /// never reuses their outputs.
    /// Development shells, sandboxed apps and Go vendoring still need the
    /// sandbox: a [Self::for_dev_shell] plan refuses, so its input builders
    /// always run in the sandbox. A plan with [Self::network_builds] refuses
    /// too: their hash is only checked once they have run.
    pub fn without_sandbox(mut self) -> Result<Self, BuildError> {
        check_unsandboxed(self.system, self.shell_inputs.is_some())?;
        check_network_builds(false, !self.network_builds.is_empty())?;
        self.sandboxed = false;
        Ok(self)
    }

    /// Whether builds run in the sandbox, see [Self::without_sandbox].
    pub fn is_sandboxed(&self) -> bool {
        self.sandboxed
    }

    fn relocate(
        &self,
        closure: &[LocalObject],
        cached: Vec<CachedOutput>,
        fetched: Vec<FetchedOutput>,
        built: Vec<LocalBuild>,
        output: &Path,
        prefix: &Path,
    ) -> Result<ClosureReport, BuildError> {
        let relocation = relocate_objects(closure, output, prefix)?;
        let origins = self.origins(closure, &fetched, &built);
        Ok(ClosureReport {
            relocation,
            origins,
            cached,
            fetched,
            built,
        })
    }

    /// The report for a closure already at its original paths in the
    /// system store, with nothing relocated.
    pub(super) fn system_report(&self, result: Realization) -> Result<SystemReport, BuildError> {
        if !self.system {
            return Err(Invalid("the plan's store is not the system store".into()));
        }
        if let Some(object) = result
            .closure
            .iter()
            .find(|object| object.path.as_os_str() != object.store_path.as_str())
        {
            return Err(Invalid(format!(
                "{} is not at its store path",
                object.store_path
            )));
        }
        let origins = self.origins(&result.closure, &result.fetched, &result.built);
        Ok(SystemReport {
            objects: result.closure,
            origins,
            cached: result.cached,
            fetched: result.fetched,
            built: result.built,
        })
    }

    fn origins(
        &self,
        closure: &[LocalObject],
        fetched: &[FetchedOutput],
        built: &[LocalBuild],
    ) -> BTreeMap<String, Origin> {
        closure
            .iter()
            .map(|object| {
                let path = &object.store_path;
                let origin = match built.iter().find(|b| b.store_path == *path) {
                    Some(build) => Origin::Built {
                        recipe_id: build.recipe_id.clone(),
                    },
                    None if fetched.iter().any(|f| f.store_path == *path) => Origin::Fetched,
                    None if self.local_sources.contains(path) => Origin::LocalSource,
                    None => Origin::Cache,
                };
                (object.store_path.clone(), origin)
            })
            .collect()
    }

    /// The cached package output first, then every object it reaches.
    fn runtime_closure(&self) -> Result<Vec<LocalObject>, BuildError> {
        let mut pending = vec![self.store_path.as_str()];
        let mut seen = BTreeSet::new();
        let mut closure = Vec::new();
        while let Some(path) = pending.pop() {
            if !seen.insert(path) {
                continue;
            }
            let object = self
                .objects
                .get(path)
                .ok_or_else(|| Invalid(format!("missing closure object {path}")))?;
            pending.extend(object.references.iter().map(String::as_str));
            closure.push(object.clone());
        }
        Ok(closure)
    }
}

/// The contents of a canonical NAR holding one regular file, executable or
/// not, as a local mirrors list. Anything else is `None`. Installing the list
/// checks its store identity afterwards.
fn local_file(mut nar: &[u8]) -> Option<&[u8]> {
    fn token<'n>(nar: &mut &'n [u8]) -> Option<&'n [u8]> {
        let (len, rest) = nar.split_first_chunk::<8>()?;
        let len = usize::try_from(u64::from_le_bytes(*len)).ok()?;
        let padded = len.checked_next_multiple_of(8)?;
        let (bytes, rest) = rest.split_at_checked(padded)?;
        let (value, padding) = bytes.split_at(len);
        if padding.iter().any(|&b| b != 0) {
            return None;
        }
        *nar = rest;
        Some(value)
    }
    for expected in [b"nix-archive-1".as_slice(), b"(", b"type", b"regular"] {
        (token(&mut nar)? == expected).then_some(())?;
    }
    let mut key = token(&mut nar)?;
    if key == b"executable" {
        token(&mut nar)?.is_empty().then_some(())?;
        key = token(&mut nar)?;
    }
    (key == b"contents").then_some(())?;
    let contents = token(&mut nar)?;
    (token(&mut nar)? == b")" && nar.is_empty()).then_some(contents)
}

/// Base names of the outputs of input-addressed derivations. The others carry
/// a hash of their contents instead of only a path.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn input_addressed_outputs(closure: &FlakeClosure) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for node in closure.derivations.values() {
        let Some(outputs) = node.json["outputs"].as_object() else {
            continue;
        };
        for (name, path) in &node.outputs {
            let only_path = outputs.get(name).and_then(Value::as_object);
            if only_path.is_some_and(|o| o.len() == 1 && o.contains_key("path")) {
                names.insert(base(path).to_owned());
            }
        }
    }
    names
}

fn base(path: &str) -> &str {
    path.strip_prefix(STORE).unwrap_or(path)
}

/// The store object an absolute store path is inside.
fn object_name(path: &str) -> Result<&str, BuildError> {
    path.strip_prefix(STORE)
        .and_then(|rest| rest.split('/').next())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Invalid(format!("expected a store path: {path}")))
}

/// Input edges of one derivation, with full `.drv` paths.
#[derive(Default)]
struct Edges {
    drvs: BTreeMap<String, Vec<String>>,
    srcs: Vec<String>,
    /// The first input with dynamic outputs. Only a local build rejects it.
    dynamic: Option<String>,
}

struct Derivations<'a> {
    closure: &'a FlakeClosure,
    edges: BTreeMap<&'a str, Edges>,
    /// Every derivation reachable from the package, in postorder.
    order: Vec<&'a str>,
}

impl<'a> Derivations<'a> {
    fn new(closure: &'a FlakeClosure) -> Result<Self, BuildError> {
        let mut edges = BTreeMap::new();
        for (path, drv) in &closure.derivations {
            edges.insert(path.as_str(), parse_edges(path, &drv.json)?);
        }
        let root = closure.drv_path.as_str();
        if !edges.contains_key(root) {
            return Err(Invalid(format!("closure lacks its package {root}")));
        }
        // Iterative postorder, so deep bootstrap chains cannot overflow.
        let mut pending = vec![(root, false)];
        let mut state: BTreeMap<&str, bool> = BTreeMap::new();
        let mut order = Vec::new();
        while let Some((drv, finished)) = pending.pop() {
            if finished {
                state.insert(drv, true);
                order.push(drv);
                continue;
            }
            match state.get(drv) {
                Some(true) => continue,
                Some(false) => return Err(Invalid(format!("cycle at {drv}"))),
                None => {}
            }
            state.insert(drv, false);
            pending.push((drv, true));
            for input in edges[drv].drvs.keys() {
                let (key, _) = edges
                    .get_key_value(input.as_str())
                    .ok_or_else(|| Invalid(format!("closure lacks {input}, an input of {drv}")))?;
                if state.get(key) != Some(&true) {
                    pending.push((key, false));
                }
            }
        }
        Ok(Self {
            closure,
            edges,
            order,
        })
    }

    /// How to download the fixed output of a derivation the cache lacks, or
    /// why its fetcher is unsupported. [BuildGraph] parses every fixed
    /// derivation, so one it cannot parse is an error.
    fn recipe(
        &self,
        drv: &str,
        public_go_proxy: Option<&PublicGoProxy>,
        recorded: &Recorded<'_>,
    ) -> Result<Result<Download, Refusal>, BuildError> {
        let json = serde_json::to_string(&self.closure.derivations[drv].json)?;
        let declared = self.output(drv, "out")?;
        let mut input_outputs = BTreeMap::new();
        for (input_drv, names) in &self.edges[drv].drvs {
            for name in names {
                let path = self.output(input_drv, name)?;
                input_outputs.insert(
                    Input::Output {
                        drv: base(input_drv).to_owned(),
                        output: name.clone(),
                    },
                    store_name(path)?.to_owned(),
                );
            }
        }
        let proxy = public_go_proxy.filter(|policy| policy.permits_derivation(drv));
        let uncached = |reason| format!("{drv} is not in the binary cache: {reason}");
        let recorded = recorded.get(base(drv));
        match fetch_input(base(drv), &json, declared, &input_outputs, proxy, recorded) {
            Ok(recipe) => Ok(recipe.map_err(|refusal| Refusal {
                reason: uncached(refusal.reason),
                ..refusal
            })),
            Err(Unsupported(reason)) => Err(Unsupported(uncached(reason))),
            Err(e) => Err(e),
        }
    }

    fn output(&self, drv: &str, name: &str) -> Result<&'a str, BuildError> {
        self.closure.derivations[drv]
            .outputs
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| Invalid(format!("{drv} has no output {name}")))
    }

    /// Whether any output of `drv` is pinned by a hash.
    fn is_fixed(&self, drv: &str) -> bool {
        is_fixed_json(&self.closure.derivations[drv].json)
    }

    /// The fixed-output derivations with the output `path` that the package
    /// needs. Others of the closure are never planned.
    fn with_fixed_output(&self, path: &str) -> Vec<&'a str> {
        let order = self.order.iter().copied();
        order
            .filter(|&drv| {
                let outputs = &self.closure.derivations[drv].outputs;
                outputs.values().any(|output| output == path) && self.is_fixed(drv)
            })
            .collect()
    }

    /// Whether `drv` depends on `input`, directly or not.
    fn needs(&self, drv: &str, input: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut pending = vec![drv];
        while let Some(drv) = pending.pop() {
            for next in self.edges[drv].drvs.keys() {
                if next == input {
                    return true;
                }
                if seen.insert(next.as_str()) {
                    pending.push(next);
                }
            }
        }
        false
    }

    /// Whether the builder of the fixed output `drv` can run, or why not.
    fn check_fixed_builder(&self, drv: &str) -> Result<(), String> {
        if let Some(input) = &self.edges[drv].dynamic {
            return Err(format!("{drv} uses dynamic outputs of {input}"));
        }
        serde_json::to_string(&self.closure.derivations[drv].json)
            .map_err(BuildError::from)
            .and_then(|json| validate_fixed_build_json(base(drv), &json))
            .map_err(|error| format!("{drv}: its builder cannot run: {error}"))
    }

    /// Reject what the executor cannot build with a clear reason, before
    /// anything is built.
    fn check_buildable(&self, drv: &str) -> Result<(), BuildError> {
        if let Some(input) = &self.edges[drv].dynamic {
            return Err(Unsupported(format!(
                "{drv} uses dynamic outputs of {input} and is not in the binary cache"
            )));
        }
        let json = &self.closure.derivations[drv].json;
        let outputs = json.get("outputs").and_then(Value::as_object);
        if outputs.is_some_and(|o| o.values().any(|o| o.get("path").is_none())) {
            return Err(Unsupported(format!("content-addressed derivation {drv}")));
        }
        Ok(())
    }

    /// The shell nixpkgs' stdenv builds with: the `shell` of the derivation
    /// whose output is the package's `stdenv`. A stdenv written as a plain
    /// file, such as numtide/devshell's `naked-stdenv`, has no shell of its
    /// own, so the stdenv that built it provides one.
    fn shell(&self, root: &str) -> Result<String, BuildError> {
        let missing = || {
            Unsupported(format!(
                "no /bin/sh for the sandbox: {root} names no stdenv with a shell in its closure"
            ))
        };
        // Structured attributes keep these out of the environment.
        let attr = |drv: &str, key: &str| {
            let json = &self.closure.derivations[drv].json;
            json.get("structuredAttrs")
                .or_else(|| json.get("env"))?
                .get(key)?
                .as_str()
        };
        let mut stdenv = attr(root, "stdenv").ok_or_else(missing)?;
        let mut seen = BTreeSet::new();
        let shell = loop {
            let drv = self
                .order
                .iter()
                .find(|drv| {
                    self.closure.derivations[**drv]
                        .outputs
                        .values()
                        .any(|path| path == stdenv)
                })
                .ok_or_else(missing)?;
            if let Some(shell) = attr(drv, "shell") {
                break shell;
            }
            if !seen.insert(*drv) {
                return Err(missing());
            }
            stdenv = attr(drv, "stdenv").ok_or_else(missing)?;
        };
        let object = format!("{STORE}{}", object_name(shell)?);
        let provided = self.closure.sources.contains(&object)
            || self
                .closure
                .derivations
                .values()
                .any(|drv| drv.outputs.values().any(|path| *path == object));
        if !provided {
            return Err(Invalid(format!(
                "sandbox /bin/sh: {shell} is not in the closure"
            )));
        }
        Ok(shell.to_owned())
    }
}

pub(crate) fn dev_shell(closure: &FlakeClosure) -> Result<String, BuildError> {
    let graph = Derivations::new(closure)?;
    graph.shell(&closure.drv_path)
}

fn parse_edges(path: &str, json: &Value) -> Result<Edges, BuildError> {
    let malformed = || Invalid(format!("malformed inputs in {path}"));
    let Some(inputs) = json.get("inputs") else {
        return Ok(Edges::default());
    };
    let mut edges = Edges::default();
    for src in inputs
        .get("srcs")
        .and_then(Value::as_array)
        .ok_or_else(malformed)?
    {
        edges
            .srcs
            .push(src.as_str().ok_or_else(malformed)?.to_owned());
    }
    for (input, dependency) in inputs
        .get("drvs")
        .and_then(Value::as_object)
        .ok_or_else(malformed)?
    {
        if dependency
            .get("dynamicOutputs")
            .and_then(Value::as_object)
            .is_some_and(|d| !d.is_empty())
        {
            edges.dynamic.get_or_insert_with(|| input.clone());
        }
        let mut names = Vec::new();
        for name in dependency
            .get("outputs")
            .and_then(Value::as_array)
            .ok_or_else(malformed)?
        {
            names.push(name.as_str().ok_or_else(malformed)?.to_owned());
        }
        edges.drvs.insert(format!("{STORE}{input}"), names);
    }
    Ok(edges)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceText<'a> {
    Drv(&'a str),
    Generated(&'a str),
}

struct SourceTexts<'a> {
    items: Vec<SourceText<'a>>,
    extra_sources: Vec<(&'a str, String)>,
}

fn validate_source_derivations(
    closure: &FlakeClosure,
    edges: &BTreeMap<&str, Edges>,
) -> Result<(), BuildError> {
    if closure.source_derivations.len() > MAX_SOURCE_DRVS {
        return Err(Unsupported(
            "source derivation closure exceeds limit".into(),
        ));
    }
    let mut total = 0usize;
    for (drv, aterm) in &closure.source_derivations {
        let name = store_name(drv)?;
        if !name.ends_with(".drv") || !edges.contains_key(drv.as_str()) {
            return Err(Invalid(format!("undeclared source derivation {drv}")));
        }
        if aterm.len() > jdix_store::MAX_TEXT {
            return Err(Invalid(format!(
                "source derivation ATerm is too large: {drv}"
            )));
        }
        total = total
            .checked_add(aterm.len())
            .filter(|&sum| sum <= MAX_SOURCE_DRV_BYTES)
            .ok_or_else(|| Unsupported("source derivation ATerms exceed byte limit".into()))?;
    }
    for (src, drvs) in &closure.generated_text_references {
        store_name(src)?;
        if !closure.sources.contains(src) {
            return Err(Invalid(format!(
                "undeclared generated text source {src} with derivation references"
            )));
        }
        for drv in drvs {
            let name = store_name(drv)?;
            if !name.ends_with(".drv") || !closure.source_derivations.contains_key(drv) {
                return Err(Invalid(format!(
                    "closure lacks ATerm for {drv}, referenced by {src}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_generated_texts(closure: &FlakeClosure) -> Result<(), BuildError> {
    if closure.generated_texts.len() > MAX_GENERATED_TEXTS {
        return Err(Unsupported("generated text closure exceeds limit".into()));
    }
    let mut total = 0usize;
    for (path, text) in &closure.generated_texts {
        let name = store_name(path)?;
        if name.ends_with(".drv")
            || !closure.sources.contains(path)
            || closure.derivations.contains_key(path)
            || closure.source_derivations.contains_key(path)
            || closure.generated_sources.contains_key(path)
        {
            return Err(Invalid(format!(
                "undeclared or conflicting generated text {path}"
            )));
        }
        if text.contents.len() > jdix_store::MAX_TEXT {
            return Err(Invalid(format!("generated text is too large: {path}")));
        }
        total = total
            .checked_add(text.contents.len())
            .filter(|&sum| sum <= MAX_GENERATED_TEXT_BYTES)
            .ok_or_else(|| Unsupported("generated texts exceed byte limit".into()))?;
        for reference in &text.references {
            let ref_name = store_name(reference)?;
            if reference == path {
                return Err(Invalid(format!(
                    "generated text {path} cannot reference itself"
                )));
            }
            if ref_name.ends_with(".drv") {
                if !closure.source_derivations.contains_key(reference) {
                    return Err(Invalid(format!(
                        "closure lacks ATerm for {reference}, referenced by generated text {path}"
                    )));
                }
            } else if !closure.sources.contains(reference) {
                return Err(Invalid(format!(
                    "undeclared reference {reference} of generated text {path}"
                )));
            }
        }
    }
    let mut state: BTreeMap<&str, bool> = BTreeMap::new();
    for path in closure.generated_texts.keys() {
        if state.contains_key(path.as_str()) {
            continue;
        }
        let mut pending = vec![(path.as_str(), false)];
        while let Some((node, finished)) = pending.pop() {
            if finished {
                state.insert(node, true);
                continue;
            }
            match state.get(node) {
                Some(true) => continue,
                Some(false) => {
                    return Err(Invalid(format!("cycle in generated texts at {node}")));
                }
                None => {}
            }
            state.insert(node, false);
            pending.push((node, true));
            for reference in &closure.generated_texts[node].references {
                if let Some((next, _)) = closure.generated_texts.get_key_value(reference)
                    && state.get(next.as_str()) != Some(&true)
                {
                    pending.push((next.as_str(), false));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_imported_outputs(used: &BTreeMap<String, String>) -> Result<(), BuildError> {
    for (path, nar_hash) in used {
        store_name(path)?;
        if !crate::derivation::store::check_nar_hash(nar_hash) {
            return Err(Invalid(format!(
                "invalid NAR hash for generated import {path}: {nar_hash}"
            )));
        }
    }
    Ok(())
}

/// Collect the transitive `.drv` and `builtins.toFile` text-object closure and
/// non-text source edges reachable from `roots` (bare source names in `/nix/store`).
/// Returns text objects in postorder (dependencies first) and `(owner, source_path)`
/// pairs for every non-text, non-`.drv` source referenced along the way.
fn collect_source_texts<'a>(
    closure: &'a FlakeClosure,
    edges: &'a BTreeMap<&'a str, Edges>,
    roots: impl IntoIterator<Item = &'a str>,
) -> Result<SourceTexts<'a>, BuildError> {
    let mut pending: Vec<(SourceText<'a>, bool)> = Vec::new();
    for src in roots {
        let full = format!("{STORE}{src}");
        if let Some((drv, _)) = closure.derivations.get_key_value(&full) {
            if !closure.source_derivations.contains_key(drv) {
                return Err(Invalid(format!(
                    "closure lacks ATerm for source derivation {drv}"
                )));
            }
            pending.push((SourceText::Drv(drv.as_str()), false));
        } else if let Some((text_path, _)) = closure.generated_texts.get_key_value(&full) {
            pending.push((SourceText::Generated(text_path.as_str()), false));
        } else if let Some(drvs) = closure.generated_text_references.get(&full) {
            for drv in drvs {
                let Some((key, _)) = closure.source_derivations.get_key_value(drv) else {
                    return Err(Invalid(format!(
                        "closure lacks ATerm for {drv}, referenced by {full}"
                    )));
                };
                pending.push((SourceText::Drv(key.as_str()), false));
            }
        }
    }
    let mut state: BTreeMap<SourceText<'a>, bool> = BTreeMap::new();
    let mut items = Vec::new();
    let mut extra_sources = Vec::new();
    let mut seen_sources = BTreeSet::new();
    while let Some((item, finished)) = pending.pop() {
        if finished {
            state.insert(item, true);
            items.push(item);
            continue;
        }
        match state.get(&item) {
            Some(true) => continue,
            Some(false) => {
                let path = match item {
                    SourceText::Drv(drv) => drv,
                    SourceText::Generated(path) => path,
                };
                return Err(Invalid(format!("cycle in source text objects at {path}")));
            }
            None => {}
        }
        match item {
            SourceText::Drv(drv) => {
                let node = edges
                    .get(drv)
                    .ok_or_else(|| Invalid(format!("closure lacks source derivation {drv}")))?;
                if !closure.source_derivations.contains_key(drv) {
                    return Err(Invalid(format!(
                        "closure lacks ATerm for source derivation {drv}"
                    )));
                }
                state.insert(item, false);
                pending.push((item, true));
                for input in node.drvs.keys() {
                    let (key, _) = edges.get_key_value(input.as_str()).ok_or_else(|| {
                        Invalid(format!("closure lacks {input}, an input of {drv}"))
                    })?;
                    if !closure.source_derivations.contains_key(*key) {
                        return Err(Invalid(format!(
                            "closure lacks ATerm for {key}, referenced by {drv}"
                        )));
                    }
                    let next = SourceText::Drv(key);
                    if state.get(&next) != Some(&true) {
                        pending.push((next, false));
                    }
                }
                for src in &node.srcs {
                    let full = format!("{STORE}{src}");
                    if let Some((src_drv, _)) = closure.derivations.get_key_value(&full) {
                        if !closure.source_derivations.contains_key(src_drv) {
                            return Err(Invalid(format!(
                                "closure lacks ATerm for {src_drv}, referenced by {drv}"
                            )));
                        }
                        let next = SourceText::Drv(src_drv.as_str());
                        if state.get(&next) != Some(&true) {
                            pending.push((next, false));
                        }
                    } else if let Some((text_path, _)) =
                        closure.generated_texts.get_key_value(&full)
                    {
                        let next = SourceText::Generated(text_path.as_str());
                        if state.get(&next) != Some(&true) {
                            pending.push((next, false));
                        }
                    } else {
                        if !closure.sources.contains(&full) {
                            return Err(Invalid(format!(
                                "undeclared source {full} referenced by {drv}"
                            )));
                        }
                        if let Some(drvs) = closure.generated_text_references.get(&full) {
                            for src_drv in drvs {
                                let Some((key, _)) =
                                    closure.source_derivations.get_key_value(src_drv)
                                else {
                                    return Err(Invalid(format!(
                                        "closure lacks ATerm for {src_drv}, referenced by {full}"
                                    )));
                                };
                                let next = SourceText::Drv(key.as_str());
                                if state.get(&next) != Some(&true) {
                                    pending.push((next, false));
                                }
                            }
                        }
                        if seen_sources.insert(full.clone()) {
                            extra_sources.push((drv, full));
                        }
                    }
                }
            }
            SourceText::Generated(path) => {
                let text = closure
                    .generated_texts
                    .get(path)
                    .ok_or_else(|| Invalid(format!("closure lacks generated text {path}")))?;
                state.insert(item, false);
                pending.push((item, true));
                for reference in &text.references {
                    if let Some((src_drv, _)) = closure.derivations.get_key_value(reference) {
                        if !closure.source_derivations.contains_key(src_drv) {
                            return Err(Invalid(format!(
                                "closure lacks ATerm for {src_drv}, referenced by {path}"
                            )));
                        }
                        let next = SourceText::Drv(src_drv.as_str());
                        if state.get(&next) != Some(&true) {
                            pending.push((next, false));
                        }
                    } else if let Some((next_text, _)) =
                        closure.generated_texts.get_key_value(reference)
                    {
                        let next = SourceText::Generated(next_text.as_str());
                        if state.get(&next) != Some(&true) {
                            pending.push((next, false));
                        }
                    } else {
                        if !closure.sources.contains(reference) {
                            return Err(Invalid(format!(
                                "undeclared source {reference} referenced by {path}"
                            )));
                        }
                        if let Some(drvs) = closure.generated_text_references.get(reference) {
                            for src_drv in drvs {
                                let Some((key, _)) =
                                    closure.source_derivations.get_key_value(src_drv)
                                else {
                                    return Err(Invalid(format!(
                                        "closure lacks ATerm for {src_drv}, referenced by {reference}"
                                    )));
                                };
                                let next = SourceText::Drv(key.as_str());
                                if state.get(&next) != Some(&true) {
                                    pending.push((next, false));
                                }
                            }
                        }
                        if seen_sources.insert(reference.clone()) {
                            extra_sources.push((path, reference.clone()));
                        }
                    }
                }
            }
        }
    }
    Ok(SourceTexts {
        items,
        extra_sources,
    })
}
pub(crate) fn check_imports(
    used: &BTreeMap<String, String>,
    selected: &[jdix_store::CachedObject],
) -> Result<(), BuildError> {
    validate_imported_outputs(used)?;
    // Runtime references can include paths absent from the derivation graph.
    for entry in selected {
        let path = &entry.object.store_path;
        if let Some(expected) = used.get(path)
            && &entry.object.nar_hash != expected
        {
            return Err(Invalid(format!(
                "signed closure has NAR hash {} for generated import {path}, expected {expected}",
                entry.object.nar_hash
            )));
        }
    }
    Ok(())
}

/// Installs objects through one transport, remembering every narinfo.
struct Cache<'a, T> {
    expected: pins::Expected,
    /// See [ClosurePlan::refused_from_cache].
    refused: BTreeMap<String, String>,
    /// Set as soon as anything is refused.
    refusal: Option<&'a AtomicBool>,
    client: &'a Client,
    /// Holds the sources and texts that no cache signed.
    store: &'a Path,
    /// Holds the signed objects. Often the same directory.
    signed_store: &'a Path,
    /// Where large locked inputs go, if not to `store`, and those that are used.
    shared: Option<(&'a Path, BTreeSet<String>)>,
    /// Only check what `store` has, and add nothing.
    present: bool,
    transport: T,
    objects: BTreeMap<String, LocalObject>,
    /// What this plan's installs verified. A later root reuses these
    /// without checking them again, so shared objects are checked once.
    verified: VerifiedObjects,
    /// The same for the store of [Self::shared], but only while a receipt is restored.
    inputs: Option<VerifiedObjects>,
}

impl<T: CacheTransport> Cache<'_, T> {
    /// After everything was found as it should be: let the next restore know.
    fn keep_checked(&mut self, restoring: Option<&CheckedObjects>, failures: u64) {
        if let (Some(checked), Some(shared)) = (restoring, self.inputs.take()) {
            let signed = std::mem::take(&mut self.verified);
            checked.put(Checked {
                signed,
                shared,
                failures,
            });
        }
    }

    fn source(
        &mut self,
        path: &str,
        drv: &str,
        sources: &BTreeMap<String, SourceNar<'_>>,
        local: &mut BTreeSet<String>,
        cached: &mut Vec<String>,
    ) -> Result<(), BuildError> {
        if sources.contains_key(path) {
            local.insert(path.to_owned());
            return Ok(());
        }
        if !self.probe(path)? {
            return Err(Unsupported(self.explain(format!(
                "source {path} of {drv} is not in the binary cache"
            ))));
        }
        if !self.objects.contains_key(path) {
            cached.push(path.to_owned());
        }
        Ok(())
    }

    fn finish_inputs(
        &mut self,
        shell: Option<&str>,
        mut cached_sources: Vec<String>,
        required_sources: BTreeSet<String>,
        sources: &BTreeMap<String, SourceNar<'_>>,
    ) -> Result<BTreeSet<String>, BuildError> {
        if let Some(shell) = shell {
            let shell_object = format!("{STORE}{}", object_name(shell)?);
            if !self.probe(&shell_object)? {
                return Err(Unsupported(self.explain(format!(
                    "sandbox /bin/sh: {shell} is not in the binary cache"
                ))));
            }
            cached_sources.push(shell_object);
        }
        let paths: Vec<&str> = cached_sources.iter().map(String::as_str).collect();
        self.install_many_or_each(&paths)?;
        self.install_sources(required_sources, sources)
    }

    fn install_sources(
        &mut self,
        required_sources: BTreeSet<String>,
        sources: &BTreeMap<String, SourceNar<'_>>,
    ) -> Result<BTreeSet<String>, BuildError> {
        // Finish every signed cache lookup first. A local source must never
        // satisfy a probe for /bin/sh, a derivation output or a cache reference.
        let mut local_sources = BTreeSet::new();
        for path in required_sources {
            let installed = match (sources[&path], &mut self.shared) {
                (source @ SourceNar::Input(_), Some((shared, used))) => {
                    used.insert(path.clone());
                    source.install_shared(shared, &path, self.present, self.inputs.as_mut())
                }
                (source, _) => source.install(self.store, &path, self.present),
            };
            let installed = installed.map_err(|e| Invalid(format!("local source {path}: {e}")))?;
            self.add_local_source(path, installed, &mut local_sources)?;
        }
        Ok(local_sources)
    }

    fn install_fixed_nars(
        &mut self,
        supplied: BTreeMap<&str, (FixedHash, &[u8])>,
        local_sources: &mut BTreeSet<String>,
    ) -> Result<(), BuildError> {
        for (path, (hash, nar)) in supplied {
            let installed = match self.present {
                true => jdix_store::Present::new(self.store).fixed_nar_verbatim(path, hash, nar),
                false => jdix_store::install_fixed_nar_verbatim(self.store, path, hash, nar),
            };
            let installed =
                installed.map_err(|e| Invalid(format!("supplied fixed output NAR {path}: {e}")))?;
            self.add_local_source(path.to_owned(), installed, local_sources)?;
        }
        Ok(())
    }

    fn install_text(
        &self,
        path: &str,
        contents: &[u8],
        references: &[&str],
    ) -> io::Result<jdix_store::InstalledSource> {
        match self.present {
            true => jdix_store::Present::new(self.store).text(path, contents, references),
            false => jdix_store::install_text(self.store, path, contents, references),
        }
    }

    fn install_source_texts(
        &mut self,
        items: &[SourceText<'_>],
        closure: &FlakeClosure,
        edges: &BTreeMap<&str, Edges>,
        local_sources: &mut BTreeSet<String>,
    ) -> Result<(), BuildError> {
        for &item in items {
            match item {
                SourceText::Drv(drv) => {
                    let aterm = closure
                        .source_derivations
                        .get(drv)
                        .ok_or_else(|| Invalid(format!("closure lacks ATerm for {drv}")))?;
                    let node = &edges[drv];
                    let references: BTreeSet<String> = node
                        .drvs
                        .keys()
                        .cloned()
                        .chain(node.srcs.iter().map(|src| format!("{STORE}{src}")))
                        .collect();
                    for reference in &references {
                        if !self.objects.contains_key(reference) {
                            return Err(Invalid(format!(
                                "missing store reference {reference} of source derivation {drv}"
                            )));
                        }
                    }
                    let refs: Vec<&str> = references.iter().map(String::as_str).collect();
                    let installed = self
                        .install_text(drv, aterm.as_bytes(), &refs)
                        .map_err(|e| Invalid(format!("source derivation {drv}: {e}")))?;
                    let object = LocalObject {
                        store_path: drv.to_owned(),
                        nar_hash: installed.nar_hash,
                        path: installed.path,
                        references,
                    };
                    if let Some(existing) = self.objects.get(drv) {
                        if !existing.same_contents(&object) {
                            return Err(Invalid(format!("conflicting source derivation {drv}")));
                        }
                    } else {
                        local_sources.insert(drv.to_owned());
                        self.objects.insert(drv.to_owned(), object);
                    }
                }
                SourceText::Generated(path) => {
                    let text = closure
                        .generated_texts
                        .get(path)
                        .ok_or_else(|| Invalid(format!("closure lacks generated text {path}")))?;
                    for reference in &text.references {
                        if !self.objects.contains_key(reference) {
                            return Err(Invalid(format!(
                                "missing store reference {reference} of generated text {path}"
                            )));
                        }
                    }
                    let refs: Vec<&str> = text.references.iter().map(String::as_str).collect();
                    let installed = self
                        .install_text(path, &text.contents, &refs)
                        .map_err(|e| Invalid(format!("generated text {path}: {e}")))?;
                    if let Some(expected) = self.expected.imported.get(path)
                        && &installed.nar_hash != expected
                    {
                        return Err(Invalid(format!(
                            "generated text {path} has NAR hash {}, expected {expected} from evaluation",
                            installed.nar_hash
                        )));
                    }
                    let object = LocalObject {
                        store_path: path.to_owned(),
                        nar_hash: installed.nar_hash,
                        path: installed.path,
                        references: text.references.clone(),
                    };
                    if let Some(existing) = self.objects.get(path) {
                        if !existing.same_contents(&object) {
                            return Err(Invalid(format!("conflicting generated text {path}")));
                        }
                    } else {
                        local_sources.insert(path.to_owned());
                        self.objects.insert(path.to_owned(), object);
                    }
                }
            }
        }
        Ok(())
    }

    fn add_local_source(
        &mut self,
        path: String,
        installed: InstalledSource,
        local_sources: &mut BTreeSet<String>,
    ) -> Result<(), BuildError> {
        if let Some(expected) = self.expected.imported.get(&path)
            && &installed.nar_hash != expected
        {
            return Err(Invalid(format!(
                "local source {path} has NAR hash {}, expected {expected} from evaluation",
                installed.nar_hash
            )));
        }
        let object = LocalObject {
            store_path: path.clone(),
            nar_hash: installed.nar_hash,
            path: installed.path,
            references: BTreeSet::new(),
        };
        if let Some(cached) = self.objects.get(&path) {
            // A signed runtime dependency retains its cache provenance.
            if !cached.same_contents(&object) {
                return Err(Invalid(format!("conflicting local source {path}")));
            }
        } else {
            local_sources.insert(path.clone());
            self.objects.insert(path, object);
        }
        Ok(())
    }

    /// Whether the cache has a narinfo for this path. Its signature is
    /// checked when the path is installed.
    fn probe(&mut self, path: &str) -> Result<bool, BuildError> {
        if self.objects.contains_key(path) {
            return Ok(true);
        }
        if self.refused.contains_key(path) {
            return Ok(false);
        }
        let Some(narinfo) = self.transport.narinfo(path)? else {
            return Ok(false);
        };
        if let Some(reason) = self.expected.refuse(path, &narinfo) {
            self.refuse(path.to_owned(), reason);
            return Ok(false);
        }
        Ok(true)
    }

    fn refuse(&mut self, path: String, reason: String) {
        if let Some(refusal) = self.refusal {
            refusal.store(true, Ordering::Relaxed);
        }
        self.refused.insert(path, reason);
    }

    /// Add to `reason`, why something can't be fetched or built, what the cache has.
    fn explain(&self, mut reason: String) -> String {
        for (path, refused) in &self.refused {
            reason.push_str(&format!(
                "\nnot using {path} from the binary cache: {refused}"
            ));
        }
        reason
    }

    /// `pasta`, which gives a fixed-output builder its own network, from the
    /// binary cache or else the host. A pinned release behaves the same on
    /// every host, while a cache of one's own may lack it, or have something
    /// else at its path.
    #[cfg(target_os = "linux")]
    fn network_helper(&mut self, builders: FixedBuilders) -> Result<NetworkHelper, BuildError> {
        if let Some(pinned) = NetworkHelper::PINNED
            && self.probe(pinned.passt.0)?
        {
            self.install(pinned.passt.0)?;
            let object = |(path, hash)| {
                let object = self.objects.get(path)?;
                (object.nar_hash == hash || builders.any_helper()).then_some(&*object.path)
            };
            if let (Some(passt), Some(libc)) = (object(pinned.passt), object(pinned.libc))
                && let Some(helper) = NetworkHelper::from_store(passt, libc)
            {
                #[cfg(feature = "_test-support")]
                if builders.any_helper() {
                    return Ok(helper.standing_in());
                }
                return Ok(helper);
            }
        }
        Ok(NetworkHelper::from_host())
    }

    fn install(&mut self, path: &str) -> Result<(), BuildError> {
        if self.objects.contains_key(path) {
            return Ok(());
        }
        self.install_many(&[path])
    }

    /// [Self::install], but false if that needs a wrong fixed output. Then the cache is
    /// treated as if it didn't have `path`.
    fn install_unless_refused(&mut self, path: &str) -> Result<bool, BuildError> {
        match self.install(path) {
            Err(_) if self.refused.contains_key(path) => Ok(false),
            result => result.map(|()| true),
        }
    }

    fn install_many(&mut self, paths: &[&str]) -> Result<(), BuildError> {
        let mut seen = BTreeSet::new();
        let pending: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|path| !self.objects.contains_key(*path) && seen.insert(*path))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let installed = self.transport.install_many(
            self.client,
            &pending,
            self.signed_store,
            &mut self.verified,
            &self.expected,
        );
        let installed = installed.map_err(|refusal| {
            let error = pins::unwrap_refused(refusal.error);
            // Also the wrong output itself, whose metadata is as useless.
            let refused: Vec<_> = refusal
                .users
                .into_iter()
                .filter(|path| pending.contains(&path.as_str()) || self.expected.is_nar_pin(path))
                .collect();
            for path in refused {
                self.refuse(path, error.to_string());
            }
            error
        })?;
        for entry in installed {
            let object = local_object(entry);
            self.objects.insert(object.store_path.clone(), object);
        }
        Ok(())
    }

    /// Install a batch of independently planned paths, falling back to
    /// per-path installs only if the combined batch exceeds store closure or
    /// transfer limits. Integrity, signature, and network failures stay fatal.
    fn install_many_or_each(&mut self, paths: &[&str]) -> Result<(), BuildError> {
        let mut seen = BTreeSet::new();
        let pending: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|path| !self.objects.contains_key(*path) && seen.insert(*path))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        match self.install_many(&pending) {
            Ok(()) => Ok(()),
            Err(err) if pending.len() > 1 && is_closure_limit(&err) => {
                for path in pending {
                    self.install(path)?;
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

/// A signed cache entry for a fixed output that was asked for itself must be what its
/// derivation pins, like a download. Otherwise this is a [BuildError::Fixed] that names
/// `drv`.
pub(crate) fn check_cached_pin(
    drv: &str,
    json: &Value,
    object: &LocalObject,
) -> Result<(), BuildError> {
    let refused = |reason: &str| BuildError::Fixed {
        drv: base(drv).to_owned(),
        reason: format!("the output in the binary cache: {reason}"),
    };
    if !object.references.is_empty() {
        return Err(refused("a fixed output can't have references"));
    }
    let json = serde_json::to_string(json)?;
    let checked = check_signed(base(drv), &json, &object.store_path, &object.path);
    checked.map_err(|err| match err {
        BuildError::Fixed { reason, .. } => refused(&reason),
        err => err,
    })
}

fn is_fixed_json(json: &Value) -> bool {
    json.get("outputs")
        .and_then(Value::as_object)
        .is_some_and(|o| o.values().any(|o| o.get("hash").is_some()))
}

fn is_closure_limit(err: &BuildError) -> bool {
    match err {
        BuildError::Cache(jdix_store::Error::Limit) => true,
        BuildError::Cache(jdix_store::Error::Store { source, .. }) => {
            source.kind() == io::ErrorKind::InvalidData
                && source.to_string() == "closure transfer limit exceeded"
        }
        _ => false,
    }
}

pub(super) trait CacheTransport {
    type Body: Read;

    fn get(&mut self, key: &str) -> io::Result<Body<Self::Body>>;

    /// The narinfo for `path`, if there is one. Nothing has checked it.
    fn narinfo(&mut self, path: &str) -> Result<Option<String>, BuildError> {
        let hash = store_name(path)?
            .split_once('-')
            .map(|(hash, _)| hash)
            .ok_or_else(|| Invalid(format!("expected a store path: {path}")))?;
        let key = format!("{hash}.narinfo");
        match self.get(&key) {
            Ok(body) => {
                let mut bytes = Vec::new();
                // The client refuses a longer one.
                body.take(MAX_NARINFO)
                    .read_to_end(&mut bytes)
                    .map_err(|source| BuildError::fetch(&key, source))?;
                Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(BuildError::fetch(&key, source)),
        }
    }

    fn install_many(
        &mut self,
        client: &Client,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        expected: &pins::Expected,
    ) -> Result<Vec<jdix_store::Installed>, pins::Refusal>;
}

/// The caller's transport, with narinfos and definite misses remembered so
/// each one is requested at most once.
struct Transport<F> {
    fetch: F,
    narinfos: HashMap<String, Option<Vec<u8>>>,
}

/// Thread-safe counterpart to [Transport] for concurrent narinfo resolution.
/// The mutex is never held across network I/O.
pub(super) struct SharedTransport<F> {
    fetch: F,
    narinfos: Mutex<HashMap<String, Option<Vec<u8>>>>,
    remaining: Option<Mutex<usize>>,
}

pub(super) enum Body<R> {
    Memo(Cursor<Vec<u8>>),
    Live(R),
}

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Body::Memo(memo) => memo.read(buf),
            Body::Live(live) => live.read(buf),
        }
    }
}

impl<R: Read, F: FnMut(&str) -> io::Result<R>> Transport<F> {
    fn new(fetch: F) -> Self {
        Self {
            fetch,
            narinfos: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str) -> io::Result<Body<R>> {
        if !key.ends_with(".narinfo") {
            return (self.fetch)(key).map(Body::Live);
        }
        if let Some(memo) = self.narinfos.get(key) {
            return match memo {
                Some(bytes) => Ok(Body::Memo(Cursor::new(bytes.clone()))),
                None => Err(io::ErrorKind::NotFound.into()),
            };
        }
        // Only the transport's own answer can be a definite miss. A failure
        // while reading the body is a transfer error, whatever its kind.
        let reader = match (self.fetch)(key) {
            Ok(reader) => reader,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.narinfos.insert(key.to_owned(), None);
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        reader
            .take(MAX_NARINFO)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                let message = format!("reading {key}: {e}");
                jdix_core::unavailable::reworded(&e, io::ErrorKind::Other, message)
            })?;
        self.narinfos.insert(key.to_owned(), Some(bytes.clone()));
        Ok(Body::Memo(Cursor::new(bytes)))
    }
}

impl<R: Read, F: FnMut(&str) -> io::Result<R>> CacheTransport for &mut Transport<F> {
    type Body = R;

    fn get(&mut self, key: &str) -> io::Result<Body<R>> {
        Transport::get(self, key)
    }

    fn install_many(
        &mut self,
        client: &Client,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        expected: &pins::Expected,
    ) -> Result<Vec<jdix_store::Installed>, pins::Refusal> {
        client.install_verbatim_many_checked_after(
            roots,
            store,
            verified,
            |key| Transport::get(self, key),
            |objects| expected.check(objects),
        )
    }
}

impl<R: Read, F: FnMut(&str) -> io::Result<R>> CacheTransport for Transport<F> {
    type Body = R;

    fn get(&mut self, key: &str) -> io::Result<Body<R>> {
        Transport::get(self, key)
    }

    fn install_many(
        &mut self,
        client: &Client,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        expected: &pins::Expected,
    ) -> Result<Vec<jdix_store::Installed>, pins::Refusal> {
        let mut this = self;
        (&mut this).install_many(client, roots, store, verified, expected)
    }
}

impl<F> SharedTransport<F> {
    pub(super) fn into_raw_narinfos(self) -> HashMap<String, Option<Vec<u8>>> {
        self.narinfos
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<R: Read, F: Fn(&str) -> io::Result<R> + Sync> SharedTransport<F> {
    pub(super) fn new(fetch: F) -> Self {
        Self {
            fetch,
            narinfos: Mutex::new(HashMap::new()),
            remaining: None,
        }
    }

    pub(super) fn with_limit(mut self, limit: usize) -> Self {
        self.remaining = Some(Mutex::new(limit));
        self
    }

    fn charge(&self, key: &str, size: usize) -> io::Result<()> {
        if let Some(remaining) = &self.remaining {
            let mut rem = remaining.lock().unwrap_or_else(PoisonError::into_inner);
            *rem = rem
                .checked_sub(key.len() + size)
                .ok_or_else(|| io::Error::other("local receipt too large"))?;
        }
        Ok(())
    }

    pub(super) fn get(&self, key: &str) -> io::Result<Body<R>> {
        if !key.ends_with(".narinfo") {
            return (self.fetch)(key).map(Body::Live);
        }
        {
            let guard = self.narinfos.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(memo) = guard.get(key) {
                return match memo {
                    Some(bytes) => Ok(Body::Memo(Cursor::new(bytes.clone()))),
                    None => Err(io::ErrorKind::NotFound.into()),
                };
            }
        }
        // Only the transport's own answer can be a definite miss. A failure
        // while reading the body is a transfer error, whatever its kind.
        // Do not hold the mutex across network I/O.
        let reader = match (self.fetch)(key) {
            Ok(reader) => reader,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let inserted = self
                    .narinfos
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key.to_owned(), None)
                    .is_none();
                if inserted {
                    self.charge(key, 0)?;
                }
                return Err(e);
            }
            Err(e) => {
                self.charge(key, 0)?;
                return Err(e);
            }
        };
        let mut bytes = Vec::new();
        reader
            .take(MAX_NARINFO)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                let message = format!("reading {key}: {e}");
                jdix_core::unavailable::reworded(&e, io::ErrorKind::Other, message)
            })?;
        let len = bytes.len();
        let inserted = self
            .narinfos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), Some(bytes.clone()))
            .is_none();
        if inserted {
            self.charge(key, len)?;
        }
        Ok(Body::Memo(Cursor::new(bytes)))
    }
}

impl<R: Read, F: Fn(&str) -> io::Result<R> + Sync> CacheTransport for &SharedTransport<F> {
    type Body = R;

    fn get(&mut self, key: &str) -> io::Result<Body<R>> {
        SharedTransport::get(self, key)
    }

    fn install_many(
        &mut self,
        client: &Client,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        expected: &pins::Expected,
    ) -> Result<Vec<jdix_store::Installed>, pins::Refusal> {
        let this: &SharedTransport<F> = self;
        client.install_verbatim_many_checked_after_concurrent(
            roots,
            store,
            verified,
            jdix_store::DEFAULT_CONCURRENCY,
            |key| this.get(key),
            |objects| expected.check(objects),
        )
    }
}

impl<R: Read, F: Fn(&str) -> io::Result<R> + Sync> CacheTransport for SharedTransport<F> {
    type Body = R;

    fn get(&mut self, key: &str) -> io::Result<Body<R>> {
        SharedTransport::get(self, key)
    }

    fn install_many(
        &mut self,
        client: &Client,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        expected: &pins::Expected,
    ) -> Result<Vec<jdix_store::Installed>, pins::Refusal> {
        (&*self).install_many(client, roots, store, verified, expected)
    }
}

fn check_unsandboxed(system: bool, dev_shell: bool) -> Result<(), BuildError> {
    if !cfg!(target_os = "linux") {
        return Err(Unsupported(
            "building without a sandbox is supported only on Linux".into(),
        ));
    }
    if dev_shell {
        return Err(Unsupported(
            "a development shell's inputs always build in the sandbox".into(),
        ));
    }
    if !system {
        return Err(Unsupported(NO_SYSTEM_STORE.into()));
    }
    Ok(())
}

/// The builder of a fixed output with network access always runs in the
/// sandbox.
fn check_network_builds(sandboxed: bool, any: bool) -> Result<(), BuildError> {
    if any && !sandboxed {
        return Err(Unsupported(
            "fixed-output builders with network access always run in the sandbox".into(),
        ));
    }
    Ok(())
}

fn needs_sandbox_shell(dev_shell: bool, sandboxed: bool, has_local_build: bool) -> bool {
    dev_shell || (sandboxed && has_local_build)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_limit_matches_only_limit_errors() {
        assert!(is_closure_limit(&BuildError::Cache(
            jdix_store::Error::Limit
        )));
        assert!(is_closure_limit(&BuildError::Cache(
            jdix_store::Error::Store {
                path: "/nix/store/test".into(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "closure transfer limit exceeded",
                ),
            }
        )));
        assert!(!is_closure_limit(&BuildError::Cache(
            jdix_store::Error::Fetch {
                key: "abc.narinfo".into(),
                source: io::Error::new(io::ErrorKind::ConnectionReset, "reset"),
            }
        )));
        assert!(!is_closure_limit(&BuildError::Cache(
            jdix_store::Error::Metadata {
                path: "/nix/store/test".into(),
                reason: "invalid signature",
            }
        )));
        assert!(!is_closure_limit(&BuildError::Cache(
            jdix_store::Error::Store {
                path: "/nix/store/test".into(),
                source: io::Error::new(io::ErrorKind::InvalidData, "NAR hash mismatch"),
            }
        )));
    }

    #[test]
    fn install_many_falls_back_per_path_on_closure_limit() {
        const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
        let store = tempfile::tempdir().unwrap();
        let mut fetched = Vec::new();
        let client = Client::default();
        let mut cache = Cache {
            client: &client,
            store: store.path(),
            signed_store: store.path(),
            shared: None,
            present: false,
            transport: Transport::new(|key: &str| {
                fetched.push(key.to_owned());
                Err::<Cursor<Vec<u8>>, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "synthetic fetch failure",
                ))
            }),
            objects: BTreeMap::new(),
            expected: pins::Expected::default(),
            refused: BTreeMap::new(),
            refusal: None,
            verified: VerifiedObjects::default(),
            inputs: None,
        };
        // More than the 4096-path closure resolve limit triggers Error::Limit
        // before any fetch in the batched call.
        let paths: Vec<String> = (0..4097usize)
            .map(|i| {
                let mut hash = [b'0'; 32];
                let mut n = i;
                for slot in hash.iter_mut().rev() {
                    *slot = ALPHABET[n % ALPHABET.len()];
                    n /= ALPHABET.len();
                    if n == 0 {
                        break;
                    }
                }
                format!("{STORE}{}-p{i}", std::str::from_utf8(&hash).unwrap())
            })
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let err = cache.install_many_or_each(&refs).unwrap_err();
        // The fallback attempted the first path individually and surfaced its
        // fetch error instead of the batched Error::Limit.
        assert!(!is_closure_limit(&err), "unexpected limit error: {err}");
        assert!(
            matches!(err, BuildError::Cache(jdix_store::Error::Fetch { .. })),
            "unexpected error: {err}"
        );
        assert_eq!(fetched.len(), 1);
    }

    #[test]
    fn install_many_concurrent_falls_back_per_path_on_closure_limit() {
        const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
        let store = tempfile::tempdir().unwrap();
        let fetched = Mutex::new(Vec::new());
        let client = Client::default();
        let mut cache = Cache {
            client: &client,
            store: store.path(),
            signed_store: store.path(),
            shared: None,
            present: false,
            transport: SharedTransport::new(|key: &str| {
                fetched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(key.to_owned());
                Err::<Cursor<Vec<u8>>, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "synthetic fetch failure",
                ))
            }),
            objects: BTreeMap::new(),
            expected: pins::Expected::default(),
            refused: BTreeMap::new(),
            refusal: None,
            verified: VerifiedObjects::default(),
            inputs: None,
        };
        let paths: Vec<String> = (0..4097usize)
            .map(|i| {
                let mut hash = [b'0'; 32];
                let mut n = i;
                for slot in hash.iter_mut().rev() {
                    *slot = ALPHABET[n % ALPHABET.len()];
                    n /= ALPHABET.len();
                    if n == 0 {
                        break;
                    }
                }
                format!("{STORE}{}-p{i}", std::str::from_utf8(&hash).unwrap())
            })
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let err = cache.install_many_or_each(&refs).unwrap_err();
        assert!(!is_closure_limit(&err), "unexpected limit error: {err}");
        assert!(
            matches!(err, BuildError::Cache(jdix_store::Error::Fetch { .. })),
            "unexpected error: {err}"
        );
        assert_eq!(fetched.into_inner().unwrap().len(), 1);
    }

    #[test]
    fn unsandboxed_package_plans_do_not_need_a_sandbox_shell() {
        assert!(needs_sandbox_shell(true, true, false));
        assert!(needs_sandbox_shell(true, false, true));
        assert!(needs_sandbox_shell(true, false, false));
        assert!(needs_sandbox_shell(false, true, true));
        assert!(!needs_sandbox_shell(false, true, false));
        assert!(!needs_sandbox_shell(false, false, true));
        assert!(!needs_sandbox_shell(false, false, false));
    }

    #[test]
    fn network_builds_need_the_sandbox() {
        assert!(check_network_builds(true, true).is_ok());
        assert!(check_network_builds(false, false).is_ok());
        assert!(matches!(
            check_network_builds(false, true),
            Err(Unsupported(message)) if message.contains("always run in the sandbox")
        ));
    }

    #[test]
    fn unsandboxed_checks_enforce_platform_store_and_dev_shell_rules() {
        if cfg!(target_os = "linux") {
            assert!(check_unsandboxed(true, false).is_ok());
            assert!(matches!(
                check_unsandboxed(true, true),
                Err(Unsupported(msg)) if msg.contains("development shell")
            ));
            assert!(matches!(
                check_unsandboxed(false, false),
                Err(Unsupported(msg)) if msg == NO_SYSTEM_STORE
            ));
        } else {
            assert!(matches!(
                check_unsandboxed(true, false),
                Err(Unsupported(msg)) if msg.contains("only on Linux")
            ));
        }
    }

    #[test]
    fn shared_transport_charges_each_narinfo_key_once() {
        let hit_key = "hit.narinfo";
        let hit_body = b"StorePath: /nix/store/aaaa\n";
        let miss_key = "miss.narinfo";
        let exact_limit = hit_key.len() + hit_body.len() + miss_key.len();
        let transport = SharedTransport::new(|key: &str| {
            if key == hit_key {
                Ok(Cursor::new(hit_body.to_vec()))
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        })
        .with_limit(exact_limit);

        // First reads consume the exact budget; repeat memoized reads must not charge again.
        for _ in 0..3 {
            let mut out = Vec::new();
            transport
                .get(hit_key)
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            assert_eq!(out, hit_body);
            assert_eq!(
                transport.get(miss_key).err().unwrap().kind(),
                io::ErrorKind::NotFound
            );
        }
    }
}
