//! Offline reuse of an explicitly authorized local build.
use super::{Body, Transport, execute::Realization};
use crate::{
    BuildCache, BuildError, ClosurePlan, ClosureReport, DevShellPlan, FetchedOutput, LocalBuild,
    LocalFlake, PublicGoProxy,
};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::{Client, source::SourceSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

mod imports;
mod persistence;
mod shallow;
pub use imports::DerivationImports;

#[derive(Clone, Copy)]
enum Extra<'a> {
    Go(&'a PublicGoProxy),
    Git(&'a crate::ShallowGitSources<'a>),
}

// Trees fetched during evaluation, as [crate::LockedFetches::plan_sources]
// selects them for one closure. The planner verifies each store identity.
type Fetched<'a> = BTreeMap<String, &'a [u8]>;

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
        sources.entry(path.clone()).or_insert(nar);
    }
    sources
}

// Bound the complete wire format, including JSON escaping and local records.
const LIMIT: usize = 16 * 1024 * 1024;

// Vendoring runs the signed Go toolchain in the Linux program sandbox.
#[cfg(target_os = "linux")]
mod go_vendor;
#[cfg(target_os = "linux")]
pub use go_vendor::GoVendorPackage;

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Inputs {
    snapshot: String,
    git: Option<[u8; 32]>,
    attribute: String,
    drv: String,
    target: Target,
    store_path: String,
    // None records an actual NotFound. An absent key is always an error.
    narinfos: BTreeMap<String, Option<String>>,
}

const VERSION: u32 = 8;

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
    GoVendor {
        package: String,
        drv: String,
        toolchain: String,
    },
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
            Self::GoVendor { package, .. } => package,
            Self::Package(name) | Self::Source(name) => name,
            Self::DevShell => "",
        }
    }
}

impl LocalFlake {
    /// Like [Self::plan] for a selected `(closure, output_name)`. Retain signed
    /// metadata and definite cache misses for offline replay. Supports multi-output
    /// builds and native fixed-output downloads. Inspect [ClosurePlan::fetches]
    /// before authorizing downloads via [RecordedPlan::execute_trusted_with_downloads].
    /// For fully cached packages use [ClosurePlan::substitute_recorded].
    pub fn plan_recorded<R: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            (store, builds),
            None,
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell], retaining signed metadata and definite
    /// cache misses so [LocalBuildReceipt::restore_dev_shell] can check the
    /// same inputs again offline. A fully cached shell is also recorded.
    /// Inspect [ClosurePlan::builds] and [ClosurePlan::fetches] before
    /// authorizing [RecordedPlan::realize_dev_shell_trusted_with_downloads].
    pub fn plan_dev_shell_recorded<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::DevShell,
            client,
            directories,
            None,
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell_recorded], also supplying the trees
    /// `fetches` fetched while evaluating `closure`. Restore the receipt with
    /// [LocalBuildReceipt::restore_dev_shell_with_fetches] and the same trees.
    pub fn plan_dev_shell_recorded_with_fetches<R: Read, F, T: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        RecordedPlan::prepare_with(
            self,
            closure,
            Target::DevShell,
            client,
            directories,
            (None, &fetched),
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell_recorded], with the host's explicit public
    /// Go module approvals, as [Self::plan_recorded_with_public_go_proxy]
    /// takes them for a package. The callback only accesses the signed
    /// cache. Inspect [ClosurePlan::fetches] before supplying a separately
    /// constrained upstream to
    /// [RecordedPlan::realize_dev_shell_trusted_with_downloads]. Restore the
    /// receipt with [LocalBuildReceipt::restore_dev_shell_with_public_go_proxy].
    pub fn plan_dev_shell_recorded_with_public_go_proxy<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::DevShell,
            client,
            directories,
            Some(Extra::Go(proxy)),
            fetch,
        )
    }

    /// Like [Self::plan_dev_shell_recorded_with_public_go_proxy], also
    /// supplying the trees `fetches` fetched while evaluating `closure`.
    /// Restore with
    /// [LocalBuildReceipt::restore_dev_shell_with_public_go_proxy_and_fetches].
    pub fn plan_dev_shell_recorded_with_public_go_proxy_and_fetches<R: Read, F, T: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        (proxy, fetches): (&PublicGoProxy, &crate::LockedFetches<'_, F>),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        RecordedPlan::prepare_with(
            self,
            closure,
            Target::DevShell,
            client,
            directories,
            (Some(Extra::Go(proxy)), &fetched),
            fetch,
        )
    }

    /// Like [Self::plan_recorded], with the host's explicit public Go module
    /// approvals. The callback only accesses the signed cache. Inspect
    /// [ClosurePlan::fetches] before supplying a separately constrained
    /// upstream to [RecordedPlan::execute_trusted_with_downloads].
    pub fn plan_recorded_with_public_go_proxy<R: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            Some(Extra::Go(proxy)),
            fetch,
        )
    }

    /// Like [Self::plan_recorded], also supplying the trees `fetches`
    /// fetched while evaluating `closure`, for example through
    /// [Self::resolve_installable_with_fetches]. Restore the receipt with
    /// [LocalBuildReceipt::restore_package_with_fetches] and the same trees.
    pub fn plan_recorded_with_fetches<R: Read, F, T: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        RecordedPlan::prepare_with(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            (None, &fetched),
            fetch,
        )
    }

    /// Like [Self::plan_recorded_with_public_go_proxy], also supplying the
    /// trees `fetches` fetched while evaluating `closure`. Restore with
    /// [LocalBuildReceipt::restore_package_with_public_go_proxy_and_fetches].
    pub fn plan_recorded_with_public_go_proxy_and_fetches<R: Read, F, T: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        (proxy, fetches): (&PublicGoProxy, &crate::LockedFetches<'_, F>),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        RecordedPlan::prepare_with(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            (Some(Extra::Go(proxy)), &fetched),
            fetch,
        )
    }
}

impl RecordedPlan {
    /// Record the exact named output requested by a generated import.
    /// Authenticate the snapshot and producer as for [LocalFlake::plan].
    /// Planning installs signed cache hits but never starts a builder.
    /// A fully cached source can also be recorded without relocation.
    pub fn for_source<R: Read>(
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::prepare(
            root,
            producer,
            Target::source(producer)?,
            client,
            (store, builds),
            None,
            fetch,
        )
    }

    /// Like [Self::for_source], also supplying the trees `fetches` fetched
    /// while evaluating, for a producer approved inside
    /// [LocalFlake::resolve_with_imports_trusted_with_fetches]. Replay with
    /// [LocalBuildReceipt::replay_source_with_fetches] and the same trees.
    pub fn for_source_with_fetches<R: Read, F, T: Read>(
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(producer)?;
        Self::prepare_with(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            (None, &fetched),
            fetch,
        )
    }

    fn prepare<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        extra: Option<Extra<'_>>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::prepare_with(
            root,
            closure,
            target,
            client,
            directories,
            (extra, &BTreeMap::new()),
            fetch,
        )
    }

    // As [Self::prepare], also planning trees fetched during evaluation.
    fn prepare_with<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        (extra, fetched): (Option<Extra<'_>>, &Fetched<'_>),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let output = target.output();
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
        let mut git = None;
        let plan = match extra {
            Some(Extra::Git(trees)) => {
                git = Some(trees.verify_selection(
                    root,
                    closure,
                    matches!(target, Target::Source(_)),
                )?);
                ClosurePlan::with_local_inputs(
                    closure,
                    Some(output),
                    client,
                    directories,
                    super::LocalInputs {
                        sources: std::borrow::Cow::Owned(with_fetched(
                            root.plan_sources(closure)?,
                            fetched,
                        )),
                        git: Some(trees),
                        fixed_nars: &super::FixedOutputNars::default(),
                        public_go_proxy: None,
                    },
                    fetch,
                )?
            }
            Some(Extra::Go(proxy)) => {
                let sources = with_fetched(root.plan_sources(closure)?, fetched);
                if target == Target::DevShell {
                    ClosurePlan::for_dev_shell_with_public_go_proxy(
                        closure,
                        client,
                        directories,
                        &sources,
                        proxy,
                        fetch,
                    )?
                } else {
                    ClosurePlan::with_public_go_proxy(
                        closure,
                        Some(output),
                        client,
                        directories,
                        &sources,
                        proxy,
                        fetch,
                    )?
                }
            }
            None if !fetched.is_empty() => {
                if matches!(target, Target::GoVendor { .. }) {
                    return Err(Unsupported(
                        "vendored Go modules with evaluation-fetched sources".into(),
                    ));
                }
                let sources = with_fetched(root.plan_sources(closure)?, fetched);
                if target == Target::DevShell {
                    ClosurePlan::for_dev_shell(closure, client, directories, &sources, fetch)?
                } else {
                    ClosurePlan::with_sources(
                        closure,
                        Some(output),
                        client,
                        directories.0,
                        directories.1,
                        &sources,
                        fetch,
                    )?
                }
            }
            None if target == Target::DevShell => {
                root.plan_dev_shell(closure, client, directories, fetch)?
            }
            #[cfg(target_os = "linux")]
            None if matches!(target, Target::GoVendor { .. }) => {
                target.plan_with_vendor(root, closure, client, directories, fetch)?
            }
            #[cfg(not(target_os = "linux"))]
            None if matches!(target, Target::GoVendor { .. }) => {
                return Err(Unsupported("vendored Go modules require Linux".into()));
            }
            None => root.plan(
                closure,
                Some(output),
                client,
                directories.0,
                directories.1,
                fetch,
            )?,
        };
        if matches!(target, Target::Package(_) | Target::GoVendor { .. })
            && plan.builds().is_empty()
            && plan.fetches().is_empty()
        {
            return Err(Unsupported(
                "fully cached packages use substitution receipts".into(),
            ));
        }
        let mut narinfos = BTreeMap::new();
        for (key, body) in transport.narinfos {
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
                if outputs[name]["path"].as_str() != Some(super::store_name(path)?) {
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
        })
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
        if !matches!(
            self.inputs.target,
            Target::Package(_) | Target::GoVendor { .. }
        ) {
            return Err(Invalid("expected a package plan".into()));
        }
        let mut cache = BuildCache::recording();
        let result = self.plan.realize(&mut cache, upstream)?;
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
        if self.inputs.target != Target::DevShell || closure.drv_path != self.inputs.drv {
            return Err(Invalid("expected the planned development shell".into()));
        }
        let mut cache = BuildCache::recording();
        let result = self.plan.realize(&mut cache, upstream)?;
        let shell = DevShellPlan::new(closure, &result.closure)?;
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

    // As above, reusing the builds of earlier recorded runs in `cache`.
    // The receipt still lists every build in this plan's graph.
    fn execute_source_with_cache<R: Read>(
        self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(SourceSnapshot, LocalBuildReceipt), BuildError> {
        if !matches!(self.inputs.target, Target::Source(_)) {
            return Err(Invalid("expected an evaluation source plan".into()));
        }
        cache.recording = Some(Vec::new());
        let result = self.plan.realize(cache, upstream);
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
    /// [ClosurePlan::execute_trusted]. Keep the same private store and builds
    /// exclusively held, immutable and protected from GC. No builder or
    /// download is available, including on any verification failure.
    pub fn replay(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        store: &Path,
        builds: &Path,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        self.restore_package(root, package, client, (store, builds))?
            .relocate(destination.0, destination.1)
    }

    /// Reverify the original package for a sandboxed app under [Self::replay]'s
    /// trust and lifetime requirements. No builder, download or relocation runs.
    pub fn restore_package(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
    ) -> Result<LocalPackage, BuildError> {
        self.restore_package_with_policy(root, package, client, directories, None)
    }

    /// Like [Self::restore_package], for a package recorded by
    /// [LocalFlake::plan_recorded_with_fetches]. Supply the same fetched
    /// trees, for example from the offline source cache.
    pub fn restore_package_with_fetches<F, T: Read>(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
    ) -> Result<LocalPackage, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(package.0)?;
        self.restore_package_with(root, package, client, directories, (None, &fetched))
    }

    /// Like [Self::replay], with current host approvals for the Go recipes
    /// selected by [LocalFlake::plan_recorded_with_public_go_proxy]. The
    /// receipt grants no approvals. Missing or revoked permissions fail
    /// offline without calling a builder or an upstream transport.
    pub fn replay_with_public_go_proxy(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        self.restore_package_with_public_go_proxy(root, package, client, directories, proxy)?
            .relocate(destination.0, destination.1)
    }

    /// Like [Self::restore_package], rechecking the current public module
    /// approvals as in [Self::replay_with_public_go_proxy].
    pub fn restore_package_with_public_go_proxy(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
    ) -> Result<LocalPackage, BuildError> {
        // A newly approved sibling may sort before the recorded fetcher for
        // the same fixed output. Only narrow the current policy here. The
        // planner still checks the entire recipe and the graph checks its drv.
        let selected = proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()));
        self.restore_package_with_policy(
            root,
            package,
            client,
            directories,
            Some(Extra::Go(&selected)),
        )
    }

    /// Like [Self::restore_package_with_public_go_proxy], for a package
    /// recorded by [LocalFlake::plan_recorded_with_public_go_proxy_and_fetches].
    /// Supply the same fetched trees.
    pub fn restore_package_with_public_go_proxy_and_fetches<F, T: Read>(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        (proxy, fetches): (&PublicGoProxy, &crate::LockedFetches<'_, F>),
    ) -> Result<LocalPackage, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let selected = proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()));
        let fetched = fetches.plan_sources(package.0)?;
        self.restore_package_with(
            root,
            package,
            client,
            directories,
            (Some(Extra::Go(&selected)), &fetched),
        )
    }

    fn restore_package_with_policy(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        extra: Option<Extra<'_>>,
    ) -> Result<LocalPackage, BuildError> {
        self.restore_package_with(
            root,
            package,
            client,
            directories,
            (extra, &BTreeMap::new()),
        )
    }

    fn restore_package_with(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        extra: (Option<Extra<'_>>, &Fetched<'_>),
    ) -> Result<LocalPackage, BuildError> {
        let (plan, result) = self.restore_with(
            root,
            package.0,
            Target::Package(package.1.to_owned()),
            client,
            directories,
            extra,
        )?;
        Ok(LocalPackage::new(plan, result, &self.0.inputs))
    }

    /// Recheck a development shell recorded by
    /// [RecordedPlan::realize_dev_shell_trusted_with_downloads] against the
    /// independently authenticated snapshot, closure and cache keys, then plan
    /// the shell again. As in [Self::replay], keep the same private store and
    /// builds exclusively held and immutable. No builder or download runs.
    pub fn restore_dev_shell(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
    ) -> Result<DevShellPlan, BuildError> {
        let (_, result) =
            self.restore(root, closure, Target::DevShell, client, directories, None)?;
        DevShellPlan::new(closure, &result.closure)
    }

    /// Like [Self::restore_dev_shell], for a shell recorded by
    /// [LocalFlake::plan_dev_shell_recorded_with_fetches]. Supply the same
    /// fetched trees, for example from the offline source cache.
    pub fn restore_dev_shell_with_fetches<F, T: Read>(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
    ) -> Result<DevShellPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        let (_, result) = self.restore_with(
            root,
            closure,
            Target::DevShell,
            client,
            directories,
            (None, &fetched),
        )?;
        DevShellPlan::new(closure, &result.closure)
    }

    /// Like [Self::restore_dev_shell], for a shell recorded by
    /// [LocalFlake::plan_dev_shell_recorded_with_public_go_proxy], rechecking
    /// the current public module approvals as
    /// [Self::replay_with_public_go_proxy] does. The receipt grants no
    /// approvals. Missing or revoked permissions fail offline without
    /// calling a builder or an upstream transport.
    pub fn restore_dev_shell_with_public_go_proxy(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
    ) -> Result<DevShellPlan, BuildError> {
        let selected = proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()));
        let (_, result) = self.restore(
            root,
            closure,
            Target::DevShell,
            client,
            directories,
            Some(Extra::Go(&selected)),
        )?;
        DevShellPlan::new(closure, &result.closure)
    }

    /// Like [Self::restore_dev_shell_with_public_go_proxy], for a shell
    /// recorded by
    /// [LocalFlake::plan_dev_shell_recorded_with_public_go_proxy_and_fetches].
    /// Supply the same fetched trees.
    pub fn restore_dev_shell_with_public_go_proxy_and_fetches<F, T: Read>(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        (proxy, fetches): (&PublicGoProxy, &crate::LockedFetches<'_, F>),
    ) -> Result<DevShellPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let selected = proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()));
        let fetched = fetches.plan_sources(closure)?;
        let (_, result) = self.restore_with(
            root,
            closure,
            Target::DevShell,
            client,
            directories,
            (Some(Extra::Go(&selected)), &fetched),
        )?;
        DevShellPlan::new(closure, &result.closure)
    }

    /// Recheck the exact producer output against the independently trusted
    /// snapshot, graph and cache keys. As in [Self::replay], retain the raw
    /// private trees exclusively. No builder, download or relocation runs.
    pub fn replay_source(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        store: &Path,
        builds: &Path,
    ) -> Result<SourceSnapshot, BuildError> {
        let (plan, result) = self.restore(
            root,
            producer,
            Target::source(producer)?,
            client,
            (store, builds),
            None,
        )?;
        plan.capture_source(&result.closure)
    }

    /// Like [Self::replay_source], for a producer recorded by
    /// [RecordedPlan::for_source_with_fetches]. Supply the same fetched trees.
    pub fn replay_source_with_fetches<F, T: Read>(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
    ) -> Result<SourceSnapshot, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(producer)?;
        let (plan, result) = self.restore_with(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            (None, &fetched),
        )?;
        plan.capture_source(&result.closure)
    }

    fn restore(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        extra: Option<Extra<'_>>,
    ) -> Result<(ClosurePlan, Realization), BuildError> {
        self.restore_with(
            root,
            closure,
            target,
            client,
            directories,
            (extra, &BTreeMap::new()),
        )
    }

    // As [Self::restore], with the same evaluation-fetched trees as the plan.
    fn restore_with(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        (extra, fetched): (Option<Extra<'_>>, &Fetched<'_>),
    ) -> Result<(ClosurePlan, Realization), BuildError> {
        let inputs = &self.0.inputs;
        // A tree fetched after this plan was recorded, for example by a
        // later evaluation that reaches the same producer, must not
        // displace a source the plan took from the signed cache.
        let fetched = unprobed(fetched, &inputs.narinfos);
        let fetched = &fetched;
        let output = inputs.target.output();
        let git = match extra {
            Some(Extra::Git(trees)) => trees.binding,
            _ => None,
        };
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
            || root.nar_hash() != inputs.snapshot
            || closure.attribute != inputs.attribute
            || closure.drv_path != inputs.drv
            || selected != Some(&inputs.store_path)
        {
            return Err(Invalid("local receipt selection mismatch".into()));
        }
        let recorded = RecordedPlan::prepare_with(
            root,
            closure,
            target,
            client,
            directories,
            (extra, fetched),
            |key| match inputs.narinfos.get(key) {
                Some(Some(body)) if key.ends_with(".narinfo") => Ok(body.as_bytes()),
                Some(None) if key.ends_with(".narinfo") => Err(io::ErrorKind::NotFound.into()),
                _ => Err(io::Error::other(format!("missing offline input {key}"))),
            },
        )?;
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
            ("/nix/store/a".to_owned(), &b"fetched"[..]),
            ("/nix/store/b".to_owned(), &b"extra"[..]),
        ]);
        let merged = with_fetched(own, &fetched);
        assert_eq!(merged["/nix/store/a"], b"own");
        assert_eq!(merged["/nix/store/b"], b"extra");
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn a_source_planned_from_the_cache_stays_there_on_restore() {
        let hit = "/nix/store/0c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-hit";
        let miss = "/nix/store/1c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-miss";
        let new = "/nix/store/2c8j6wg2gn3xkl9i5h4pcmd7q1lzby6f-new";
        let fetched = BTreeMap::from([
            (hit.to_owned(), &b"a"[..]),
            (miss.to_owned(), &b"b"[..]),
            (new.to_owned(), &b"c"[..]),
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
