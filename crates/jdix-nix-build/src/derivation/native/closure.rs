use super::super::{Inputs, STORE, fixed::Fixed};
use crate::{BuildError, Input, RelocatedBuildGraph, StagedInput};
use BuildError::Invalid;
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl RelocatedBuildGraph {
    /// Build a graph from the result of [crate::FetchedSources::closure].
    /// Supply the pre-relocated sources and dependency outputs
    /// already staged in the private store, including any required fixed
    /// outputs. A staged output cuts off its build dependencies. The package
    /// itself must be built locally.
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
        let mut leaves = BTreeSet::new();
        for item in staged {
            match &item.input {
                Input::Source(src) => {
                    if !closure.sources.contains(&format!("{STORE}{src}")) {
                        return Err(Invalid(format!("undeclared source {src}")));
                    }
                }
                Input::Output { drv, output: key } => {
                    let producer = lookup(closure, drv)?;
                    if output(producer, drv, key)? != item.store_name {
                        return Err(Invalid(format!("wrong staged output for {drv}:{key}")));
                    }
                }
            }
            leaves.insert(&item.input);
        }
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
            if drv.json["outputs"]["out"].get("hash").is_some() {
                return Err(BuildError::Unsupported(format!(
                    "fixed output {name} must be staged"
                )));
            }
            output(drv, &name, "out")?;
            for edge in Inputs::deserialize(&drv.json["inputs"])?.required()? {
                if !leaves.contains(&edge)
                    && let Input::Output { drv, .. } = edge
                {
                    pending.push(drv);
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

// Check the full path against the v4 document even for staged producers.
// Fixed outputs encode the method and hash instead of a bare store name.
fn output<'a>(drv: &'a ClosureDerivation, name: &str, key: &str) -> Result<&'a str, BuildError> {
    let path = drv
        .outputs
        .get(key)
        .and_then(|p| p.strip_prefix(STORE))
        .ok_or_else(|| Invalid(format!("missing output path for {key}")))?;
    let declared = &drv.json["outputs"][key];
    let matches = if declared.get("hash").is_some() {
        key == "out"
            && drv.outputs.len() == 1
            && Fixed::parse(
                name,
                &serde_json::to_string(&drv.json)?,
                &BTreeMap::new(),
                &BTreeMap::new(),
            )?
            .out == path
    } else {
        declared["path"].as_str() == Some(path)
    };
    if !matches {
        return Err(Invalid(format!(
            "inconsistent output path for {name}:{key}"
        )));
    }
    Ok(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod app;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use app::AppProgram;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod substitute;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
