use super::super::{Inputs, STORE};
use crate::{BuildError, Input, RelocatedBuildGraph, StagedInput};
use BuildError::Invalid;
use mise_pkg_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

impl RelocatedBuildGraph {
    /// Build a graph from the result of [crate::FetchedSources::closure].
    /// Supply the pre-relocated sources and dependency outputs
    /// already staged in the private store. A staged output cuts off its build
    /// dependencies. The package itself must be built locally.
    ///
    /// No cache probes, installation or `/bin/sh` mounts are performed.
    /// The builder must be a declared input and work at relocated paths.
    /// See [Self::from_json] for the supported derivations. No builder runs
    /// during planning.
    ///
    /// The caller authenticates the closure and staged trees, including each
    /// relocation receipt. Keep them immutable and alive through execution and
    /// for the lifetime of the local output. Only execute trusted builders.
    pub fn from_flake_closure(
        closure: &FlakeClosure,
        store: &Path,
        staged: &[StagedInput],
    ) -> Result<Self, BuildError> {
        let root = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a full package derivation path".into()))?;
        let leaves: BTreeMap<_, _> = staged
            .iter()
            .map(|item| (&item.input, item.store_name.as_str()))
            .collect();
        let mut local = BTreeMap::new();
        let mut pending = vec![root.to_owned()];
        while let Some(name) = pending.pop() {
            if local.contains_key(&name) {
                continue;
            }
            let drv = lookup(closure, &name)?;
            if drv.outputs.len() != 1 {
                return Err(BuildError::Unsupported(format!(
                    "expected one output for {name}"
                )));
            }
            output(drv, "out")?;
            for edge in Inputs::deserialize(&drv.json["inputs"])?.required()? {
                match &edge {
                    Input::Source(src) => {
                        if !closure.sources.contains(&format!("{STORE}{src}")) {
                            return Err(Invalid(format!("undeclared source {src}")));
                        }
                    }
                    Input::Output { drv, output: key } => {
                        let expected = output(lookup(closure, drv)?, key)?;
                        if let Some(&staged) = leaves.get(&edge) {
                            if staged != expected {
                                return Err(Invalid(format!(
                                    "wrong staged output for {drv}:{key}"
                                )));
                            }
                        } else {
                            pending.push(drv.clone());
                        }
                    }
                }
            }
            local.insert(name, &drv.json);
        }

        // The existing graph validator checks exact bindings, local output
        // names, cycles and all literal store references before any execution.
        let document = serde_json::to_vec(&serde_json::json!({
            "version": 4, "derivations": local
        }))?;
        Self::from_json(&document, root, store, staged)
    }
}

fn lookup<'a>(closure: &'a FlakeClosure, name: &str) -> Result<&'a ClosureDerivation, BuildError> {
    closure
        .derivations
        .get(&format!("{STORE}{name}"))
        .ok_or_else(|| Invalid(format!("missing derivation {name}")))
}

// ClosureDerivation exposes both full output paths and the bare names in
// the v4 document. Check agreement even for leaves the graph won't parse.
fn output<'a>(drv: &'a ClosureDerivation, key: &str) -> Result<&'a str, BuildError> {
    let path = drv
        .outputs
        .get(key)
        .and_then(|p| p.strip_prefix(STORE))
        .ok_or_else(|| Invalid(format!("missing output path for {key}")))?;
    if drv.json["outputs"][key]["path"].as_str() != Some(path) {
        return Err(Invalid(format!("inconsistent output path for {key}")));
    }
    Ok(path)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
