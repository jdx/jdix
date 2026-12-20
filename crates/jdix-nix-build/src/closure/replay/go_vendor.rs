//! A root-module buildGoModule dependency with explicit host approvals.
use super::{LocalBuildReceipt, LocalPackage, RecordedPlan, Target};
use crate::closure::{CacheTransport, Transport};
use crate::derivation::store::{private_dir, store_name};
use crate::{
    BuildDirs, BuildError, CachedProgram, ClosurePlan, ClosureReport, FetchedSources,
    FixedOutputNars, GoProxyLimits, GoVendorLimits, LocalFlake, PlanOptions, PublicGoProxy,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::{
    Client,
    source::{Entry, LargeSource, nar_from_directory, nar_hash},
};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

/// A selected package with one pinned, directly declared Go vendor input.
///
/// Construct again with current approvals for offline reuse. A receipt
/// cannot grant permission to contact a proxy or run a tool.
pub struct GoVendorPackage<'a> {
    root: &'a LocalFlake,
    closure: &'a FlakeClosure,
    name: &'a str,
    drv: &'a str,
    toolchain: &'a str,
    proxy: &'a PublicGoProxy,
    sums: &'a str,
    inputs: Option<&'a FetchedSources>,
}

impl<'a> GoVendorPackage<'a> {
    /// Authenticate the flake and closure as for [LocalFlake::plan]. Supply the
    /// selected package output name, reviewed vendor .drv and reviewed Go
    /// store path. Approve each public module and version independently of
    /// the project. The vendor source must be the snapshot itself or a
    /// filtered subset of it that retains regular root `go.mod` and `go.sum`
    /// files verbatim. This reads only the snapshot's own root go.sum and
    /// checks the complete list before any cache or proxy request. A project,
    /// its go.sum, and a previous receipt are never sources of host approval.
    pub fn new(
        root: &'a LocalFlake,
        (closure, name): (&'a FlakeClosure, &'a str),
        drv: &'a str,
        toolchain: &'a str,
        proxy: &'a PublicGoProxy,
    ) -> Result<Self, BuildError> {
        let unsupported =
            || BuildError::Unsupported("expected a direct root Go vendor input".into());
        let package = closure
            .derivations
            .get(&closure.drv_path)
            .ok_or_else(unsupported)?;
        store_name(toolchain)?;
        let go = Path::new(toolchain).join("bin/go");
        let recipe = root.vendor_recipe(closure, drv, &go)?;
        let source = LargeSource::verify(root.nar(), root.nar_hash())?;
        if !package.outputs.contains_key(name)
            || package.json["env"]["goModules"].as_str() != Some(recipe.output)
            || package.json["env"]["src"].as_str() != Some(recipe.source)
            || (recipe.source_nar != root.nar()
                && !is_filtered_root_subset(&source, recipe.source_nar)?)
            || !package.json["inputs"]["drvs"][store_name(drv)?]["outputs"]
                .as_array()
                .is_some_and(|outputs| outputs.iter().any(|out| out == "out"))
        {
            return Err(unsupported());
        }
        let sums = std::str::from_utf8(source.file("go.sum")?)
            .map_err(|_| BuildError::Invalid("expected UTF-8 go.sum".into()))?;
        proxy.check_go_sum(sums)?;
        Ok(Self {
            root,
            closure,
            name,
            drv,
            toolchain,
            proxy,
            sums,
            inputs: None,
        })
    }

    /// Supply the verified locked flake inputs evaluated for the closure.
    ///
    /// Supply the same inputs when planning, restoring, or replaying a
    /// recorded receipt.
    #[must_use]
    pub const fn with_inputs(mut self, inputs: &'a FetchedSources) -> Self {
        self.inputs = Some(inputs);
        self
    }

    fn options(&self) -> PlanOptions<'a> {
        match self.inputs {
            Some(inputs) => PlanOptions::new().with_inputs(inputs),
            None => PlanOptions::new(),
        }
    }

    fn target(&self) -> Target {
        Target::GoVendor {
            package: self.name.to_owned(),
            drv: self.drv.to_owned(),
            toolchain: self.toolchain.to_owned(),
        }
    }

    /// Authorize only the selected signed Go tool to run offline on a definite
    /// vendor cache miss. Supply the private (store, builds) directories, a
    /// signed-cache transport and a separate restricted proxy transport as in
    /// [PublicGoProxy::prepare_offline]. Only a transport-level NotFound
    /// permits fallback. Keep these directories exclusively held throughout.
    /// The module callback must enforce the approved HTTPS host, exact .mod
    /// and .zip paths, redirect policy and network budget. An error aborts
    /// preparation. Use [Self::replay] when offline.
    ///
    /// No package builder runs here. Inspect [RecordedPlan::plan] and approve
    /// every builder before [RecordedPlan::execute_trusted].
    pub fn plan_trusted<R: Read, M: Read>(
        &self,
        client: &Client,
        directories: (&Path, &Path),
        limits: (GoProxyLimits, GoVendorLimits),
        fetch: impl FnMut(&str) -> io::Result<R>,
        modules: impl FnMut(&str) -> io::Result<M>,
    ) -> Result<RecordedPlan, BuildError> {
        let (store, builds) = directories;
        crate::derivation::store::store_dir(store)?;
        private_dir(builds)?;
        let mut cache = Transport::new(fetch);
        let output = &self.closure.derivations[self.drv].outputs["out"];
        let target = if cache.probe(&self.closure.outputs()[self.name])? || cache.probe(output)? {
            // Preserve ordinary signed-cache verification, including errors.
            Target::Package(self.name.to_owned())
        } else {
            let (go, _) = CachedProgram::stage_checked(
                self.toolchain,
                Some(Path::new("bin/go")),
                &self.closure.imported_outputs,
                store,
                &[client],
                |_, key| cache.get(key),
            )?
            .ok_or_else(|| {
                BuildError::Unsupported("Go toolchain missing from signed cache".into())
            })?;
            let proxy = self.proxy.prepare_offline(self.sums, limits.0, modules)?;
            self.root.vendor_go_modules_trusted(
                self.closure,
                self.drv,
                &go,
                &proxy,
                directories,
                limits.1,
            )?;
            self.target()
        };
        RecordedPlan::prepare(
            self.root,
            self.closure,
            target,
            client,
            BuildDirs::new(store, builds),
            self.options(),
            |key| cache.get(key),
        )
    }

    /// Recheck the retained vendor tree and all package inputs offline before
    /// relocation. Use the original private directories, trusted cache keys
    /// and fresh (output, prefix) as for [LocalBuildReceipt::replay].
    pub fn replay(
        &self,
        receipt: &LocalBuildReceipt,
        client: &Client,
        directories: (&Path, &Path),
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        self.restore_package(receipt, client, directories)?
            .relocate(destination.0, destination.1)
    }

    /// As [Self::replay], retaining the verified package for a sandboxed app.
    pub fn restore_package(
        &self,
        receipt: &LocalBuildReceipt,
        client: &Client,
        directories: (&Path, &Path),
    ) -> Result<LocalPackage, BuildError> {
        let dirs = BuildDirs::new(directories.0, directories.1);
        let options = self.options();
        if matches!(receipt.0.inputs.target, Target::Package(_)) {
            return receipt.restore_package(
                self.root,
                self.closure,
                self.name,
                client,
                dirs,
                options,
            );
        }
        let (plan, result) = receipt.restore(
            self.root,
            self.closure,
            self.target(),
            client,
            dirs,
            options,
        )?;
        Ok(LocalPackage::new(plan, result, &receipt.0.inputs))
    }
}

impl Target {
    pub(super) fn plan_with_vendor(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        fetched: &super::Fetched<'_>,
        transport: impl CacheTransport,
    ) -> Result<ClosurePlan, BuildError> {
        let Self::GoVendor { drv, package, .. } = self else {
            return Err(BuildError::Invalid("expected Go vendor target".into()));
        };
        crate::derivation::store::store_dir(dirs.store)?;
        let path = &closure.derivations[drv].outputs["out"];
        // Re-encode the bounded tree, including on replay. Supplying the
        // bytes to the planner rechecks the recursive pin and store identity.
        let nar = nar_from_directory(&dirs.store.join(store_name(path)?), |_| true)?;
        let fixed = FixedOutputNars::new(
            BTreeMap::from([(path.clone(), nar.as_slice())]),
            LargeSource::MAX_NAR,
        )?;
        let sources = super::with_fetched(root.plan_sources(closure)?, fetched);
        ClosurePlan::for_goal_with_transport(
            closure,
            super::Goal::Package(Some(package)),
            client,
            dirs.as_tuple(),
            super::LocalInputs {
                sources: std::borrow::Cow::Owned(sources),
                git: None,
                fixed_nars: &fixed,
                public_go_proxy: None,
                sandboxed: true,
                cores: None,
            },
            transport,
        )
    }
}

/// Whether `filtered_nar` is an exact filtered subset of `root` that keeps
/// regular root `go.mod` and `go.sum` files unchanged.
fn is_filtered_root_subset(
    root: &LargeSource<'_>,
    filtered_nar: &[u8],
) -> Result<bool, BuildError> {
    let hash = nar_hash(filtered_nar);
    let filtered = LargeSource::verify(filtered_nar, &hash)?;
    let mut root_entries = root.entries();
    let mut saw_go_mod = false;
    let mut saw_go_sum = false;
    for (path, entry) in filtered.entries() {
        let root_entry = loop {
            let Some((root_path, root_entry)) = root_entries.next() else {
                return Ok(false);
            };
            match root_path.cmp(path) {
                Ordering::Less => continue,
                Ordering::Equal => break root_entry,
                Ordering::Greater => return Ok(false),
            }
        };
        let same = match (&entry, &root_entry) {
            (Entry::Directory, Entry::Directory) => true,
            (Entry::Symlink { target: a }, Entry::Symlink { target: b }) => a == b,
            (
                Entry::Regular {
                    contents: a,
                    executable: ea,
                },
                Entry::Regular {
                    contents: b,
                    executable: eb,
                },
            ) => ea == eb && a.len() == b.len() && a.bytes()? == b.bytes()?,
            _ => false,
        };
        if !same {
            return Ok(false);
        }
        if matches!(entry, Entry::Regular { .. }) {
            saw_go_mod |= path == b"go.mod";
            saw_go_sum |= path == b"go.sum";
        }
    }
    Ok(saw_go_mod && saw_go_sum)
}
