//! Reviewed Go module vendor derivations with explicit host approvals.
use super::{GoVendorRecord, LocalBuildReceipt, LocalPackage, RecordedPlan, Target};
use crate::closure::pins::Expected;
use crate::closure::program::{MAX_VENDOR_ENTRIES, vendor_nar};
use crate::closure::{CacheTransport, Transport};
use crate::derivation::store::{private_dir, store_dir, store_name};
use crate::sources::SourceNar;
use crate::{
    BuildDirs, BuildError, CachedProgram, ClosureReport, FetchedSources, GoProxyLimits,
    GoVendorLimits, LocalFlake, MaxJobs, PlanOptions, PublicGoProxy,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::{
    Client,
    source::{ContentsReader, Entry, LargeSource, nar_hash},
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

pub(super) const MAX_VENDOR_NARS_BYTES: usize = 1 << 30;

/// One reviewed, reachable `*-go-modules.drv` vendor derivation with an
/// explicitly approved Go toolchain and `go.sum` module policy.
///
/// Construct again with current approvals for offline reuse. A receipt
/// cannot grant permission to contact a proxy or run a tool.
pub struct GoVendorInput<'a> {
    drv: &'a str,
    toolchain: &'a str,
    proxy: &'a PublicGoProxy,
    sums: String,
}

impl<'a> GoVendorInput<'a> {
    /// Authenticate the flake and closure as for [LocalFlake::plan]. Supply the
    /// reviewed vendor `.drv` (direct or transitive under `closure.drv_path`),
    /// reviewed Go toolchain store path, and explicit [PublicGoProxy] approval
    /// covering every module in that vendor derivation's verified `go.sum`.
    ///
    /// A project, its `go.sum`, and a previous receipt are never sources of
    /// host approval.
    pub fn new(
        root: &'a LocalFlake,
        closure: &'a FlakeClosure,
        drv: &'a str,
        toolchain: &'a str,
        proxy: &'a PublicGoProxy,
    ) -> Result<Self, BuildError> {
        Self::new_with_options(root, closure, drv, toolchain, proxy, PlanOptions::new())
    }

    /// Like [Self::new], also resolving the vendor derivation's `src` from
    /// locked flake inputs or evaluation-fetched trees in `options`.
    pub fn new_with_options(
        root: &'a LocalFlake,
        closure: &'a FlakeClosure,
        drv: &'a str,
        toolchain: &'a str,
        proxy: &'a PublicGoProxy,
        options: PlanOptions<'_>,
    ) -> Result<Self, BuildError> {
        let owned = options.plan_sources(root, closure)?;
        let extra = super::borrow_fetched(&owned);
        let sums = validate_vendor_recipe(root, closure, drv, toolchain, proxy, &extra)?;
        Ok(Self {
            drv,
            toolchain,
            proxy,
            sums,
        })
    }

    /// The reviewed `*-go-modules.drv` store path.
    pub fn drv(&self) -> &str {
        self.drv
    }

    /// The reviewed Go toolchain store path.
    pub fn toolchain(&self) -> &str {
        self.toolchain
    }

    pub(super) fn validate_for(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        extra_sources: &super::Fetched<'_>,
    ) -> Result<(), BuildError> {
        let sums = validate_vendor_recipe(
            root,
            closure,
            self.drv,
            self.toolchain,
            self.proxy,
            extra_sources,
        )?;
        if sums != self.sums {
            return Err(BuildError::Invalid("Go vendor go.sum mismatch".into()));
        }
        Ok(())
    }
}

/// A selected package with one pinned, directly declared Go vendor input.
///
/// Construct again with current approvals for offline reuse. A receipt
/// cannot grant permission to contact a proxy or run a tool.
pub struct GoVendorPackage<'a> {
    root: &'a LocalFlake,
    closure: &'a FlakeClosure,
    name: &'a str,
    vendor: GoVendorInput<'a>,
    inputs: Option<&'a FetchedSources>,
    cores: Option<u32>,
    max_jobs: Option<MaxJobs>,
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
        let empty = BTreeMap::new();
        let recipe = root.vendor_recipe_with_sources(closure, drv, &go, &empty)?;
        let source = root.source()?;
        if !package.outputs.contains_key(name)
            || package.json["env"]["goModules"].as_str() != Some(recipe.output)
            || package.json["env"]["src"].as_str() != Some(recipe.source)
            || !match recipe.source_nar.bytes() {
                Some(nar) => {
                    nar_hash(nar) == root.nar_hash() || is_filtered_root_subset(&source, nar)?
                }
                // Not a fetched tree, only the snapshot itself.
                None => recipe.source_nar.is_archive_of(root.nar_hash()),
            }
            || !package.json["inputs"]["drvs"][store_name(drv)?]["outputs"]
                .as_array()
                .is_some_and(|outputs| outputs.iter().any(|out| out == "out"))
        {
            return Err(unsupported());
        }
        let sums = std::str::from_utf8(source.file("go.sum")?)
            .map_err(|_| BuildError::Invalid("expected UTF-8 go.sum".into()))?;
        proxy.check_go_sum(sums)?;
        let vendor = GoVendorInput {
            drv,
            toolchain,
            proxy,
            sums: sums.to_owned(),
        };
        Ok(Self {
            root,
            closure,
            name,
            vendor,
            inputs: None,
            cores: None,
            max_jobs: None,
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

    /// As [PlanOptions::with_cores].
    #[must_use]
    pub const fn with_cores(mut self, cores: u32) -> Self {
        self.cores = Some(cores);
        self
    }

    /// As [PlanOptions::with_max_jobs].
    #[must_use]
    pub const fn with_max_jobs(mut self, max_jobs: MaxJobs) -> Self {
        self.max_jobs = Some(max_jobs);
        self
    }

    fn options(&self) -> PlanOptions<'_> {
        let mut options = PlanOptions::new().with_go_vendors(std::slice::from_ref(&self.vendor));
        if let Some(inputs) = self.inputs {
            options = options.with_inputs(inputs);
        }
        if let Some(cores) = self.cores {
            options = options.with_cores(cores);
        }
        if let Some(max_jobs) = self.max_jobs {
            options = options.with_max_jobs(max_jobs);
        }
        options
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
        self.root.plan_recorded_with_go_vendors(
            (self.closure, self.name),
            client,
            BuildDirs::new(store, builds),
            self.options(),
            limits,
            (fetch, modules),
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
        receipt.restore_package(
            self.root,
            self.closure,
            self.name,
            client,
            dirs,
            self.options(),
        )
    }
}

pub(super) fn prepare_go_vendors<R: Read, M: Read>(
    root: &LocalFlake,
    closure: &FlakeClosure,
    (target, vendors, fetched): (&Target, &[GoVendorInput<'_>], &super::Fetched<'_>),
    client: &Client,
    (dirs, limits): (BuildDirs<'_>, (GoProxyLimits, GoVendorLimits)),
    cache: &mut Transport<impl FnMut(&str) -> io::Result<R>>,
    mut modules: impl FnMut(&str) -> io::Result<M>,
) -> Result<Vec<GoVendorRecord>, BuildError> {
    store_dir(dirs.store)?;
    private_dir(dirs.builds)?;
    let by_drv = unique_vendors(vendors)?;
    for vendor in by_drv.values() {
        vendor.validate_for(root, closure, fetched)?;
    }
    let expected = Expected::new(closure, None);
    if let Target::Package(name) = target
        && let Some(package_output) = closure.outputs().get(name)
        && cache.narinfo(package_output)?.is_some()
        && !expected.refuse_closure(client, package_output, |key| cache.get(key))
    {
        // Preserve ordinary signed-cache verification, including errors.
        return Ok(Vec::new());
    }
    let mut active = Vec::new();
    let mut vendored_outputs = BTreeSet::new();
    for (&drv, &vendor) in &by_drv {
        let output = &closure.derivations[drv].outputs["out"];
        let narinfo = cache.narinfo(output)?;
        if narinfo.is_some_and(|narinfo| expected.refuse(output, &narinfo).is_none()) {
            continue;
        }
        if vendored_outputs.insert(output.clone()) {
            let (go, _) = CachedProgram::stage_checked(
                vendor.toolchain,
                Some(Path::new("bin/go")),
                &closure.imported_outputs,
                dirs.store,
                &[client],
                |_, key| cache.get(key),
            )?
            .ok_or_else(|| {
                BuildError::Unsupported("Go toolchain missing from signed cache".into())
            })?;
            let proxy = vendor
                .proxy
                .prepare_offline(&vendor.sums, limits.0, &mut modules)?;
            root.vendor_go_modules_trusted_with_sources(
                (closure, drv),
                &go,
                &proxy,
                dirs.as_tuple(),
                limits.1,
                fetched,
            )?;
        }
        active.push(GoVendorRecord {
            drv: drv.to_owned(),
            toolchain: vendor.toolchain.to_owned(),
        });
    }
    Ok(active)
}

pub(super) fn verify_approved_vendors(
    root: &LocalFlake,
    closure: &FlakeClosure,
    extra_sources: &super::Fetched<'_>,
    recorded: &[GoVendorRecord],
    approved: &[GoVendorInput<'_>],
) -> Result<(), BuildError> {
    if recorded.windows(2).any(|pair| pair[0].drv >= pair[1].drv) {
        return Err(BuildError::Invalid(
            "invalid Go vendor records in local receipt".into(),
        ));
    }
    let by_drv = unique_vendors(approved)?;
    for record in recorded {
        let Some(&vendor) = by_drv.get(record.drv.as_str()) else {
            return Err(BuildError::Invalid(
                "local receipt selection mismatch".into(),
            ));
        };
        if vendor.toolchain != record.toolchain {
            return Err(BuildError::Invalid(
                "local receipt selection mismatch".into(),
            ));
        }
        vendor.validate_for(root, closure, extra_sources)?;
    }
    Ok(())
}

pub(super) fn load_vendor_nars(
    closure: &FlakeClosure,
    store: &Path,
    records: &[GoVendorRecord],
) -> Result<BTreeMap<String, Vec<u8>>, BuildError> {
    if records.is_empty() {
        return Ok(BTreeMap::new());
    }
    store_dir(store)?;
    let mut remaining = MAX_VENDOR_NARS_BYTES;
    let mut nars = BTreeMap::new();
    for record in records {
        let path = closure
            .derivations
            .get(&record.drv)
            .and_then(|node| node.outputs.get("out"))
            .ok_or_else(|| {
                BuildError::Invalid(format!("unknown Go vendor derivation {}", record.drv))
            })?;
        if !nars.contains_key(path) {
            // Re-encode the bounded tree, including on replay. Supplying the
            // bytes to the planner rechecks the recursive pin and store identity.
            let nar = vendor_nar(&store.join(store_name(path)?), MAX_VENDOR_ENTRIES)?;
            remaining = remaining.checked_sub(nar.len()).ok_or_else(|| {
                BuildError::Invalid(format!(
                    "fixed output NARs exceed the byte budget at {path}"
                ))
            })?;
            nars.insert(path.clone(), nar);
        }
    }
    Ok(nars)
}

fn unique_vendors<'a>(
    vendors: &'a [GoVendorInput<'a>],
) -> Result<BTreeMap<&'a str, &'a GoVendorInput<'a>>, BuildError> {
    let mut by_drv = BTreeMap::new();
    for vendor in vendors {
        if by_drv.insert(vendor.drv, vendor).is_some() {
            return Err(BuildError::Invalid(format!(
                "duplicate Go vendor derivation {}",
                vendor.drv
            )));
        }
    }
    Ok(by_drv)
}

fn validate_vendor_recipe(
    root: &LocalFlake,
    closure: &FlakeClosure,
    drv: &str,
    toolchain: &str,
    proxy: &PublicGoProxy,
    extra_sources: &super::Fetched<'_>,
) -> Result<String, BuildError> {
    if !is_reachable_drv(closure, drv) {
        return Err(BuildError::Unsupported(
            "expected a reachable Go vendor derivation".into(),
        ));
    }
    store_name(toolchain)?;
    let go = Path::new(toolchain).join("bin/go");
    let recipe = root.vendor_recipe_with_sources(closure, drv, &go, extra_sources)?;
    verify_source_identity(recipe.source, recipe.source_nar)?;
    let source = recipe.source_nar.index()?;
    let sums = std::str::from_utf8(source.file("go.sum")?)
        .map_err(|_| BuildError::Invalid("expected UTF-8 go.sum".into()))?;
    proxy.check_go_sum(sums)?;
    Ok(sums.to_owned())
}

fn verify_source_identity(store_path: &str, nar: SourceNar<'_>) -> Result<(), BuildError> {
    let base = store_name(store_path)?;
    let (_, name) = base
        .split_once('-')
        .ok_or_else(|| BuildError::Invalid(format!("invalid source store path {store_path}")))?;
    if nar.store_path(name)? != store_path {
        return Err(BuildError::Invalid(format!(
            "source NAR identity mismatch for {store_path}"
        )));
    }
    Ok(())
}

fn is_reachable_drv(closure: &FlakeClosure, target_drv: &str) -> bool {
    let mut stack = vec![closure.drv_path.as_str()];
    let mut seen = BTreeSet::new();
    while let Some(drv) = stack.pop() {
        if !seen.insert(drv) {
            continue;
        }
        if drv == target_drv {
            return closure.derivations.contains_key(target_drv);
        }
        let Some(node) = closure.derivations.get(drv) else {
            continue;
        };
        let Some(inputs) = node.json["inputs"]["drvs"].as_object() else {
            continue;
        };
        for child_name in inputs.keys() {
            let child = format!("/nix/store/{child_name}");
            if let Some((key, _)) = closure.derivations.get_key_value(&child) {
                stack.push(key.as_str());
            }
        }
    }
    false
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
    let mut reader = ContentsReader::new();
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
            ) => ea == eb && a.len() == b.len() && a.bytes()? == &*reader.read(b)?,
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
