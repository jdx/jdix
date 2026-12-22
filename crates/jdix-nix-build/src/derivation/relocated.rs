use super::{Derivation, Document, relocate, relocate_env, rewrite, validate_staged};
use crate::{BuildError, BuildPlan, BuiltOutput, Input, StagedInput, output};
use BuildError::{Invalid, Unsupported};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// In-memory receipts for successful graph nodes. Sharing this across calls
/// permits reuse in one process. Existing directories alone are never trusted.
#[derive(Debug, Default)]
pub struct RelocatedBuildCache {
    digests: BTreeMap<String, [u8; 32]>,
}

/// A dependency-ordered Linux or macOS build. Only the selected root's uncached
/// derivations belong in the document. Provide pre-relocated leaves separately.
pub struct RelocatedBuildGraph {
    store: PathBuf,
    nodes: Vec<Node>,
    leaves: BTreeMap<Input, StagedInput>,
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

impl RelocatedBuildGraph {
    /// Validate a v4 graph and its direct edges without executing builders.
    /// `root` is the bare .drv key. Every source and external derivation output
    /// must have exactly one authenticated staging binding. Local outputs cannot
    /// be shadowed by staged inputs. No evaluator or system Nix is invoked.
    pub fn from_json(
        json: &[u8],
        root: &str,
        store: &Path,
        staged: &[StagedInput],
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(
                "graph builds require Linux Bubblewrap or macOS sandbox-exec".into(),
            ));
        }
        let doc: Document = serde_json::from_slice(json)?;
        if doc.version != 4 {
            return Err(Unsupported("expected a v4 graph".into()));
        }
        let drvs = doc.derivations;
        if !drvs.contains_key(root) {
            return Err(Invalid(format!("unknown graph root {root}")));
        }
        let bindings = validate_staged(store, staged)?;
        let mut names: BTreeSet<_> = bindings.paths.keys().copied().collect();
        let mut leaves = BTreeMap::new();
        for item in staged {
            if matches!(&item.input, Input::Output { drv, .. } if drvs.contains_key(drv))
                || leaves.insert(item.input.clone(), item.clone()).is_some()
            {
                return Err(Invalid(format!("ambiguous binding for {:?}", item.input)));
            }
        }
        // The private path of an output depends on digests of its inputs, so it
        // is unknown before the build. NUL cannot occur in a name or a staged
        // path, so this stand-in never looks like other text.
        let mut unbuilt = BTreeMap::new();
        for (name, drv) in &drvs {
            let out = drv.validate_without_build_files(name)?;
            unbuilt.insert(out, format!("\0{out}\0"));
            if !names.insert(out) {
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
            let mut paths = BTreeMap::new();
            for input in edges.iter().rev() {
                let (object, path) = if let Some(leaf) = leaves.get(input) {
                    used.insert(input.clone());
                    let object = leaf.store_name.as_str();
                    (object, bindings.paths[object])
                } else if let Input::Output { drv, output } = input
                    && let Some(child) = drvs.get(drv)
                    && output == "out"
                {
                    pending.push((drv.clone(), false));
                    let object = child.outputs["out"].path.as_str();
                    (object, unbuilt[object].as_str())
                } else {
                    return Err(Invalid(format!("missing graph input {input:?}")));
                };
                paths.insert(object, path);
            }
            // Check even the last consumer's literal references before
            // starting work. Names that are equal here are equal in the build.
            rewrite(&drv.builder, &paths)?;
            let out = drv.outputs["out"].path.as_str();
            paths.insert(out, &unbuilt[out]);
            relocate_env(&drv.env, out, &paths)?;
            for arg in &drv.args {
                relocate(arg, out, &paths)?;
            }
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
            store: store.into(),
            nodes,
            leaves,
        })
    }

    /// Each local .drv key appears once, with the requested root last.
    pub fn order(&self) -> impl Iterator<Item = &str> {
        self.nodes.iter().map(|node| node.name.as_str())
    }

    /// Run trusted builders sequentially under the host sandbox: Bubblewrap on
    /// Linux, `sandbox-exec` on macOS. Keep the private
    /// store and all staged closures immutable and exclusively held throughout.
    /// Revalidate cached outputs before any consumer sees them. A failed node
    /// stops execution and successful dependencies remain available for retry.
    pub fn execute_trusted(
        &self,
        cache: &mut RelocatedBuildCache,
    ) -> Result<BuiltOutput, BuildError> {
        self.run(cache, BuildPlan::execute_trusted)
    }

    fn run(
        &self,
        cache: &mut RelocatedBuildCache,
        mut execute: impl FnMut(BuildPlan) -> Result<BuiltOutput, BuildError>,
    ) -> Result<BuiltOutput, BuildError> {
        let mut bindings = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let staged: Vec<_> = node
                .edges
                .iter()
                .map(|key| self.leaves.get(key).unwrap_or_else(|| &bindings[key]))
                .collect();
            // Only this recipe and its own direct bindings affect its key,
            // never unrelated siblings or the input document's map ordering.
            let identity = serde_json::to_vec(&("graph-v1", &node.name, &node.drv))?;
            let plan = BuildPlan::prepare_one(&node.drv, &identity, &self.store, staged, true)?;
            let closure = plan.inputs.iter().cloned().collect();
            let built = if let Some(&digest) = cache.digests.get(&plan.id) {
                let path = plan.output_path();
                if !plan.directory.symlink_metadata()?.is_dir()
                    || output::digest(&path, &plan.inputs)? != digest
                {
                    return Err(BuildError::Output(path));
                }
                BuiltOutput {
                    path,
                    recipe_id: plan.id,
                    tree_sha256: digest,
                }
            } else {
                let built = execute(plan)?;
                cache
                    .digests
                    .insert(built.recipe_id.clone(), built.tree_sha256);
                built
            };
            if index + 1 == self.nodes.len() {
                return Ok(built);
            }
            let input = edge(&node.name);
            let receipt_sha256 = Sha256::new()
                .chain_update(b"mise-pkg-local-input-v1")
                .chain_update(built.recipe_id.as_bytes())
                .chain_update(built.tree_sha256)
                .finalize()
                .into();
            bindings.insert(
                input.clone(),
                StagedInput {
                    input,
                    store_name: node.drv.outputs["out"].path.clone(),
                    path: built.path,
                    closure,
                    receipt_sha256,
                },
            );
        }
        unreachable!("a validated graph always contains its root")
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
