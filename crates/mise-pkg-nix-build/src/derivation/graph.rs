use super::fixed::{Fetcher, Fixed, FixedSource, is_fixed};
use super::store::{Context, Pool, StoreInputs, StoreOutput, StorePlan, check_references};
use super::store::{LocalObject, check_sandbox_paths, private_dir};
use super::{Derivation, STORE};
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// In-memory receipts for successful graph nodes. Sharing this across calls
/// permits reuse in one process. Existing directories alone are never trusted.
/// Receipts are keyed by build directory, which names the mounted private
/// trees as well as the recipe.
#[derive(Debug, Default)]
pub struct BuildCache {
    nar_hashes: BTreeMap<PathBuf, String>,
    fixed: BTreeMap<PathBuf, (LocalObject, FixedSource)>,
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
    fn out(&self) -> &str {
        match self {
            Recipe::Build(drv) => &drv.outputs["out"].path,
            Recipe::Fixed(fixed) => &fixed.out,
        }
    }
}

/// A dependency-ordered Linux build. Only the selected root's uncached
/// derivations belong in the document. Every node sees its inputs' closures
/// read-only at their original store paths, as in Nix's sandbox.
pub struct BuildGraph {
    builds: PathBuf,
    pool: Pool,
    leaves: BTreeMap<Input, String>,
    sandbox_paths: BTreeMap<String, String>,
    nodes: Vec<Node>,
}

struct Node {
    name: String,
    recipe: Recipe,
    edges: BTreeSet<Input>,
    /// Other fixed-output .drv keys realized by this node: same output path.
    aliases: Vec<String>,
}

/// A node's .drv key and output, with a fixed output's source.
pub(crate) type Realized<'a> = (&'a str, StoreOutput, Option<FixedSource>);

fn edge(name: &str) -> Input {
    Input::Output {
        drv: name.into(),
        output: "out".into(),
    }
}

impl BuildGraph {
    /// Validate a v4 graph and its direct edges without executing builders.
    /// `root` is the bare .drv key. Every source and external derivation output
    /// must have exactly one binding to a verified object in `inputs`. Local
    /// outputs cannot be shadowed by inputs. Outputs appear under `builds`, an
    /// existing canonical private directory. No evaluator or system Nix is invoked.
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
        if !cfg!(target_os = "linux") {
            return Err(Unsupported(
                "store-path graph builds require Linux Bubblewrap; use RelocatedBuildGraph on macOS"
                    .into(),
            ));
        }
        let doc: Document = serde_json::from_slice(json)?;
        if doc.version != 4 {
            return Err(Unsupported("expected a v4 graph".into()));
        }
        let mut drvs = BTreeMap::new();
        for (name, value) in doc.derivations {
            let recipe = if is_fixed(value.get()) {
                Recipe::Fixed(Fixed::parse(&name, value.get())?)
            } else {
                let drv: Derivation = serde_json::from_str(value.get())?;
                drv.validate(&name)?;
                Recipe::Build(drv)
            };
            drvs.insert(name, recipe);
        }
        if !drvs.contains_key(root) {
            return Err(Invalid(format!("unknown graph root {root}")));
        }
        // Fixed outputs with the same name and hash have the same store path,
        // whatever their URLs. Realize each path once and let the other
        // derivations alias that node. Prefer a supported fetcher whose
        // mirrors list, if any, is bound, then any supported fetcher.
        let mut by_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, recipe) in &drvs {
            if let Recipe::Fixed(fixed) = recipe {
                by_out
                    .entry(fixed.out.clone())
                    .or_default()
                    .push(name.clone());
            }
        }
        let mut aliases: BTreeMap<String, String> = BTreeMap::new();
        let mut aliased = Vec::new();
        for names in by_out.into_values().filter(|names| names.len() > 1) {
            let ready = |name: &String| matches!(&drvs[name], Recipe::Fixed(f) if f.ready(inputs));
            // With none ready, only a binary cache can realize the output, so
            // pick one whose inputs are all bound.
            let bound = |name: &String| {
                matches!(&drvs[name], Recipe::Fixed(f)
                    if f.mirrors().is_none_or(|m| inputs.bindings.contains_key(&m)))
            };
            let canonical = names
                .iter()
                .find(|n| preferred.contains(*n))
                .or_else(|| names.iter().find(|n| ready(n)))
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
        if let Some((alias, _)) = aliases.get_key_value(root) {
            reached_aliases.insert(alias);
        }
        let root = resolve(root);
        private_dir(builds)?;
        let pool = Pool::new(&inputs.objects)?;
        check_sandbox_paths(&inputs.sandbox_paths, &pool)?;
        let leaves = &inputs.bindings;
        let mut leaf_names = BTreeMap::new();
        for (input, path) in leaves {
            let name = path.strip_prefix(STORE).unwrap_or_default();
            if matches!(input, Input::Output { drv, .. }
                if drvs.contains_key(drv) || aliases.contains_key(drv))
                || matches!(input, Input::Source(src) if src != name)
                || !pool.contains(name)
            {
                return Err(Invalid(format!("invalid binding for {input:?}")));
            }
            leaf_names.insert(input, name);
        }
        let sandbox_roots = inputs
            .sandbox_paths
            .values()
            .filter_map(|s| s.strip_prefix(STORE)?.split('/').next());
        let shared = pool.closure(sandbox_roots)?;
        let mut names = BTreeSet::new();
        for recipe in drvs.values() {
            let out = recipe.out();
            if pool.contains(out) || !names.insert(out) {
                return Err(Invalid(format!("ambiguous output {out}")));
            }
        }

        // Iterative postorder avoids recursion on deep input chains. A shared
        // dependency is completed once, irrespective of how many parents use it.
        let mut pending = vec![(root.clone(), false)];
        let mut visiting = BTreeSet::new();
        let mut complete = BTreeSet::new();
        let mut used = BTreeSet::new();
        let mut order = Vec::new();
        while let Some((name, finish)) = pending.pop() {
            if finish {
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
                    // inputs are mounted or built. Bound ones count as used.
                    // Only a mirrors list is read, and it must be bound.
                    used.extend(
                        fixed
                            .inputs
                            .iter()
                            .filter(|input| leaf_names.contains_key(input))
                            .cloned(),
                    );
                    if let Some(input) = fixed.mirrors()
                        && !leaf_names.contains_key(&input)
                    {
                        return Err(Invalid(format!("missing graph input {input:?}")));
                    }
                    pending.push((name, true));
                    continue;
                }
            };
            pending.push((name, true));
            let edges = drv.inputs.required()?;
            let mut direct = BTreeSet::new();
            let mut external = Vec::new();
            let mut local = false;
            for input in edges.iter().rev() {
                if let Some(&leaf) = leaf_names.get(input) {
                    used.insert(input.clone());
                    external.push(leaf);
                    direct.insert(leaf);
                } else if let Input::Output { drv, output } = input
                    && let Some(child) = drvs.get(&resolve(drv))
                    && output == "out"
                {
                    if let Some((alias, _)) = aliases.get_key_value(drv) {
                        reached_aliases.insert(alias);
                    }
                    pending.push((resolve(drv), false));
                    direct.insert(child.out());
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
            let out = drv.outputs["out"].path.as_str();
            check_references(drv, |name| {
                name == out
                    || direct.contains(name)
                    || closure.contains_key(name)
                    || shared.contains_key(name)
                    || (local && (pool.contains(name) || names.contains(name)))
            })?;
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
        for name in order {
            let recipe = drvs.remove(&name).unwrap();
            let edges = match &recipe {
                Recipe::Build(drv) => drv.inputs.required()?,
                Recipe::Fixed(fixed) => fixed.mirrors().into_iter().collect(),
            };
            let aliases = aliases
                .iter()
                .filter(|(_, canonical)| **canonical == name)
                .map(|(alias, _)| alias.clone())
                .collect();
            nodes.push(Node {
                name,
                recipe,
                edges,
                aliases,
            });
        }
        Ok(Self {
            builds: builds.into(),
            pool,
            leaves: leaves.clone(),
            sandbox_paths: inputs.sandbox_paths.clone(),
            nodes,
        })
    }

    /// Each local .drv key appears once, with the requested root last.
    /// Fixed-output derivations with the same output path, such as one file
    /// from different URLs, are realized once under a single key.
    pub fn order(&self) -> impl Iterator<Item = &str> {
        self.nodes.iter().map(|node| node.name.as_str())
    }

    /// Run trusted builders sequentially under Bubblewrap. Keep the build
    /// directory and all input objects immutable and exclusively held
    /// throughout. Revalidate cached outputs before any consumer sees them. A
    /// failed node stops execution and successful dependencies remain available
    /// for retry.
    ///
    /// A graph with a fixed-output node needs network access: use
    /// [Self::execute_trusted_with_fetcher]. Here, a fixed output without a
    /// receipt in `cache` fails with [BuildError::Unsupported].
    pub fn execute_trusted(&self, cache: &mut BuildCache) -> Result<StoreOutput, BuildError> {
        self.run(cache, None, StorePlan::execute_trusted)
    }

    /// Like [Self::execute_trusted], realizing fixed-output nodes through
    /// `fetcher` first. Their builders never run and no sandbox gets network
    /// access. Each fixed output is installed from the binary cache if it has
    /// one, or else downloaded by a supported fetcher and checked against the
    /// pinned hash. An unsupported fetcher fails with
    /// [BuildError::Unsupported] naming the derivation.
    pub fn execute_trusted_with_fetcher(
        &self,
        cache: &mut BuildCache,
        fetcher: &mut Fetcher<'_>,
    ) -> Result<StoreOutput, BuildError> {
        self.run(cache, Some(fetcher), StorePlan::execute_trusted)
    }

    /// Like [Self::execute_trusted_with_fetcher], but return every node's
    /// output in [Self::order], each with its .drv key. A fixed output also
    /// has the source of its bytes, kept through receipt reuse.
    pub(crate) fn execute_each_trusted(
        &self,
        cache: &mut BuildCache,
        fetcher: Option<&mut Fetcher<'_>>,
    ) -> Result<Vec<Realized<'_>>, BuildError> {
        let outputs = self.run_each(cache, fetcher, StorePlan::execute_trusted)?;
        Ok(self
            .order()
            .zip(outputs)
            .map(|(name, (output, source))| (name, output, source))
            .collect())
    }

    // Only the authenticated receipt reader can reach this path. Recompute
    // each recipe with the same graph walk, with no executor or fetcher.
    #[cfg(target_os = "linux")]
    pub(crate) fn replay(
        &self,
        records: &[crate::LocalBuild],
        downloads: &[crate::FetchedOutput],
    ) -> Result<StoreOutput, BuildError> {
        let mut cache = BuildCache::default();
        let mut fetched = downloads.iter();
        let mut built = records.iter();
        for node in &self.nodes {
            match &node.recipe {
                Recipe::Build(_) => {
                    if built.next().and_then(|r| r.drv.strip_prefix(STORE))
                        != Some(node.name.as_str())
                    {
                        return Err(Invalid("unexpected local build graph".into()));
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
        if built.next().is_some() || fetched.next().is_some() {
            return Err(Invalid("unexpected extra local receipt entries".into()));
        }
        let mut records = records.iter();
        self.run(&mut cache, None, |plan| {
            let record = records
                .next()
                .ok_or_else(|| Invalid("missing local build".into()))?;
            if plan.recipe_id() != record.recipe_id || plan.store_path() != record.store_path {
                return Err(Invalid("changed local recipe or output".into()));
            }
            private_dir(&plan.directory)?;
            let output = plan.audit()?;
            if output.object.nar_hash != record.nar_hash {
                return Err(BuildError::Output(plan.output_path()));
            }
            Ok(output)
        })
    }

    fn run(
        &self,
        cache: &mut BuildCache,
        fetcher: Option<&mut Fetcher<'_>>,
        execute: impl FnMut(StorePlan) -> Result<StoreOutput, BuildError>,
    ) -> Result<StoreOutput, BuildError> {
        let mut outputs = self.run_each(cache, fetcher, execute)?;
        Ok(outputs
            .pop()
            .expect("a validated graph always contains its root")
            .0)
    }

    fn run_each(
        &self,
        cache: &mut BuildCache,
        mut fetcher: Option<&mut Fetcher<'_>>,
        mut execute: impl FnMut(StorePlan) -> Result<StoreOutput, BuildError>,
    ) -> Result<Vec<(StoreOutput, Option<FixedSource>)>, BuildError> {
        let mut pool = self.pool.clone();
        let mut built = BTreeMap::new();
        let mut outputs = Vec::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            let bindings = node
                .edges
                .iter()
                .map(|key| {
                    let path = self.leaves.get(key).unwrap_or_else(|| &built[key]);
                    (key.clone(), path.clone())
                })
                .collect();
            let drv = match &node.recipe {
                Recipe::Build(drv) => drv,
                Recipe::Fixed(fixed) => {
                    let (output, source) = fixed.realize(
                        &self.builds,
                        &pool,
                        fetcher.as_deref_mut(),
                        &mut cache.fixed,
                    )?;
                    if index + 1 < self.nodes.len() {
                        pool.insert(output.object.clone())?;
                        for name in node.aliases.iter().chain([&node.name]) {
                            built.insert(edge(name), output.object.store_path.clone());
                        }
                    }
                    outputs.push((output, Some(source)));
                    continue;
                }
            };
            let context = Context {
                builds: &self.builds,
                pool: &pool,
                sandbox_paths: &self.sandbox_paths,
            };
            // Only this recipe and its own closure affect its key, never
            // unrelated siblings or the input document's map ordering.
            let identity = serde_json::to_vec(&("graph-v2", &node.name, drv))?;
            let plan = StorePlan::prepare(drv, &identity, &context, &bindings)?;
            let output = if let Some(expected) = cache.nar_hashes.get(&plan.directory) {
                let path = plan.output_path();
                match plan.audit() {
                    Ok(output) if output.object.nar_hash == *expected => output,
                    _ => return Err(BuildError::Output(path)),
                }
            } else {
                let directory = plan.directory.clone();
                let output = execute(plan)?;
                cache
                    .nar_hashes
                    .insert(directory, output.object.nar_hash.clone());
                output
            };
            if index + 1 < self.nodes.len() {
                pool.insert(output.object.clone())?;
                built.insert(edge(&node.name), output.object.store_path.clone());
            }
            outputs.push((output, None));
        }
        Ok(outputs)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
