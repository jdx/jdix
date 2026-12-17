use super::store::{Context, Pool, StoreInputs, StoreOutput, StorePlan, check_references};
use super::store::{check_sandbox_paths, nix32, private_dir};
use super::{Derivation, Document, STORE, check_name};
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// In-memory receipts for successful graph nodes. Sharing this across calls
/// permits reuse in one process. Existing directories alone are never trusted.
/// A receipt also records which private trees were mounted. Two copies of an
/// object with the same NAR hash, such as a raw tree and the mise-pkg-store
/// layout with relative dependency links, can look different to a builder.
#[derive(Debug, Default)]
pub struct BuildCache {
    receipts: BTreeMap<String, (String, [u8; 32])>,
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
    drv: Derivation,
    edges: BTreeSet<Input>,
}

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
        if !cfg!(target_os = "linux") {
            return Err(Unsupported("graph builds require Linux Bubblewrap".into()));
        }
        let doc: Document = serde_json::from_slice(json)?;
        if doc.version != 4 {
            return Err(Unsupported("expected a v4 graph".into()));
        }
        let drvs = doc.derivations;
        if !drvs.contains_key(root) {
            return Err(Invalid(format!("unknown graph root {root}")));
        }
        private_dir(builds)?;
        let pool = Pool::new(&inputs.objects)?;
        check_sandbox_paths(&inputs.sandbox_paths, &pool)?;
        let leaves = &inputs.bindings;
        let mut leaf_names = BTreeMap::new();
        for (input, path) in leaves {
            let name = path.strip_prefix(STORE).unwrap_or_default();
            if matches!(input, Input::Output { drv, .. } if drvs.contains_key(drv))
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
        for (name, drv) in &drvs {
            let out = drv.validate(name)?;
            if pool.contains(out) || !names.insert(out) {
                return Err(Invalid(format!("ambiguous output {out}")));
            }
        }

        // Iterative postorder avoids recursion on deep input chains. A shared
        // dependency is completed once, irrespective of how many parents use it.
        let mut pending = vec![(root.to_owned(), false)];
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
            let drv = &drvs[&name];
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
                    && let Some(child) = drvs.get(drv)
                    && output == "out"
                {
                    pending.push((drv.clone(), false));
                    direct.insert(child.outputs["out"].path.as_str());
                    local = true;
                } else {
                    return Err(Invalid(format!("missing graph input {input:?}")));
                }
            }
            // Check even the last consumer's literal references before
            // starting work. A local dependency's output can make more objects
            // available, known only once it is built. Planning that node
            // checks its references against its actual closure again.
            let closure = pool.closure(external)?;
            let out = drv.outputs["out"].path.as_str();
            check_references(drv, |name| {
                name == out
                    || direct.contains(name)
                    || closure.contains_key(name)
                    || shared.contains_key(name)
                    || (local && check_name(name).is_ok())
            })?;
        }
        if order.len() != drvs.len() || used.len() != leaves.len() {
            return Err(Invalid(
                "unreachable derivations or unused staged inputs".into(),
            ));
        }
        let mut drvs = drvs;
        let mut nodes = Vec::new();
        for name in order {
            let drv = drvs.remove(&name).unwrap();
            let edges = drv.inputs.required()?;
            nodes.push(Node { name, drv, edges });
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
    pub fn order(&self) -> impl Iterator<Item = &str> {
        self.nodes.iter().map(|node| node.name.as_str())
    }

    /// Run trusted builders sequentially under Bubblewrap. Keep the build
    /// directory and all input objects immutable and exclusively held
    /// throughout. Revalidate cached outputs before any consumer sees them. A
    /// failed node stops execution and successful dependencies remain available
    /// for retry.
    pub fn execute_trusted(&self, cache: &mut BuildCache) -> Result<StoreOutput, BuildError> {
        self.run(cache, StorePlan::execute_trusted)
    }

    fn run(
        &self,
        cache: &mut BuildCache,
        mut execute: impl FnMut(StorePlan) -> Result<StoreOutput, BuildError>,
    ) -> Result<StoreOutput, BuildError> {
        let mut pool = self.pool.clone();
        let mut built = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let bindings = node
                .edges
                .iter()
                .map(|key| {
                    let path = self.leaves.get(key).unwrap_or_else(|| &built[key]);
                    (key.clone(), path.clone())
                })
                .collect();
            let context = Context {
                builds: &self.builds,
                pool: &pool,
                sandbox_paths: &self.sandbox_paths,
            };
            // Only this recipe and its own closure affect its key, never
            // unrelated siblings or the input document's map ordering.
            let identity = serde_json::to_vec(&("graph-v2", &node.name, &node.drv))?;
            let plan = StorePlan::prepare(&node.drv, &identity, &context, &bindings)?;
            let mounts = plan.mounts_sha256()?;
            let output = if let Some((expected, built_with)) = cache.receipts.get(&plan.id) {
                if *built_with != mounts {
                    return Err(BuildError::Occupied(plan.directory));
                }
                let path = plan.output_path();
                match plan.audit() {
                    Ok((nar_sha256, references)) if nix32(&nar_sha256) == *expected => {
                        plan.finish(nar_sha256, references)
                    }
                    _ => return Err(BuildError::Output(path)),
                }
            } else {
                let output = execute(plan)?;
                cache.receipts.insert(
                    output.recipe_id.clone(),
                    (output.object.nar_hash.clone(), mounts),
                );
                output
            };
            if index + 1 == self.nodes.len() {
                return Ok(output);
            }
            pool.insert(output.object.clone())?;
            built.insert(edge(&node.name), output.object.store_path);
        }
        unreachable!("a validated graph always contains its root")
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
