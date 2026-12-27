use super::fixed::{Fetcher, Fixed, FixedSource, InlineMirrors, Recorded, declared_out, is_fixed};
use super::go_builder::GoBuilder;
use super::proxy::Lookup;
use super::store::{Built, Pool, StoreInputs, StoreOutputs, StorePlan, check_references};
use super::store::{LocalObject, check_sandbox_paths, private_dir};
use super::{Derivation, STORE, host_value};
use crate::output::nar_size;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use limits::Limits;
use schedule::Receipt;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod go_proxy;
mod limits;
mod schedule;

pub use limits::MaxJobs;

/// The progress label of a graph walk that may build.
const BUILDING: &str = "building derivations";
/// The progress label of a graph walk that only checks earlier builds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const CHECKING: &str = "checking derivations";

/// In-memory receipts for successful graph nodes. Sharing this across calls
/// permits reuse in one process. Existing directories alone are never trusted.
/// Receipts are keyed by build directory, which names the mounted private
/// trees as well as the recipe.
#[derive(Debug, Default)]
pub struct BuildCache {
    receipts: BTreeMap<PathBuf, Receipt>,
    fixed: BTreeMap<PathBuf, (LocalObject, FixedSource)>,
    // A fresh recorded execution needs the raw hash of every builder output,
    // including copies superseded by signed objects in the final report.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) recording: Option<Vec<crate::LocalBuild>>,
    /// The last concurrent run failed, and only as earlier builds are gone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    only_gone: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl BuildCache {
    pub(crate) fn recording() -> Self {
        Self {
            recording: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Add the builds of `other`, whose directories are in the same place.
    pub(crate) fn absorb(&mut self, other: Self) {
        self.receipts.extend(other.receipts);
        self.fixed.extend(other.fixed);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    // Raw text, so typed parsing still rejects duplicate fields.
    derivations: BTreeMap<String, Box<serde_json::value::RawValue>>,
}

/// A local node: a sandboxed build, or a fixed output realized natively.
enum Recipe {
    Build(Derivation),
    Fixed(Fixed),
}

impl Recipe {
    /// Output names and store base names. A fixed output has only `out`.
    fn outputs(&self) -> BTreeMap<&str, &str> {
        match self {
            Recipe::Build(drv) => drv
                .outputs
                .iter()
                .map(|(name, output)| (name.as_str(), output.path.as_str()))
                .collect(),
            Recipe::Fixed(fixed) => BTreeMap::from([("out", fixed.out.as_str())]),
        }
    }
}

/// A dependency-ordered build on Linux or macOS, each node run as a
/// [StorePlan]. Only the selected root's uncached
/// derivations belong in the document. Every node sees the closures of the
/// input outputs it uses read-only at their original store paths, as in
/// Nix's sandbox: a node that uses only `dev` of another one mounts that
/// output's closure.
pub struct BuildGraph {
    builds: PathBuf,
    pool: Pool,
    leaves: BTreeMap<Input, String>,
    sandbox_paths: BTreeMap<String, String>,
    cores: Option<u32>,
    max_jobs: Option<MaxJobs>,
    pinned_outputs: BTreeMap<String, String>,
    /// Fixed outputs to copy from earlier builds, by base name.
    earlier: BTreeMap<String, PathBuf>,
    /// Gives fixed-output builders their network.
    #[cfg(target_os = "linux")]
    network: Option<crate::sandbox::NetworkHelper>,
    nodes: Vec<Node>,
}

struct Node {
    name: String,
    recipe: Recipe,
    edges: BTreeSet<Input>,
    /// Outputs bound to valid objects, kept instead of the rebuilt copies.
    kept: BTreeSet<String>,
    /// Other fixed-output .drv keys realized by this node: same output path.
    aliases: Vec<String>,
    /// Those of [Self::aliases] that can fetch the output from the same
    /// inputs if this fixed output's recipe refuses them, best first.
    alternatives: Vec<Fixed>,
}

/// A node's .drv key and outputs, with a fixed output's source.
pub(crate) type Realized<'a> = (&'a str, StoreOutputs, Option<FixedSource>);

fn edge(name: &str, output: &str) -> Input {
    Input::Output {
        drv: name.into(),
        output: output.into(),
    }
}

impl BuildGraph {
    /// Validate a v4 graph and its direct edges without executing builders.
    /// `root` is the bare .drv key. Every source and external derivation output
    /// must have exactly one binding to a verified object in `inputs`. Outputs
    /// appear under `builds`, an existing canonical private directory. No
    /// evaluator or system Nix is invoked.
    ///
    /// A local derivation's output can also be bound, at its own store path,
    /// when it is already valid but another output of the derivation is
    /// missing, like a cached `dev` whose `out` is not. As Nix does, the
    /// derivation is built in full, the rebuilt copy of that output is
    /// discarded, and dependents use the bound object. Otherwise inputs
    /// cannot shadow local outputs.
    pub fn from_json(
        json: &[u8],
        root: &str,
        builds: &Path,
        inputs: &StoreInputs,
    ) -> Result<Self, BuildError> {
        Self::from_json_preferring(json, root, builds, inputs, &BTreeSet::new())
    }

    /// Like [Self::from_json]. Among fixed-output derivations that share an
    /// output path, realize the one named in `preferred` (bare .drv keys), as
    /// a caller that already chose one per path requires.
    pub(crate) fn from_json_preferring(
        json: &[u8],
        root: &str,
        builds: &Path,
        inputs: &StoreInputs,
        preferred: &BTreeSet<String>,
    ) -> Result<Self, BuildError> {
        Self::from_json_roots(
            json,
            &[root],
            builds,
            inputs,
            preferred,
            (&BTreeSet::new(), &Recorded::default()),
            &InlineMirrors::new(),
        )
    }

    /// Like [Self::from_json_preferring] with several roots, as a
    /// development shell's inputs need. Every derivation must be reachable
    /// from one of them. [Self::order] ends with the last root unless
    /// another root depends on it. The builders of the fixed outputs in `run`,
    /// which must be among those in `preferred`, run with network access.
    /// Those in `recorded` are here already, see [Fixed::recorded].
    pub(crate) fn from_json_roots(
        json: &[u8],
        roots: &[&str],
        builds: &Path,
        inputs: &StoreInputs,
        preferred: &BTreeSet<String>,
        (run, recorded): (&BTreeSet<String>, &Recorded<'_>),
        inline_mirrors: &InlineMirrors,
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(
                "store-path graph builds require Linux Bubblewrap or macOS Seatbelt".into(),
            ));
        }
        let doc: Document = serde_json::from_slice(json)?;
        if doc.version != 4 {
            return Err(Unsupported("expected a v4 graph".into()));
        }
        let mut input_outputs = BTreeMap::new();
        for (input, path) in &inputs.bindings {
            if matches!(input, Input::Output { .. })
                && let Some(name) = path.strip_prefix(STORE)
            {
                input_outputs.insert(input.clone(), name.to_owned());
            }
        }
        for (input, (name, _)) in inline_mirrors {
            if matches!(input, Input::Output { .. }) {
                input_outputs
                    .entry(input.clone())
                    .or_insert_with(|| name.clone());
            }
        }
        let mut drvs = BTreeMap::new();
        let mut raw_fixed = Vec::new();
        for (name, value) in doc.derivations {
            let fixed = is_fixed(value.get());
            if fixed && !run.contains(&name) {
                raw_fixed.push((name, value));
            } else {
                let drv = match fixed {
                    true => Derivation::parse_fixed(&name, value.get())?,
                    false => Derivation::parse(&name, value.get())?,
                };
                drv.validate_store_build(&name)?;
                for (output, out) in &drv.outputs {
                    input_outputs
                        .entry(edge(&name, output))
                        .or_insert_with(|| out.path.clone());
                }
                drvs.insert(name, Recipe::Build(drv));
            }
        }
        for (name, value) in &raw_fixed {
            if let Some(out) = declared_out(value.get()) {
                input_outputs.entry(edge(name, "out")).or_insert(out);
            }
        }
        for (name, value) in raw_fixed {
            let mut fixed = Fixed::parse(&name, value.get(), &input_outputs, inline_mirrors)?;
            if let Some(known) = recorded.get(&name) {
                fixed = fixed.recorded(value.get(), &input_outputs, known)?;
            }
            drvs.insert(name, Recipe::Fixed(fixed));
        }
        if roots.is_empty() {
            return Err(Invalid("a graph needs a root".into()));
        }
        if let Some(root) = roots.iter().find(|root| !drvs.contains_key(**root)) {
            return Err(Invalid(format!("unknown graph root {root}")));
        }
        // Fixed outputs with the same name and hash have the same store path,
        // whatever their URLs. Realize each path once and let the other
        // derivations alias that node. Prefer a supported fetcher whose
        // mirrors list or src, if any, is available. As in a closure plan, take
        // a direct fetcher over one that reads a lockfile from a src, and a
        // fallback last.
        let mut by_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, recipe) in &drvs {
            let out = match recipe {
                Recipe::Fixed(fixed) => &fixed.out,
                Recipe::Build(drv) if drv.pin.is_some() => &drv.outputs["out"].path,
                Recipe::Build(_) => continue,
            };
            by_out.entry(out.clone()).or_default().push(name.clone());
        }
        let mut aliases: BTreeMap<String, String> = BTreeMap::new();
        let mut aliased = Vec::new();
        for names in by_out.into_values().filter(|names| names.len() > 1) {
            let has_local_output = |drv: &str, output: &str, expected: &str| {
                let resolved = aliases.get(drv).map(String::as_str).unwrap_or(drv);
                drvs.get(resolved)
                    .and_then(|recipe| recipe.outputs().get(output).copied())
                    == Some(expected)
            };
            let ready = |name: &String| matches!(&drvs[name], Recipe::Fixed(f) if f.ready(inputs, has_local_output));
            // With none ready, only a binary cache can realize the output, so
            // pick one whose inputs are all bound.
            let bound = |name: &String| {
                matches!(&drvs[name], Recipe::Fixed(f)
                    if f.required_inputs().iter().all(|(input, _)| inputs.bindings.contains_key(input)))
            };
            let rank = |name: &&String| match &drvs[*name] {
                Recipe::Fixed(fixed) => fixed.rank(),
                Recipe::Build(_) => unreachable!("grouped as a fixed output"),
            };
            let canonical = names
                .iter()
                .find(|n| run.contains(*n))
                .or_else(|| names.iter().find(|n| preferred.contains(*n)))
                .or_else(|| names.iter().filter(|n| ready(n)).min_by_key(rank))
                .or_else(|| names.iter().find(|n| bound(n)))
                .unwrap_or(&names[0])
                .clone();
            for name in names.into_iter().filter(|n| *n != canonical) {
                let Some(Recipe::Fixed(fixed)) = drvs.remove(&name) else {
                    unreachable!("grouped as a fixed output")
                };
                aliased.push(fixed);
                aliases.insert(name, canonical.clone());
            }
        }
        let resolve = |name: &str| {
            aliases
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_owned())
        };
        let mut reached_aliases: BTreeSet<&str> = BTreeSet::new();
        for root in roots {
            if let Some((alias, _)) = aliases.get_key_value(*root) {
                reached_aliases.insert(alias);
            }
        }
        private_dir(builds)?;
        let pool = Pool::new(&inputs.objects)?;
        check_sandbox_paths(&inputs.sandbox_paths, &pool)?;
        let leaves = &inputs.bindings;
        let mut leaf_names = BTreeMap::new();
        let mut kept: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut kept_paths = BTreeSet::new();
        let mut used = BTreeSet::new();
        for (input, path) in leaves {
            let name = path.strip_prefix(STORE).unwrap_or_default();
            let local = match input {
                Input::Output { drv, output } => drvs.get_key_value(drv).map(|(key, recipe)| {
                    let valid = matches!(recipe, Recipe::Build(_))
                        && recipe.outputs().get(output.as_str()) == Some(&name);
                    (key.clone(), output, valid)
                }),
                Input::Source(_) => None,
            };
            if matches!(local, Some((_, _, false)))
                || matches!(input, Input::Output { drv, .. } if aliases.contains_key(drv))
                || matches!(input, Input::Source(src) if src != name)
                || !pool.contains(name)
            {
                return Err(Invalid(format!("invalid binding for {input:?}")));
            }
            if let Some((drv, output, _)) = local {
                kept.entry(drv).or_default().insert(output.clone());
                kept_paths.insert(name);
                // Its own derivation uses it, which must still be reachable.
                used.insert(input.clone());
            }
            leaf_names.insert(input, name);
        }
        let sandbox_roots = inputs
            .sandbox_paths
            .values()
            .filter_map(|s| s.strip_prefix(STORE)?.split('/').next());
        let shared = pool.closure(sandbox_roots)?;
        let mut names = BTreeSet::new();
        for (drv, recipe) in &drvs {
            let outputs = recipe.outputs();
            if kept.get(drv).is_some_and(|k| k.len() == outputs.len()) {
                return Err(Invalid(format!("every output of {drv} is already valid")));
            }
            for out in outputs.into_values() {
                if (pool.contains(out) && !kept_paths.contains(out)) || !names.insert(out) {
                    return Err(Invalid(format!("ambiguous output {out}")));
                }
            }
        }
        // A kept output is a leaf, so a consumer may mount it, directly or
        // in another object's closure, before its own derivation is built and
        // audited. Hold the valid object to the output's checks now. As in
        // Nix, a valid object's references are valid too, so its whole closure
        // must already be in the pool, never an output built later.
        for (drv, kept_names) in &kept {
            let outputs = drvs[drv].outputs();
            let checks = match &drvs[drv] {
                Recipe::Build(build) => build.output_checks(&outputs)?,
                Recipe::Fixed(_) => BTreeMap::new(),
            };
            for name in kept_names {
                let path = outputs[name.as_str()];
                let mut requisites = BTreeSet::new();
                let mut pending = vec![path.to_owned()];
                while let Some(item) = pending.pop() {
                    if !requisites.insert(format!("{STORE}{item}")) {
                        continue;
                    }
                    let Some(found) = pool.get(&item) else {
                        return Err(Invalid(format!(
                            "valid output {STORE}{path} of {drv} refers to {STORE}{item}, which is not valid"
                        )));
                    };
                    pending.extend(found.references.iter().map(|r| r[STORE.len()..].to_owned()));
                }
                if let Some(checks) = checks.get(name) {
                    let object = pool.get(path).expect("kept outputs are bound");
                    let size = nar_size(&object.path)?;
                    checks.check_paths(
                        &object.store_path,
                        size,
                        &object.references,
                        &requisites,
                    )?;
                }
            }
        }

        // Iterative postorder avoids recursion on deep input chains. A shared
        // dependency is completed once, irrespective of how many parents use it.
        // Complete the roots in the given order, so the last one ends the
        // order unless another root depends on it.
        let mut pending: Vec<_> = roots
            .iter()
            .rev()
            .map(|root| (resolve(root), false))
            .collect();
        let mut visiting = BTreeSet::new();
        let mut complete = BTreeSet::new();
        let mut order = Vec::new();
        // The sources of fixed outputs that are neither bound nor in the graph.
        let mut unstaged = BTreeSet::new();
        // The kept outputs each node can hand its consumers: those in its
        // input closure, its own, and any a local dependency can hand it.
        // Only kept paths matter, which keeps these sets small.
        let mut reach: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut visited: BTreeMap<String, (Vec<String>, BTreeSet<String>)> = BTreeMap::new();
        while let Some((name, finish)) = pending.pop() {
            if finish {
                let mut reached = BTreeSet::new();
                if let Some((deps, own)) = visited.remove(&name) {
                    let outputs = drvs[&name].outputs();
                    for dep in &deps {
                        // A built dependency's runtime closure is only known
                        // later, so fail on any kept output it might contain.
                        if let Some(path) = reach[dep]
                            .iter()
                            .find(|p| outputs.values().any(|o| *o == p.as_str()))
                        {
                            return Err(Unsupported(format!(
                                "{name} must be rebuilt, but its valid output {STORE}{path} can reach its build through {dep}"
                            )));
                        }
                        reached.extend(reach[dep].iter().cloned());
                    }
                    reached.extend(own);
                    reached.extend(
                        outputs
                            .values()
                            .filter(|o| kept_paths.contains(**o))
                            .map(|o| (*o).to_owned()),
                    );
                }
                reach.insert(name.clone(), reached);
                visiting.remove(&name);
                complete.insert(name.clone());
                order.push(name);
                continue;
            }
            if complete.contains(&name) {
                continue;
            }
            if !visiting.insert(name.clone()) {
                return Err(Invalid(format!("cycle at {name}")));
            }
            let drv = match &drvs[&name] {
                Recipe::Build(drv) => drv,
                Recipe::Fixed(fixed) => {
                    // A fixed output never runs its builder, so none of its
                    // inputs are mounted or built, except the ones read natively
                    // (a mirrors list or a dependency fetcher's sources).
                    // Bound inputs count as used.
                    used.extend(
                        fixed
                            .inputs
                            .iter()
                            .filter(|input| leaf_names.contains_key(input))
                            .cloned(),
                    );
                    pending.push((name.clone(), true));
                    for (input, expected) in fixed.required_inputs() {
                        if leaf_names.get(input).copied() == Some(expected) {
                            // Bound leaf input.
                        } else if let Input::Output { drv, output } = input
                            && drvs
                                .get(&resolve(drv))
                                .and_then(|c| c.outputs().get(output.as_str()).copied())
                                == Some(expected)
                        {
                            if let Some((alias, _)) = aliases.get_key_value(drv) {
                                reached_aliases.insert(alias);
                            }
                            pending.push((resolve(drv), false));
                        } else if leaf_names.contains_key(input)
                            || matches!(input, Input::Output { drv, .. } if drvs.contains_key(&resolve(drv)))
                        {
                            return Err(Invalid(format!("unexpected graph input {input:?}")));
                        } else if !fixed.reads_src() {
                            return Err(Invalid(format!("missing graph input {input:?}")));
                        } else {
                            // Only the native download reads a src, and fails
                            // without it. The binary cache may have the output.
                            unstaged.insert((name.clone(), input.clone()));
                        }
                    }
                    continue;
                }
            };
            pending.push((name.clone(), true));
            let edges = drv.inputs.required()?;
            let mut direct = BTreeSet::new();
            let mut external = Vec::new();
            let mut local = false;
            let mut deps = Vec::new();
            for input in edges.iter().rev() {
                if let Some(&leaf) = leaf_names.get(input) {
                    used.insert(input.clone());
                    external.push(leaf);
                    direct.insert(leaf);
                } else if let Input::Output { drv, output } = input
                    && let Some(path) = drvs
                        .get(&resolve(drv))
                        .and_then(|c| c.outputs().get(output.as_str()).copied())
                {
                    if let Some((alias, _)) = aliases.get_key_value(drv) {
                        reached_aliases.insert(alias);
                    }
                    pending.push((resolve(drv), false));
                    deps.push(resolve(drv));
                    direct.insert(path);
                    local = true;
                } else {
                    return Err(Invalid(format!("missing graph input {input:?}")));
                }
            }
            // Check even the last consumer's literal references before
            // starting work. A local dependency's output can make more objects
            // available, known only once it is built, but only a verified
            // object or a declared output. Planning that node checks its
            // references against its actual closure again.
            let closure = pool.closure(external)?;
            // A kept output that its own build mounts, such as one in the
            // sandbox shell's closure, would sit read-only where the builder
            // must create it again.
            if let Some(out) = drv.outputs.values().find(|o| {
                kept_paths.contains(o.path.as_str())
                    && (closure.contains_key(&o.path) || shared.contains_key(&o.path))
            }) {
                return Err(Unsupported(format!(
                    "{name} must be rebuilt, but its valid output {STORE}{} is one of its own inputs",
                    out.path
                )));
            }
            let own = closure
                .keys()
                .filter(|path| kept_paths.contains(path.as_str()))
                .cloned()
                .collect();
            visited.insert(name.clone(), (deps, own));
            check_references(
                drv,
                |name| {
                    drv.outputs.values().any(|o| o.path == name)
                        || direct.contains(name)
                        || closure.contains_key(name)
                        || shared.contains_key(name)
                        || (local && (pool.contains(name) || names.contains(name)))
                },
                true,
            )?;
        }
        // An alias never runs either. Its bound inputs count as used.
        for fixed in &aliased {
            used.extend(
                fixed
                    .inputs
                    .iter()
                    .filter(|input| leaf_names.contains_key(input))
                    .cloned(),
            );
        }
        if order.len() != drvs.len()
            || reached_aliases.len() != aliases.len()
            || used.len() != leaves.len()
        {
            return Err(Invalid(
                "unreachable derivations or unused staged inputs".into(),
            ));
        }
        let mut nodes = Vec::new();
        let mut pool = pool;
        for name in order {
            let recipe = drvs.remove(&name).unwrap();
            if let Recipe::Build(drv) = &recipe
                && drv.pin.is_none()
            {
                pool.add_input_addressed(drv.outputs.values().map(|o| o.path.clone()));
            }
            let edges = match &recipe {
                Recipe::Build(drv) => drv.inputs.required()?,
                Recipe::Fixed(fixed) => fixed
                    .required_inputs()
                    .into_iter()
                    .map(|(input, _)| input.clone())
                    .filter(|input| !unstaged.contains(&(name.clone(), input.clone())))
                    .collect(),
            };
            let kept = kept.remove(&name).unwrap_or_default();
            let mut alternatives = Vec::new();
            if let Recipe::Fixed(fixed) = &recipe {
                let inputs = fixed.required_inputs().into_iter();
                let inputs = inputs
                    .filter(|(input, _)| edges.contains(input))
                    .map(|(_, name)| name)
                    .collect();
                let replaces =
                    |other: &mut Fixed| other.out == fixed.out && other.can_replace(&inputs);
                alternatives.extend(aliased.extract_if(.., replaces));
                alternatives.sort_by_key(Fixed::rank);
            }
            let aliases = aliases
                .iter()
                .filter(|(_, canonical)| **canonical == name)
                .map(|(alias, _)| alias.clone())
                .collect();
            nodes.push(Node {
                name,
                recipe,
                edges,
                kept,
                aliases,
                alternatives,
            });
        }
        Ok(Self {
            builds: builds.into(),
            pool,
            leaves: leaves.clone(),
            sandbox_paths: inputs.sandbox_paths.clone(),
            cores: inputs.cores,
            max_jobs: None,
            pinned_outputs: BTreeMap::new(),
            earlier: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            network: None,
            nodes,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_pinned_outputs(
        mut self,
        pinned_outputs: BTreeMap<String, String>,
    ) -> Result<Self, BuildError> {
        crate::closure::validate_imported_outputs(&pinned_outputs)?;
        self.pool.check_pinned(&pinned_outputs)?;
        self.pinned_outputs = pinned_outputs;
        Ok(self)
    }

    /// Take these fixed outputs from earlier builds instead of fetching them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_earlier(mut self, earlier: BTreeMap<String, PathBuf>) -> Self {
        self.earlier = earlier;
        self
    }

    /// Whether the node's output comes from an earlier build.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn is_earlier(&self, node: &Node) -> bool {
        matches!(&node.recipe, Recipe::Fixed(fixed) if self.earlier.contains_key(&fixed.out))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn check_network(&self, builds: &[String]) -> Result<(), BuildError> {
        match &self.network {
            Some(helper) if !builds.is_empty() => helper.check_host(builds),
            _ => Ok(()),
        }
    }

    /// Set what gives fixed-output builders their network.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_network(mut self, network: Option<crate::sandbox::NetworkHelper>) -> Self {
        self.network = network;
        self
    }

    /// Record outputs of input-addressed derivations outside the graph, by
    /// base name. An exported reference graph with structured attributes
    /// tells them apart from content-addressed objects.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_input_addressed(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.pool.add_input_addressed(names);
        self
    }

    /// Build at most this many derivations at the same time. Without it, the
    /// number follows from the available CPUs and [StoreInputs::cores], so
    /// that together the builds use no more than every CPU. Neither setting
    /// changes a recipe ID, a build directory or a receipt.
    /// Restoring a receipt audits at most this many builds' outputs at once.
    #[must_use]
    pub fn with_max_jobs(mut self, max_jobs: MaxJobs) -> Self {
        self.max_jobs = Some(max_jobs);
        self
    }

    /// Each local .drv key appears once, with the requested root last.
    /// Fixed-output derivations with the same output path, such as one file
    /// from different URLs, are realized once under a single key.
    pub fn order(&self) -> impl Iterator<Item = &str> {
        self.nodes.iter().map(|node| node.name.as_str())
    }

    /// Run trusted builders as [StorePlan::execute_trusted] does, each once
    /// everything it depends on is built, and as many at the same time as
    /// [Self::with_max_jobs] allows. Keep the build
    /// directory and all input objects immutable and exclusively held
    /// throughout. Revalidate cached outputs before any consumer sees them. A
    /// failed node stops execution: no other build starts, those already
    /// running finish, and every successful one remains available
    /// for retry. What is returned and recorded never depends on which build
    /// finished first. If several fail, the error is that of the first in
    /// [Self::order]. Returns every output of the root by name, except outputs
    /// bound as already valid.
    ///
    /// A graph with a fixed-output node needs network access: use
    /// [Self::execute_trusted_with_fetcher]. Here, a fixed output without a
    /// receipt in `cache` fails with [BuildError::Unsupported].
    pub fn execute_trusted(&self, cache: &mut BuildCache) -> Result<StoreOutputs, BuildError> {
        Ok(root(self.execute(cache, None, StorePlan::execute_built)?))
    }

    /// Fail if the environment of this process keeps any builder that has to
    /// run from starting. Each looks again when it starts, but by then others
    /// have run.
    fn check_environment(&self, cache: &mut BuildCache) -> Result<(), BuildError> {
        let check = |finished: &BTreeSet<&str>| {
            self.check_host_values(finished, host_value)?;
            self.check_go_settings(finished, |name| std::env::var_os(name))
        };
        match check(&BTreeSet::new()) {
            // Reading every finished output takes time, so only if it matters.
            Err(_) if !cache.receipts.is_empty() => check(&self.finished(cache)),
            result => result,
        }
    }

    /// Fail if any builder but those in `finished` would get a value of the host
    /// that it may not have, or would go around the user's proxy or can't reach it.
    fn check_host_values(
        &self,
        finished: &BTreeSet<&str>,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<(), BuildError> {
        self.nodes.iter().try_for_each(|node| match &node.recipe {
            Recipe::Build(drv) if !finished.contains(node.name.as_str()) => {
                drv.check_impure_values(&var, Lookup::Yes)
            }
            _ => Ok(()),
        })
    }

    /// Fail if any builder with network access but those in `finished` may ask
    /// for Go modules that the user's Go settings, read with `var`, keep
    /// private. Planning has checked that, but a plan can wait. Each builder
    /// looks again when it starts, and then knows all its inputs.
    fn check_go_settings(
        &self,
        finished: &BTreeSet<&str>,
        var: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<(), BuildError> {
        self.nodes.iter().try_for_each(|node| match &node.recipe {
            Recipe::Build(drv) if !finished.contains(node.name.as_str()) => {
                GoBuilder::new(&format!("{STORE}{}", node.name), drv)
                    .map_or(Ok(()), |builder| builder.check(&var))
            }
            _ => Ok(()),
        })
    }

    /// Like [Self::execute_trusted], realizing fixed-output nodes through
    /// `fetcher` first. Their builders never run and no sandbox gets network
    /// access. Each fixed output is installed from the binary cache if it has
    /// one, or else downloaded by a supported fetcher and checked against the
    /// pinned hash. An unsupported fetcher fails with
    /// [BuildError::Unsupported] naming the derivation. The transports of
    /// `fetcher` are only called on this thread, one at a time, while other
    /// threads build.
    pub fn execute_trusted_with_fetcher(
        &self,
        cache: &mut BuildCache,
        fetcher: &mut Fetcher<'_>,
    ) -> Result<StoreOutputs, BuildError> {
        let outputs = self.execute(cache, Some(fetcher), StorePlan::execute_built)?;
        Ok(root(outputs))
    }

    /// Like [Self::execute_trusted_with_fetcher], but return every node's
    /// outputs in [Self::order], each with its .drv key. A fixed output also
    /// has the source of its bytes, kept through receipt reuse.
    pub(crate) fn execute_each_trusted(
        &self,
        cache: &mut BuildCache,
        mut fetcher: Option<&mut Fetcher<'_>>,
    ) -> Result<Vec<Realized<'_>>, BuildError> {
        // The question can already build something.
        self.check_environment(cache)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(fetcher) = fetcher.as_deref_mut() {
            self.ask_for_go_modules(cache, fetcher, true, StorePlan::execute_built)?;
        }
        let outputs = self.execute(cache, fetcher, StorePlan::execute_built)?;
        Ok(self
            .order()
            .zip(outputs)
            .map(|(name, (outputs, source))| (name, outputs, source))
            .collect())
    }

    /// Like [Self::execute_each_trusted], running each builder on the host
    /// without a sandbox, straight into the system store: see
    /// [crate::ClosurePlan::without_sandbox]. These builds run one at a
    /// time. Each claims the store paths of its inputs for itself, so two
    /// that share an input would refuse each other, and finds what its
    /// builder left behind among all of this process's descendants.
    #[cfg(target_os = "linux")]
    pub(crate) fn execute_each_unsandboxed(
        &self,
        cache: &mut BuildCache,
        mut fetcher: Option<&mut Fetcher<'_>>,
    ) -> Result<Vec<Realized<'_>>, BuildError> {
        if let Some(fetcher) = fetcher.as_deref_mut() {
            self.ask_for_go_modules(cache, fetcher, false, StorePlan::execute_unsandboxed)?;
        }
        let outputs = self.run_each(
            BUILDING,
            cache,
            fetcher,
            false,
            StorePlan::execute_unsandboxed,
        )?;
        Ok(self
            .order()
            .zip(outputs)
            .map(|(name, (outputs, source))| (name, outputs, source))
            .collect())
    }

    // Only the authenticated receipt reader can reach this path. Recompute
    // each recipe with the same graph walk, with no executor or fetcher.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn replay(
        &self,
        records: &[crate::LocalBuild],
        downloads: &[crate::FetchedOutput],
    ) -> Result<(StoreOutputs, Vec<crate::LocalBuild>), BuildError> {
        let (mut outputs, built) = self.replay_each(records, downloads)?;
        let root = outputs
            .pop()
            .expect("a validated graph always contains its root");
        Ok((root, built))
    }

    /// Like [Self::replay], returning every node's outputs in [Self::order].
    /// Audits outputs that don't depend on each other at the same time, as
    /// many as [Self::with_max_jobs] allows builds. No builder runs, so
    /// [StoreInputs::cores] does not limit them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn replay_each(
        &self,
        records: &[crate::LocalBuild],
        downloads: &[crate::FetchedOutput],
    ) -> Result<(Vec<StoreOutputs>, Vec<crate::LocalBuild>), BuildError> {
        let limits = Limits::new(self.max_jobs, None, self.builds());
        self.replay_with(records, downloads, limits, StorePlan::audit)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn replay_with(
        &self,
        records: &[crate::LocalBuild],
        downloads: &[crate::FetchedOutput],
        limits: Limits,
        audit: impl Fn(&StorePlan) -> Result<Built, BuildError> + Sync,
    ) -> Result<(Vec<StoreOutputs>, Vec<crate::LocalBuild>), BuildError> {
        let mut cache = BuildCache::default();
        let mut fetched = downloads.iter();
        let mut remaining = records;
        // Each build's records, by the store path of any of its outputs. No
        // two nodes of a graph have an output in common.
        let mut groups = BTreeMap::new();
        for node in &self.nodes {
            match &node.recipe {
                Recipe::Build(drv) => {
                    let (group, rest) = remaining
                        .split_at_checked(drv.outputs.len())
                        .ok_or_else(|| Invalid("missing local output".into()))?;
                    remaining = rest;
                    for ((name, output), record) in drv.outputs.iter().zip(group) {
                        if record.drv.strip_prefix(STORE) != Some(node.name.as_str())
                            || record.output != *name
                            || record.store_path.strip_prefix(STORE) != Some(output.path.as_str())
                        {
                            return Err(Invalid("unexpected local build graph".into()));
                        }
                        groups.insert(output.path.as_str(), group);
                    }
                }
                Recipe::Fixed(fixed) => {
                    let record = fetched
                        .next()
                        .ok_or_else(|| Invalid("missing fixed-output receipt".into()))?;
                    let (directory, object) = fixed.reopen_download(&self.builds, record)?;
                    cache
                        .fixed
                        .insert(directory, (object, FixedSource::Download));
                }
            }
        }
        if !remaining.is_empty() || fetched.next().is_some() {
            return Err(Invalid("unexpected extra local receipt entries".into()));
        }
        let check = |plan: StorePlan| {
            let group = plan
                .outputs
                .values()
                .next()
                .and_then(|path| groups.get(path.as_str()))
                .ok_or_else(|| Invalid("missing local outputs".into()))?;
            if group
                .iter()
                .any(|record| plan.recipe_id() != record.recipe_id)
            {
                return Err(Invalid("changed local recipe".into()));
            }
            private_dir(&plan.directory)?;
            let built = audit(&plan)?;
            for record in *group {
                if built.nar_hashes.get(&record.output) != Some(&record.nar_hash) {
                    return Err(BuildError::Output(
                        plan.output_paths()[&record.output].clone(),
                    ));
                }
            }
            Ok(built)
        };
        let checked = self.run_concurrently(CHECKING, &mut cache, None, limits, check);
        let nodes = if limits.jobs > 1 {
            // Several audits need more files and memory than one. Running
            // out of either can look like a bad output, and a caller may
            // delete a build that fails to replay. So only checks that ran
            // one at a time reject a receipt.
            checked.or_else(|error| {
                if cache.only_gone {
                    // All that can be checked was fine.
                    return Err(error);
                }
                cache.receipts.clear();
                // Like the others, this goes on after a build that is gone.
                let one = Limits { jobs: 1, ..limits };
                self.run_concurrently(CHECKING, &mut cache, None, one, check)
            })?
        } else {
            checked?
        };
        // Only the effective outputs are reported as locally built. Every
        // raw copy still participates in the audit, including a kept sibling.
        let mut effective = Vec::new();
        let mut outputs = Vec::with_capacity(nodes.len());
        for (node, (built, _)) in self.nodes.iter().zip(nodes) {
            if let Recipe::Build(drv) = &node.recipe
                && let Some(output) = drv.outputs.values().next()
            {
                let group = groups[output.path.as_str()].iter();
                effective.extend(group.filter(|r| built.contains_key(&r.output)).cloned());
            }
            outputs.push(built);
        }
        Ok((outputs, effective))
    }
}

/// The outputs of the last node, the requested root.
fn root(mut outputs: Vec<(StoreOutputs, Option<FixedSource>)>) -> StoreOutputs {
    outputs
        .pop()
        .expect("a validated graph always contains its root")
        .0
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
