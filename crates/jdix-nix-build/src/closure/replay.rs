//! Offline reuse of an explicitly authorized local build.
use super::options::{CheckedObjects, FixedBuilders};
use super::{
    Body, BuildDirs, CacheTransport, FixedOutputNars, Goal, LocalInputs, PlanOptions,
    SharedTransport, Transport, execute::Realization,
};
use crate::derivation::store::{relocation_trees, shared_objects};
use crate::sources::SourceNar;
use crate::{
    BuildCache, BuildError, ClosurePlan, ClosureReport, DevShellPlan, FetchedOutput, LocalBuild,
    LocalFlake,
};
use BuildError::{Invalid, Unsupported};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::{Client, source::SourceSnapshot};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

mod imports;
mod persistence;
pub use imports::DerivationImports;

// Trees fetched during evaluation or from locked flake inputs, selected for
// one closure. The planner verifies each store identity.
type Fetched<'a> = BTreeMap<String, SourceNar<'a>>;

fn borrow_fetched<'a>(fetched: &Fetched<'a>) -> Fetched<'a> {
    fetched.clone()
}

// The fetched trees whose cache metadata `narinfos` did not record. Planning
// probes the cache only for sources nobody supplied.
fn unprobed<'a>(fetched: &Fetched<'a>, narinfos: &BTreeMap<String, Option<String>>) -> Fetched<'a> {
    fetched
        .iter()
        .filter(|(path, _)| {
            let key = super::store_name(path)
                .ok()
                .and_then(|name| name.split_once('-'))
                .map(|(hash, _)| format!("{hash}.narinfo"));
            !key.is_some_and(|key| narinfos.contains_key(&key))
        })
        .map(|(path, nar)| (path.clone(), *nar))
        .collect()
}

// The root's own sources, then fetched trees for paths it does not have.
fn with_fetched<'a>(mut sources: Fetched<'a>, fetched: &Fetched<'a>) -> Fetched<'a> {
    for (path, nar) in fetched {
        sources.entry(path.clone()).or_insert(*nar);
    }
    sources
}

// Bound the complete wire format, including JSON escaping and local records.
const LIMIT: usize = 16 * 1024 * 1024;

// Vendoring runs the signed Go toolchain in the Linux program sandbox.
#[cfg(target_os = "linux")]
mod go_vendor;
#[cfg(target_os = "linux")]
pub use go_vendor::{GoVendorInput, GoVendorPackage};

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
#[serde(deny_unknown_fields)]
struct GoVendorRecord {
    drv: String,
    toolchain: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Inputs {
    snapshot: String,
    git: Option<[u8; 32]>,
    attribute: String,
    drv: String,
    target: Target,
    store_path: String,
    go_vendors: Vec<GoVendorRecord>,
    // None records an actual NotFound. An absent key is always an error.
    narinfos: BTreeMap<String, Option<String>>,
}

const VERSION: u32 = 9;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    inputs: Inputs,
    // Includes every builder output, even copies superseded by signed cache
    // objects. ClosureReport::built only lists the ones used as local outputs.
    built: Vec<LocalBuild>,
    fetched: Vec<FetchedOutput>,
}

/// A plan with the cache responses needed to verify its inputs again.
/// Review [Self::plan] before authorizing [Self::execute_trusted] for a package
/// or [Self::execute_source_trusted] for [Self::for_source].
pub struct RecordedPlan {
    plan: ClosurePlan,
    inputs: Inputs,
    /// What [Self::take_finished] took.
    taken: Option<BuildCache>,
}

/// A package just realized or reverified at its original store paths.
/// Keep the private store and build directories protected and immutable
/// through relocation or until the last sandbox exits. This owns no lease.
pub struct LocalPackage {
    plan: ClosurePlan,
    result: Realization,
    // The selection an app must match. Only Linux runs apps from here.
    #[cfg(target_os = "linux")]
    attribute: String,
    #[cfg(target_os = "linux")]
    drv: String,
}

impl LocalPackage {
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    fn new(plan: ClosurePlan, result: Realization, inputs: &Inputs) -> Self {
        Self {
            plan,
            result,
            #[cfg(target_os = "linux")]
            attribute: inputs.attribute.clone(),
            #[cfg(target_os = "linux")]
            drv: inputs.drv.clone(),
        }
    }

    /// The package at its original paths, for a plan whose store is the
    /// user's system store, as [ClosurePlan::execute_in_system_store_trusted]
    /// reports it. Nothing is relocated.
    pub fn in_system_store(self) -> Result<super::SystemReport, BuildError> {
        self.plan.system_report(self.result)
    }

    /// Relocate the package as in [ClosurePlan::execute_trusted].
    pub fn relocate(self, output: &Path, prefix: &Path) -> Result<ClosureReport, BuildError> {
        let result = self.result;
        self.plan.relocate(
            &result.closure,
            result.cached,
            result.fetched,
            result.built,
            output,
            prefix,
        )
    }

    /// Check an existing private `prefix` that [Self::relocate] wrote with
    /// `output` and `prefix` the same, without writing another copy. Every
    /// byte is compared with what this version would write from the
    /// package's own trees, as [jdix_relocate::verify_relocated_trees]
    /// says. No saved report is trusted.
    ///
    /// Hold exclusive access to the prefix, and keep it immutable while it
    /// is used. Any error means: relocate into a fresh prefix. The
    /// comparison alone accepts a prefix of another
    /// [jdix_relocate::TRANSFORM_VERSION] whose bytes are the same.
    pub fn verify_relocated(&self, prefix: &Path) -> Result<jdix_relocate::Report, BuildError> {
        let trees = relocation_trees(&self.result.closure);
        Ok(jdix_relocate::verify_relocated_trees(&trees, prefix)?)
    }

    /// The objects of the package's closure that a binary cache signed and whose
    /// whole closure is signed too, for a private directory `dir` where
    /// other packages use them as well. Everything else, first of all the package
    /// itself, belongs in the prefix. `Unsupported` as for
    /// [jdix_relocate::SharedObjects::new], if nothing can be shared, or if the
    /// package itself is a link: following it from the prefix must not lead out of
    /// that, or nobody can tell which prefix a link to the package belongs to.
    pub fn shared_objects(&self, dir: &Path) -> Result<jdix_relocate::SharedObjects, BuildError> {
        let mut closure = self.result.closure.iter();
        let package = closure.find(|object| object.store_path == self.plan.store_path);
        if package.is_none_or(|package| package.path.is_symlink()) {
            let link = "the package is a link";
            return Err(io::Error::new(io::ErrorKind::Unsupported, link).into());
        }
        let signed: BTreeMap<_, _> = (self.plan.signed_objects())
            .map(|object| (object.store_path.as_str(), object))
            .collect();
        let dependencies = (self.result.closure.iter())
            .filter(|object| object.store_path != self.plan.store_path)
            .filter(|object| signed.get(object.store_path.as_str()) == Some(object));
        shared_objects(dir, dependencies)
    }

    /// Relocate the objects of the package that are not in `shared`, from
    /// [Self::shared_objects], into the empty private `prefix`. The shared ones must
    /// be in their directory before anything runs.
    pub fn relocate_beside(
        &self,
        shared: &jdix_relocate::SharedObjects,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        Ok(shared.relocate_trees(&self.own_trees(shared), prefix)?)
    }

    /// Check a prefix that [Self::relocate_beside] wrote, as
    /// [Self::verify_relocated] does for one with the whole closure. Check
    /// the shared objects with [jdix_relocate::SharedObjects::check].
    pub fn verify_beside(
        &self,
        shared: &jdix_relocate::SharedObjects,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        Ok(shared.verify_trees(&self.own_trees(shared), prefix)?)
    }

    fn own_trees(
        &self,
        shared: &jdix_relocate::SharedObjects,
    ) -> Vec<(jdix_relocate::StoreObject, std::path::PathBuf)> {
        let shared: BTreeSet<_> = shared.objects().map(|(o, _)| &o.store_path).collect();
        let own = self.result.closure.iter();
        relocation_trees(own.filter(|object| !shared.contains(&object.store_path)))
    }

    #[cfg(target_os = "linux")]
    /// Select a program without relocation or execution. Supply the same
    /// independently authenticated app resolution used for planning or
    /// replay. The receipt authenticates the output, never the command.
    /// The caller must authorize the current program and its arguments.
    pub fn sandboxed_app(
        self,
        resolved: &crate::ResolvedInstallable,
    ) -> Result<crate::SandboxedProgram, BuildError> {
        let app = crate::AppProgram::new(resolved)?;
        if resolved.closure.attribute != self.attribute
            || resolved.closure.drv_path != self.drv
            || app.output() != self.plan.output
            || app.store_path() != self.plan.store_path
        {
            return Err(Invalid("local package does not match selected app".into()));
        }
        crate::SandboxedProgram::local(&app, self.result.closure)
    }
}

/// A recorded package or evaluation source, just authorized or independently authenticated.
/// Keep this private. It contains cache metadata, including unsigned transport
/// fields. It holds no lease on the original objects and grants no execution rights.
pub struct LocalBuildReceipt(Record);

#[derive(Serialize, Deserialize, PartialEq)]
enum Target {
    Package(String),
    Source(String),
    /// The inputs of the selected development shell.
    DevShell,
}

impl Target {
    fn source(producer: &FlakeClosure) -> Result<Self, BuildError> {
        producer
            .output_name
            .as_ref()
            .filter(|name| !name.is_empty())
            .cloned()
            .map(Self::Source)
            .ok_or_else(|| Invalid("missing producer output name".into()))
    }

    fn output(&self) -> &str {
        match self {
            Self::Package(name) | Self::Source(name) => name,
            Self::DevShell => "",
        }
    }
}

impl LocalFlake {
    /// Like [Self::plan] for a selected `closure` and `output` name. Retain
    /// signed metadata and definite cache misses for offline replay. Supports
    /// multi-output builds, native fixed-output downloads, and any combination
    /// of [PlanOptions] (evaluation-fetched trees, approved public Go modules,
    /// and demand-verified shallow Git trees). Inspect [ClosurePlan::fetches]
    /// before authorizing downloads via [RecordedPlan::execute_trusted_with_downloads].
    /// For fully cached packages use [ClosurePlan::substitute_recorded].
    pub fn plan_recorded<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: &str,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            dirs,
            options,
            fetch,
        )
    }

    /// Like [Self::plan_recorded], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn plan_recorded_concurrent<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: &str,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare_concurrent(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            dirs,
            options,
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell], retaining signed metadata and definite
    /// cache misses so [LocalBuildReceipt::restore_dev_shell] can check the
    /// same inputs again offline. A fully cached shell is also recorded.
    /// Pass [PlanOptions] for evaluation-fetched trees, approved public Go
    /// modules, or demand-verified shallow Git trees. Inspect
    /// [ClosurePlan::builds] and [ClosurePlan::fetches] before authorizing
    /// [RecordedPlan::realize_dev_shell_trusted_with_downloads].
    pub fn plan_dev_shell_recorded<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::DevShell,
            client,
            dirs,
            options,
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell_recorded], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn plan_dev_shell_recorded_concurrent<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare_concurrent(
            self,
            closure,
            Target::DevShell,
            client,
            dirs,
            options,
            fetch,
        )
    }

    /// Like [Self::plan_recorded], also authorizing the reviewed Go vendor
    /// derivations in [PlanOptions::with_go_vendors] to run their signed Go
    /// toolchains offline on definite vendor cache misses.
    ///
    /// Combine freely with `public_go_proxy`, `shallow_git`, `inputs`, and
    /// `fetches` in `options`. Supply the same current Go vendor approvals to
    /// [LocalBuildReceipt::replay] or [LocalBuildReceipt::restore_package]
    /// when replaying offline.
    #[cfg(target_os = "linux")]
    pub fn plan_recorded_with_go_vendors<R: Read, M: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        limits: (crate::GoProxyLimits, crate::GoVendorLimits),
        transports: (
            impl FnMut(&str) -> io::Result<R>,
            impl FnMut(&str) -> io::Result<M>,
        ),
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare_with_go_vendors(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            (dirs, options, limits),
            transports,
        )
    }

    /// Like [Self::plan_dev_shell_recorded], also authorizing the reviewed Go
    /// vendor derivations in [PlanOptions::with_go_vendors] to run their
    /// signed Go toolchains offline on definite vendor cache misses.
    ///
    /// Combine freely with `public_go_proxy`, `shallow_git`, `inputs`, and
    /// `fetches` in `options`. Supply the same current Go vendor approvals to
    /// [LocalBuildReceipt::restore_dev_shell] when restoring offline.
    #[cfg(target_os = "linux")]
    pub fn plan_dev_shell_recorded_with_go_vendors<R: Read, M: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        limits: (crate::GoProxyLimits, crate::GoVendorLimits),
        transports: (
            impl FnMut(&str) -> io::Result<R>,
            impl FnMut(&str) -> io::Result<M>,
        ),
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare_with_go_vendors(
            self,
            closure,
            Target::DevShell,
            client,
            (dirs, options, limits),
            transports,
        )
    }
}

// Options together with pre-resolved evaluation-fetched trees.
struct Resolved<'a> {
    options: PlanOptions<'a>,
    fetched: &'a Fetched<'a>,
}

impl RecordedPlan {
    /// Record the exact named output requested by a generated import.
    /// Authenticate the snapshot and producer as for [LocalFlake::plan].
    /// Pass [PlanOptions] for evaluation-fetched trees, approved public Go
    /// modules, or demand-verified shallow Git trees. Planning installs signed
    /// cache hits but never starts a builder. A fully cached source can also
    /// be recorded without relocation.
    pub fn for_source<R: Read>(
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::prepare(
            root,
            producer,
            Target::source(producer)?,
            client,
            dirs,
            options,
            fetch,
        )
    }

    /// Like [Self::for_source], but fetches and verifies reachable narinfos
    /// and downloads archives concurrently with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn for_source_concurrent<R: Read>(
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Self, BuildError> {
        Self::prepare_concurrent(
            root,
            producer,
            Target::source(producer)?,
            client,
            dirs,
            options,
            fetch,
        )
    }

    fn reject_go_vendors(options: &PlanOptions<'_>) -> Result<(), BuildError> {
        #[cfg(target_os = "linux")]
        if !options.go_vendors.is_empty() {
            return Err(Unsupported(
                "Go vendor approvals require plan_recorded_with_go_vendors or plan_dev_shell_recorded_with_go_vendors".into(),
            ));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = options;
        Ok(())
    }

    fn prepare<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::reject_go_vendors(&options)?;
        let owned = options.plan_sources(root, closure)?;
        let fetched = borrow_fetched(&owned);
        Self::prepare_with(
            root,
            closure,
            (target, Vec::new()),
            client,
            dirs,
            Resolved {
                options,
                fetched: &fetched,
            },
            fetch,
        )
    }

    #[cfg(target_os = "linux")]
    fn prepare_with_go_vendors<R: Read, M: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        (dirs, options, limits): (
            BuildDirs<'_>,
            PlanOptions<'_>,
            (crate::GoProxyLimits, crate::GoVendorLimits),
        ),
        (fetch, modules): (
            impl FnMut(&str) -> io::Result<R>,
            impl FnMut(&str) -> io::Result<M>,
        ),
    ) -> Result<Self, BuildError> {
        let owned = options.plan_sources(root, closure)?;
        let fetched = borrow_fetched(&owned);
        let mut cache = Transport::new(fetch);
        let go_vendors = go_vendor::prepare_go_vendors(
            root,
            closure,
            (&target, options.go_vendors, &fetched),
            client,
            (dirs, limits),
            &mut cache,
            modules,
        )?;
        Self::prepare_with(
            root,
            closure,
            (target, go_vendors),
            client,
            dirs,
            Resolved {
                options,
                fetched: &fetched,
            },
            |key| cache.get(key),
        )
    }

    fn prepare_concurrent<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Self, BuildError> {
        Self::reject_go_vendors(&options)?;
        let owned = options.plan_sources(root, closure)?;
        let fetched = borrow_fetched(&owned);
        let transport = SharedTransport::new(fetch).with_limit(LIMIT);
        let go_vendors = Vec::new();
        let (plan, git) = Self::build_plan(
            root,
            closure,
            (&target, &go_vendors),
            client,
            dirs,
            Resolved {
                options,
                fetched: &fetched,
            },
            &transport,
        )?;
        Self::finish_plan(
            root,
            closure,
            (target, go_vendors),
            plan,
            git,
            transport.into_raw_narinfos(),
        )
    }

    // As [Self::prepare], using pre-resolved evaluation-fetched trees and
    // already-staged reviewed Go vendor outputs.
    fn prepare_with<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        (target, go_vendors): (Target, Vec<GoVendorRecord>),
        client: &Client,
        dirs: BuildDirs<'_>,
        resolved: Resolved<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let mut transport = Transport::new(fetch);
        let mut remaining = LIMIT;
        let fetch = |key: &str| {
            let body = transport.get(key);
            let size = match &body {
                Ok(Body::Live(_)) => return body,
                Ok(Body::Memo(bytes)) => bytes.get_ref().len(),
                Err(_) => 0,
            };
            remaining = remaining
                .checked_sub(key.len() + size)
                .ok_or_else(|| io::Error::other("local receipt too large"))?;
            body
        };
        let mut limited = Transport::new(fetch);
        let (plan, git) = Self::build_plan(
            root,
            closure,
            (&target, &go_vendors),
            client,
            dirs,
            resolved,
            &mut limited,
        )?;
        drop(limited);
        Self::finish_plan(
            root,
            closure,
            (target, go_vendors),
            plan,
            git,
            transport.narinfos,
        )
    }

    fn build_plan(
        root: &LocalFlake,
        closure: &FlakeClosure,
        (target, go_vendors): (&Target, &[GoVendorRecord]),
        client: &Client,
        dirs: BuildDirs<'_>,
        Resolved { options, fetched }: Resolved<'_>,
        transport: impl CacheTransport,
    ) -> Result<(ClosurePlan, Option<[u8; 32]>), BuildError> {
        let output = target.output();
        #[cfg(not(target_os = "linux"))]
        if !go_vendors.is_empty() {
            return Err(Unsupported("vendored Go modules require Linux".into()));
        }
        #[cfg(target_os = "linux")]
        let vendor_nars = go_vendor::load_vendor_nars(closure, dirs.store, go_vendors)?;
        #[cfg(target_os = "linux")]
        let fixed = if vendor_nars.is_empty() {
            FixedOutputNars::default()
        } else {
            FixedOutputNars::new(
                vendor_nars
                    .iter()
                    .map(|(path, nar)| (path.clone(), nar.as_slice()))
                    .collect(),
                go_vendor::MAX_VENDOR_NARS_BYTES,
            )?
        };
        #[cfg(not(target_os = "linux"))]
        let fixed = FixedOutputNars::default();
        let mut git = None;
        if let Some(trees) = options.shallow_git {
            git =
                Some(trees.verify_selection(root, closure, matches!(target, Target::Source(_)))?);
        }
        let sources = with_fetched(root.source_nars(closure)?, fetched);
        let goal = if *target == Target::DevShell {
            Goal::DevShell
        } else {
            Goal::Package(Some(output))
        };
        let plan = ClosurePlan::for_goal_with_transport(
            closure,
            goal,
            client,
            dirs.as_tuple(),
            LocalInputs {
                sources: Cow::Owned(sources),
                git: options.shallow_git,
                fixed_nars: &fixed,
                public_go_proxy: options.public_go_proxy,
                sandboxed: true,
                cores: options.cores,
                max_jobs: options.max_jobs,
                fixed_builders: options.fixed_builders,
                recorded: options.recorded,
                narinfos: options.narinfos,
                signed_store: options.signed_store,
                shared_inputs: options.shared_inputs,
                present: options.present,
                earlier: options.earlier,
                restoring: options.restoring,
            },
            transport,
        )?;
        Ok((plan, git))
    }

    fn finish_plan(
        root: &LocalFlake,
        closure: &FlakeClosure,
        (target, go_vendors): (Target, Vec<GoVendorRecord>),
        plan: ClosurePlan,
        git: Option<[u8; 32]>,
        raw_narinfos: std::collections::HashMap<String, Option<Vec<u8>>>,
    ) -> Result<Self, BuildError> {
        if matches!(target, Target::Package(_))
            && plan.builds().is_empty()
            && plan.fetches().is_empty()
            && plan.reused().is_empty()
            && go_vendors.is_empty()
        {
            return Err(Unsupported(
                "fully cached packages use substitution receipts".into(),
            ));
        }
        let mut narinfos = BTreeMap::new();
        for (key, body) in raw_narinfos {
            let text = body
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| Invalid(format!("invalid metadata for {key}")))?;
            narinfos.insert(key, text);
        }
        let inputs = Inputs {
            snapshot: root.nar_hash().to_owned(),
            git,
            attribute: closure.attribute.clone(),
            drv: closure.drv_path.clone(),
            target,
            store_path: plan.store_path().to_owned(),
            go_vendors,
            narinfos,
        };
        // Use the actual JSON encoder before authorizing any work. Only the
        // two fixed-width SHA-256 fields are unknown until a node is built.
        let mut built = Vec::new();
        for drv in plan.builds() {
            let node = &closure.derivations[drv];
            let outputs = &node.json["outputs"];
            if !outputs
                .as_object()
                .is_some_and(|map| map.len() == node.outputs.len())
            {
                return Err(Invalid(format!("inconsistent local outputs for {drv}")));
            }
            for (name, path) in &node.outputs {
                // A fixed output has a hash there. The graph derived its path.
                if !plan.network_builds().contains(drv)
                    && outputs[name]["path"].as_str() != Some(super::store_name(path)?)
                {
                    return Err(Invalid(format!("inconsistent local output for {drv}")));
                }
                built.push(LocalBuild {
                    drv: drv.clone(),
                    output: name.clone(),
                    store_path: path.clone(),
                    recipe_id: hex::encode([0; 32]),
                    nar_hash: crate::derivation::store::nix32(&[0; 32]),
                });
            }
        }
        let fetched: Vec<_> = plan
            .fetches()
            .iter()
            .chain(plan.reused())
            .map(|drv| FetchedOutput {
                drv: drv.clone(),
                store_path: closure.derivations[drv].outputs["out"].clone(),
                nar_hash: crate::derivation::store::nix32(&[0; 32]),
            })
            .collect();
        let preview = Record {
            version: VERSION,
            inputs,
            built,
            fetched,
        };
        preview.write_to(io::sink())?;
        Ok(RecordedPlan {
            plan,
            inputs: preview.inputs,
            taken: None,
        })
    }

    /// Take builds of this plan that `finished` has instead of running them again.
    /// They are no longer in [ClosurePlan::builds] then. An output that evaluation
    /// read has to be the same one in the build, and a builder doesn't always make
    /// the same bytes twice, so do this with the receipts of such outputs.
    ///
    /// As in Nix, the same derivation is the same build. What ran may still differ from
    /// what this plan would run: each plan has the sandbox's `/bin/sh` from the package
    /// or shell that it is for, and an input that was built for `finished` can come
    /// signed from a cache here, with other bytes. A build is only taken if all local
    /// builds that it needs were taken too. Its outputs are copied into this plan's own
    /// build directory and checked there against the receipt. The new receipt lists
    /// them like all other builds, with the [LocalBuild::recipe_id] of this plan. What
    /// can't be taken is built as usual. No builder runs here. Call it once, before
    /// authorizing the plan.
    pub fn take_finished(&mut self, finished: &super::FinishedBuilds) -> Result<(), BuildError> {
        self.taken = Some(self.plan.take_finished(finished)?);
        Ok(())
    }

    /// Fresh build state, but for what [Self::take_finished] took.
    fn state(&mut self) -> BuildCache {
        self.taken.take().unwrap_or_else(BuildCache::recording)
    }

    /// Inspect every builder and input before explicitly authorizing this plan.
    pub fn plan(&self) -> &ClosurePlan {
        &self.plan
    }

    /// Run [ClosurePlan::execute_trusted] with fresh private build state.
    /// The caller must authorize the entire plan and keep all objects immutable
    /// and exclusively held through use. Publish only after success.
    /// Rejects a plan requiring downloads before starting any builder.
    pub fn execute_trusted(
        self,
        output: &Path,
        prefix: &Path,
    ) -> Result<(ClosureReport, LocalBuildReceipt), BuildError> {
        let (package, receipt) = self.realize_trusted()?;
        Ok((package.relocate(output, prefix)?, receipt))
    }

    fn require_no_downloads(&self) -> Result<(), BuildError> {
        if !self.plan.fetches().is_empty() {
            return Err(Unsupported(
                "local plan requires explicit fixed-output downloads".into(),
            ));
        }
        Ok(())
    }

    /// As [Self::execute_trusted], also authorizing the plan's native
    /// fixed-output downloads. Follow [crate::Fetcher::new] for the upstream
    /// transport. Downloaded objects must be retained with the build outputs.
    pub fn execute_trusted_with_downloads<R: Read>(
        self,
        upstream: impl FnMut(&str) -> io::Result<R>,
        output: &Path,
        prefix: &Path,
    ) -> Result<(ClosureReport, LocalBuildReceipt), BuildError> {
        let (package, receipt) = self.realize_trusted_with_downloads(upstream)?;
        Ok((package.relocate(output, prefix)?, receipt))
    }

    /// Like [Self::execute_trusted_with_downloads] with a [crate::Request]
    /// transport as for [crate::Fetcher::with_requests].
    pub fn execute_trusted_with_requests<R: Read>(
        self,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        output: &Path,
        prefix: &Path,
    ) -> Result<(ClosureReport, LocalBuildReceipt), BuildError> {
        let (package, receipt) = self.realize_trusted_with_requests(send)?;
        Ok((package.relocate(output, prefix)?, receipt))
    }

    /// Build as in [Self::execute_trusted] but keep the original runtime
    /// closure for [LocalPackage::sandboxed_app]. Review all builders first.
    /// No downloads are authorized. Publish only after successful selection.
    pub fn realize_trusted(self) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        self.require_no_downloads()?;
        self.realize_trusted_with_downloads(no_upstream)
    }

    /// Like [Self::realize_trusted], also authorizing the planned fixed
    /// downloads under [Self::execute_trusted_with_downloads]'s policy.
    pub fn realize_trusted_with_downloads<R: Read>(
        self,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        self.realize_package_with_fetcher(super::execute::get_upstream(upstream))
    }

    /// Like [Self::realize_trusted_with_downloads] with a [crate::Request]
    /// transport as for [crate::Fetcher::with_requests].
    pub fn realize_trusted_with_requests<R: Read>(
        self,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        self.realize_package_with_fetcher(super::execute::send_upstream(send))
    }

    /// Like [Self::realize_trusted_with_requests], asking the host about the
    /// Go modules that nothing approves yet. Plan with
    /// [crate::PublicGoProxy::undecided], or such a plan is refused already.
    ///
    /// Only what the sources with their `go.sum` files need is fetched and
    /// built before the question, never a Go module. `ask` gets all requests
    /// in one call, and `true` allows exactly the listed modules for this run.
    /// Anything else stops it with nothing sent to the Go proxy. `ask` is
    /// called again only for a source that itself needs Go modules, or if a Go
    /// fetch takes over from another recipe that refuses its input.
    pub fn realize_trusted_asking<R: Read>(
        self,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        ask: impl FnMut(&[crate::GoProxyRequest]) -> Result<bool, BuildError>,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        self.realize_trusted_choosing(send, super::execute::all_or_none(ask))
    }

    /// Like [Self::realize_trusted_asking], for a host that says which modules
    /// the proxy may be asked for. `None` stops the run with nothing sent, and so
    /// does a list without one of the [crate::GoProxyRequest::required] modules.
    /// Any other module that the list lacks is never sent. The run fails if it
    /// needs that one after all. What nobody asked about is not allowed by it.
    pub fn realize_trusted_choosing<R: Read>(
        self,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        choose: impl FnMut(&[crate::GoProxyRequest]) -> Result<Option<crate::PublicGoProxy>, BuildError>,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        let upstream = super::execute::send_upstream(send);
        self.realize_package_with_fetcher(super::execute::asking(upstream, choose))
    }

    fn realize_package_with_fetcher(
        mut self,
        upstream: impl super::execute::IntoFetcher,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        if !matches!(self.inputs.target, Target::Package(_)) {
            return Err(Invalid("expected a package plan".into()));
        }
        let mut cache = self.state();
        let result = self.plan.realize_with_fetcher(&mut cache, upstream)?;
        let package = LocalPackage::new(self.plan, result, &self.inputs);
        let receipt = Self::receipt(self.inputs, cache, package.result.fetched.clone());
        Ok((package, receipt))
    }

    /// Fetch and build a plan from [LocalFlake::plan_dev_shell_recorded] as
    /// [ClosurePlan::execute_dev_shell_trusted] does, with fresh private
    /// build state, and plan the shell over the result. This authorizes every
    /// builder and the planned fixed-output downloads, under
    /// [Self::execute_trusted_with_downloads]'s transport policy. Neither
    /// stdenv setup nor the command runs here. Publish the receipt only after
    /// success and keep the private store and builds immutable while in use.
    pub fn realize_dev_shell_trusted_with_downloads<R: Read>(
        self,
        closure: &FlakeClosure,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(DevShellPlan, LocalBuildReceipt), BuildError> {
        self.realize_dev_shell_with_fetcher(closure, super::execute::get_upstream(upstream))
    }

    /// Like [Self::realize_dev_shell_trusted_with_downloads] with a
    /// [crate::Request] transport as for [crate::Fetcher::with_requests].
    pub fn realize_dev_shell_trusted_with_requests<R: Read>(
        self,
        closure: &FlakeClosure,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<(DevShellPlan, LocalBuildReceipt), BuildError> {
        self.realize_dev_shell_with_fetcher(closure, super::execute::send_upstream(send))
    }

    /// Like [Self::realize_dev_shell_trusted_with_requests], asking the host
    /// about Go modules as [Self::realize_trusted_asking] does.
    pub fn realize_dev_shell_trusted_asking<R: Read>(
        self,
        closure: &FlakeClosure,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        ask: impl FnMut(&[crate::GoProxyRequest]) -> Result<bool, BuildError>,
    ) -> Result<(DevShellPlan, LocalBuildReceipt), BuildError> {
        self.realize_dev_shell_trusted_choosing(closure, send, super::execute::all_or_none(ask))
    }

    /// Like [Self::realize_dev_shell_trusted_with_requests], with a choice of Go
    /// modules as in [Self::realize_trusted_choosing].
    pub fn realize_dev_shell_trusted_choosing<R: Read>(
        self,
        closure: &FlakeClosure,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        choose: impl FnMut(&[crate::GoProxyRequest]) -> Result<Option<crate::PublicGoProxy>, BuildError>,
    ) -> Result<(DevShellPlan, LocalBuildReceipt), BuildError> {
        let upstream = super::execute::send_upstream(send);
        self.realize_dev_shell_with_fetcher(closure, super::execute::asking(upstream, choose))
    }

    fn realize_dev_shell_with_fetcher(
        mut self,
        closure: &FlakeClosure,
        upstream: impl super::execute::IntoFetcher,
    ) -> Result<(DevShellPlan, LocalBuildReceipt), BuildError> {
        if self.inputs.target != Target::DevShell || closure.drv_path != self.inputs.drv {
            return Err(Invalid("expected the planned development shell".into()));
        }
        let mut cache = self.state();
        let result = self.plan.realize_with_fetcher(&mut cache, upstream)?;
        let shell = DevShellPlan::new(closure, &result.closure)?;
        let shell = shell.with_signed(self.plan.signed_objects());
        Ok((shell, Self::receipt(self.inputs, cache, result.fetched)))
    }

    /// Capture a trusted producer's original file or directory as in
    /// [ClosurePlan::execute_source_trusted]. Authorize all builders in
    /// [Self::plan] first. Refuses downloads before any builder starts.
    pub fn execute_source_trusted(self) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        self.require_no_downloads()?;
        self.execute_source_trusted_with_downloads(no_upstream)
    }

    /// Also authorize the native downloads in [Self::plan]. Apply the
    /// transport policy of [Self::execute_trusted_with_downloads].
    pub fn execute_source_trusted_with_downloads<R: Read>(
        self,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        self.execute_source_with_cache(&mut BuildCache::recording(), upstream)
    }

    /// Like [Self::execute_source_trusted_with_downloads] with a
    /// [crate::Request] transport as for [crate::Fetcher::with_requests].
    pub fn execute_source_trusted_with_requests<R: Read>(
        self,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        self.execute_source_with_cache_requests(&mut BuildCache::recording(), send)
    }

    /// Like [Self::execute_source_trusted_with_requests], with a choice of Go
    /// modules as in [Self::realize_trusted_choosing]. `builds` holds what earlier
    /// calls with it built in the same [BuildDirs], which this one reuses. The
    /// receipt still lists every build in this plan's graph.
    pub fn execute_source_trusted_choosing<R: Read>(
        self,
        builds: &mut BuildCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
        choose: impl FnMut(&[crate::GoProxyRequest]) -> Result<Option<crate::PublicGoProxy>, BuildError>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        let upstream = super::execute::send_upstream(send);
        self.execute_source_with_fetcher(builds, super::execute::asking(upstream, choose))
    }

    // As above, reusing the builds of earlier recorded runs in `cache`.
    // The receipt still lists every build in this plan's graph.
    fn execute_source_with_cache<R: Read>(
        self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        self.execute_source_with_fetcher(cache, super::execute::get_upstream(upstream))
    }

    fn execute_source_with_cache_requests<R: Read>(
        self,
        cache: &mut BuildCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        self.execute_source_with_fetcher(cache, super::execute::send_upstream(send))
    }

    fn execute_source_with_fetcher(
        mut self,
        cache: &mut BuildCache,
        upstream: impl super::execute::IntoFetcher,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        if !matches!(self.inputs.target, Target::Source(_)) {
            return Err(Invalid("expected an evaluation source plan".into()));
        }
        cache.absorb(self.state());
        cache.recording = Some(Vec::new());
        let result = self.plan.realize_with_fetcher(cache, upstream);
        let built = cache.recording.take().expect("recorded execution");
        let result = result?;
        let snapshot = self.plan.capture_source(&result.closure)?;
        Ok((
            snapshot,
            LocalBuildReceipt(Record {
                version: VERSION,
                inputs: self.inputs,
                built,
                fetched: result.fetched,
            }),
        ))
    }

    fn receipt(
        inputs: Inputs,
        cache: BuildCache,
        fetched: Vec<FetchedOutput>,
    ) -> LocalBuildReceipt {
        LocalBuildReceipt(Record {
            version: VERSION,
            inputs,
            built: cache.recording.expect("recorded execution"),
            fetched,
        })
    }
}

fn no_upstream(_: &str) -> io::Result<io::Empty> {
    Err(io::Error::other("unexpected download"))
}

impl LocalBuildReceipt {
    /// Original, logical store path of the exact selected output. Empty for
    /// a development shell, which selects no output of its own.
    pub fn store_path(&self) -> &str {
        &self.0.inputs.store_path
    }

    /// The `.drv` path of the selected package or evaluation source.
    pub fn drv_path(&self) -> &str {
        &self.0.inputs.drv
    }

    /// The selected output name.
    pub fn output(&self) -> &str {
        self.0.inputs.target.output()
    }

    /// Every output the recorded run built locally. Empty when signed cache
    /// objects supplied the whole closure.
    pub fn built(&self) -> &[LocalBuild] {
        &self.0.built
    }

    /// Every fixed output the recorded run downloaded.
    pub fn fetched(&self) -> &[FetchedOutput] {
        &self.0.fetched
    }

    /// Re-plan offline with the independently authenticated snapshot,
    /// selected `(closure, output_name)` and trusted signing keys. Recheck every
    /// recipe and original output before relocating into a fresh `(output, prefix)` as in
    /// [ClosurePlan::execute_trusted]. Pass [PlanOptions] to supply the same
    /// fetched trees, current Go module approvals, or demand-verified shallow
    /// Git trees; receipts grant no approvals on their own. Keep the same
    /// private store and builds exclusively held, immutable and protected from
    /// GC. No builder or download is available, including on any verification
    /// failure.
    pub fn replay(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        CheckedObjects::unless_failed(options.checked, || {
            self.restore_package(root, package.0, package.1, client, dirs, options)?
                .relocate(destination.0, destination.1)
        })
    }

    /// Reverify the original package for a sandboxed app under [Self::replay]'s
    /// trust and lifetime requirements. No builder, download or relocation runs.
    pub fn restore_package(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        output: &str,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
    ) -> Result<LocalPackage, BuildError> {
        let (plan, result) = self.restore(
            root,
            closure,
            Target::Package(output.to_owned()),
            client,
            dirs,
            options,
        )?;
        Ok(LocalPackage::new(plan, result, &self.0.inputs))
    }

    /// Recheck a development shell recorded by
    /// [RecordedPlan::realize_dev_shell_trusted_with_downloads] against the
    /// independently authenticated snapshot, closure and cache keys, then plan
    /// the shell again. Pass [PlanOptions] to supply the same fetched trees,
    /// current Go module approvals, or demand-verified shallow Git trees. As in
    /// [Self::replay], keep the same private store and builds exclusively held
    /// and immutable. No builder or download runs.
    pub fn restore_dev_shell(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
    ) -> Result<DevShellPlan, BuildError> {
        CheckedObjects::unless_failed(options.checked, || {
            let (plan, result) =
                self.restore(root, closure, Target::DevShell, client, dirs, options)?;
            let shell = DevShellPlan::new(closure, &result.closure)?;
            Ok(shell.with_signed(plan.signed_objects()))
        })
    }

    /// Recheck the exact producer output against the independently trusted
    /// snapshot, graph and cache keys. Pass [PlanOptions] to supply the same
    /// fetched trees, current Go module approvals, or demand-verified shallow
    /// Git trees. As in [Self::replay], retain the raw private trees
    /// exclusively. No builder, download or relocation runs.
    pub fn replay_source(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
    ) -> Result<SourceSnapshot, BuildError> {
        CheckedObjects::unless_failed(options.checked, || {
            let target = Target::source(producer)?;
            let (plan, result) = self.restore(root, producer, target, client, dirs, options)?;
            plan.capture_source(&result.closure)
        })
    }

    fn restore(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
    ) -> Result<(ClosurePlan, Realization), BuildError> {
        CheckedObjects::unless_failed(options.checked, || {
            let owned = options.plan_sources(root, closure)?;
            let fetched = &borrow_fetched(&owned);
            let resolved = Resolved { options, fetched };
            self.restore_with(root, closure, target, client, dirs, resolved)
        })
    }

    // As [Self::restore], using pre-resolved evaluation-fetched trees.
    fn restore_with(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        dirs: BuildDirs<'_>,
        Resolved { options, fetched }: Resolved<'_>,
    ) -> Result<(ClosurePlan, Realization), BuildError> {
        let inputs = &self.0.inputs;
        // A tree fetched after this plan was recorded, for example by a
        // later evaluation that reaches the same producer, must not
        // displace a source the plan took from the signed cache.
        let all_fetched = fetched;
        let fetched = unprobed(all_fetched, &inputs.narinfos);
        let fetched = &fetched;
        let output = inputs.target.output();
        let git = options.shallow_git.and_then(|trees| trees.binding);
        // A development shell has no selected output, only its derivation.
        let selected = match target {
            Target::DevShell => Some(&inputs.store_path).filter(|path| path.is_empty()),
            _ => closure
                .derivations
                .get(&closure.drv_path)
                .and_then(|d| d.outputs.get(output)),
        };
        if git != inputs.git
            || target != inputs.target
            || !(options.other_sources || root.nar_hash() == inputs.snapshot)
            || closure.attribute != inputs.attribute
            || closure.drv_path != inputs.drv
            || selected != Some(&inputs.store_path)
        {
            return Err(Invalid("local receipt selection mismatch".into()));
        }
        #[cfg(not(target_os = "linux"))]
        if !inputs.go_vendors.is_empty() {
            return Err(Unsupported("vendored Go modules require Linux".into()));
        }
        #[cfg(target_os = "linux")]
        go_vendor::verify_approved_vendors(
            root,
            closure,
            all_fetched,
            &inputs.go_vendors,
            options.go_vendors,
        )?;
        // A newly approved sibling may sort before the recorded fetcher for
        // the same fixed output. Only narrow the current policy here. The
        // planner still checks the entire recipe and the graph checks its drv.
        let restricted = options.public_go_proxy.map(|proxy| {
            proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()))
        });
        let narrowed = PlanOptions {
            inputs: None,
            fetches: None,
            public_go_proxy: restricted.as_ref(),
            shallow_git: options.shallow_git,
            cores: options.cores,
            max_jobs: options.max_jobs,
            fixed_builders: match options.fixed_builders {
                FixedBuilders::Refuse => FixedBuilders::Refuse,
                _ => FixedBuilders::Replay,
            },
            recorded: &self.0.fetched,
            narinfos: Some(&inputs.narinfos),
            signed_store: options.signed_store,
            shared_inputs: options.shared_inputs,
            present: options.present,
            other_sources: options.other_sources,
            earlier: None,
            checked: None,
            restoring: options.checked.filter(|_| !options.present),
            #[cfg(target_os = "linux")]
            go_vendors: &[],
        };
        let mut recorded = RecordedPlan::prepare_with(
            root,
            closure,
            (target, inputs.go_vendors.clone()),
            client,
            dirs,
            Resolved {
                options: narrowed,
                fetched,
            },
            |key| match inputs.narinfos.get(key) {
                Some(Some(body)) if key.ends_with(".narinfo") => Ok(body.as_bytes()),
                Some(None) if key.ends_with(".narinfo") => Err(io::ErrorKind::NotFound.into()),
                _ => Err(crate::MissingOfflineInput::new(key).into()),
            },
        )?;
        if options.other_sources {
            recorded.inputs.snapshot.clone_from(&inputs.snapshot);
        }
        if &recorded.inputs != inputs {
            return Err(Invalid("changed local receipt inputs".into()));
        }
        let plan = recorded.plan;
        let (objects, built) = if let Some(roots) = &plan.shell_inputs {
            match &plan.graph {
                Some(graph) => {
                    let (outputs, built) = graph.replay_each(&self.0.built, &self.0.fetched)?;
                    (
                        plan.shell_closure(roots, outputs.iter().flat_map(|o| o.values()))?,
                        built,
                    )
                }
                None if self.0.built.is_empty() && self.0.fetched.is_empty() => {
                    (plan.shell_closure(roots, [])?, Vec::new())
                }
                None => return Err(Invalid("unexpected local outputs for cached shell".into())),
            }
        } else if let Some(graph) = &plan.graph {
            let (mut outputs, built) = graph.replay(&self.0.built, &self.0.fetched)?;
            let root = outputs
                .remove(output)
                .ok_or_else(|| Invalid("missing local root output".into()))?;
            (root.runtime_closure, built)
        } else {
            if !self.0.built.is_empty() || !self.0.fetched.is_empty() {
                return Err(Invalid("unexpected local outputs for cached source".into()));
            }
            (plan.runtime_closure()?, Vec::new())
        };
        // As in a cold realization, local outputs join the system store
        // at their original paths, checked against their recorded hashes.
        let objects = if plan.system {
            super::system::publish(objects)?
        } else {
            objects
        };
        let result = Realization {
            closure: objects,
            cached: plan.cached.clone(),
            fetched: self.0.fetched.clone(),
            built,
        };
        Ok((plan, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_roots_own_sources_win_over_fetched_trees() {
        let own = BTreeMap::from([("/nix/store/a".to_owned(), &b"own"[..])]);
        let fetched = BTreeMap::from([
            ("/nix/store/a".to_owned(), SourceNar::Bytes(b"fetched")),
            ("/nix/store/b".to_owned(), SourceNar::Bytes(b"extra")),
        ]);
        let merged = with_fetched(SourceNar::all(&own), &fetched);
        assert!(merged["/nix/store/a"].is(b"own"));
        assert!(merged["/nix/store/b"].is(b"extra"));
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn a_source_planned_from_the_cache_stays_there_on_restore() {
        let hit = "/nix/store/0c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-hit";
        let miss = "/nix/store/1c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-miss";
        let new = "/nix/store/2c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-new";
        let fetched = BTreeMap::from([
            (hit.to_owned(), SourceNar::Bytes(b"a")),
            (miss.to_owned(), SourceNar::Bytes(b"b")),
            (new.to_owned(), SourceNar::Bytes(b"c")),
        ]);
        let narinfos = BTreeMap::from([
            (
                "0c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f.narinfo".to_owned(),
                Some(String::new()),
            ),
            ("1c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f.narinfo".to_owned(), None),
        ]);
        let kept = unprobed(&fetched, &narinfos);
        assert_eq!(kept.keys().collect::<Vec<_>>(), [new]);
    }
}
