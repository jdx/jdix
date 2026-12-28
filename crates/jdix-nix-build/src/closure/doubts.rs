//! What can't be relocated, before a build that will probably refer to it.
use super::{ClosurePlan, base};
use crate::BuildError;
use crate::derivation::STORE;
use crate::derivation::store::relocation_trees;
use jdix_nix_eval::verified::FlakeClosure;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Variables of nixpkgs' stdenv with what only runs or is read during the build, or what
/// the outputs must not refer to. See the chapters "Specifying dependencies" and
/// "Controlling phases" of the nixpkgs manual.
const BUILD_ONLY: [&str; 27] = [
    "PATH",
    "SHELL",
    "allowedReferences",
    "allowedRequisites",
    "args",
    "builder",
    "cargoDeps",
    "configurePhase",
    "depsBuildBuild",
    "depsBuildBuildPropagated",
    "depsBuildTarget",
    "depsBuildTargetPropagated",
    "disallowedReferences",
    "disallowedRequisites",
    "goModules",
    "initialPath",
    "nativeBuildInputs",
    "nativeCheckInputs",
    "nativeInstallCheckInputs",
    "npmDeps",
    "outputChecks",
    "patches",
    "propagatedNativeBuildInputs",
    "shell",
    "src",
    "srcs",
    "stdenv",
];

impl ClosurePlan {
    /// Signed objects that the package will probably refer to once it is built, but
    /// that can't be relocated into `prefix`, by store path, with the reason. Then
    /// neither can the package, and nothing says so before its build is done. `prefix`
    /// is empty, private and the one that the package will be relocated into.
    ///
    /// Only a finished build shows what it refers to. So this is reason for a warning,
    /// and not to refuse a build: one that only reads such an object works. It
    /// looks at what the derivation has among its inputs for the host, such as
    /// `buildInputs`, and not at compilers and other tools.
    ///
    /// This reads all of those objects and writes nothing. It is empty if nothing has to
    /// be built.
    pub fn unrelocatable_inputs(
        &self,
        closure: &FlakeClosure,
        prefix: &Path,
    ) -> Result<BTreeMap<String, String>, BuildError> {
        if self.system || self.shell_inputs.is_some() {
            return Ok(BTreeMap::new());
        }
        let builds: BTreeSet<_> = self.builds.iter().map(String::as_str).collect();
        let used = used_by_outputs(closure, &closure.drv_path, &builds);
        let signed: BTreeMap<_, _> = (self.signed_objects())
            .map(|object| (object.store_path.as_str(), object))
            .collect();
        let mut pending: Vec<_> = used.iter().map(String::as_str).collect();
        let mut wanted = BTreeMap::new();
        while let Some(path) = pending.pop() {
            if let Some(object) = signed.get(path)
                && wanted.insert(path, *object).is_none()
            {
                pending.extend(object.references.iter().map(String::as_str));
            }
        }
        if wanted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let trees = relocation_trees(wanted.into_values());
        let refused = jdix_relocate::refused_trees(&trees, prefix)?;
        Ok(refused
            .into_iter()
            .map(|(path, error)| {
                // The object is named already, so say only which file of it is meant.
                let mut reason = error.to_string();
                if let Some(object) = signed.get(path.as_str()) {
                    let tree = object.path.display();
                    for start in [format!("{tree}: "), format!("{tree}/")] {
                        reason = reason.strip_prefix(&start).unwrap_or(&reason).to_owned();
                    }
                }
                (path, reason)
            })
            .collect())
    }
}

/// The outputs of other derivations that the outputs of `root` probably refer to: what
/// it has in variables that are not [BUILD_ONLY], and the same for each of `builds` among
/// them.
fn used_by_outputs(
    closure: &FlakeClosure,
    root: &str,
    builds: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![root.to_owned()];
    while let Some(drv) = pending.pop() {
        if !builds.contains(drv.as_str()) || !seen.insert(drv.clone()) {
            continue;
        }
        let Some(derivation) = closure.derivations.get(&drv) else {
            continue;
        };
        let texts = texts(&derivation.json);
        let inputs = &derivation.json["inputs"]["drvs"];
        for input in inputs.as_object().into_iter().flat_map(Map::keys) {
            let input = format!("{STORE}{}", base(input));
            let Some(from) = closure.derivations.get(&input) else {
                continue;
            };
            for path in from.outputs.values() {
                if texts.iter().any(|text| text.contains(path.as_str())) {
                    used.insert(path.clone());
                    pending.push(input.clone());
                }
            }
        }
    }
    used
}

/// All text in the variables of a derivation that are not [BUILD_ONLY].
fn texts(json: &Value) -> Vec<&str> {
    let mut texts = Vec::new();
    let mut pending = Vec::new();
    for attrs in [&json["env"], &json["structuredAttrs"]] {
        for (key, value) in attrs.as_object().into_iter().flatten() {
            if BUILD_ONLY.contains(&key.as_str()) {
                continue;
            }
            // Of structured attributes, `env` has variables too.
            match value.as_object().filter(|_| key == "env") {
                Some(nested) => pending.extend(
                    (nested.iter())
                        .filter(|(key, _)| !BUILD_ONLY.contains(&key.as_str()))
                        .map(|(_, value)| value),
                ),
                None => pending.push(value),
            }
        }
    }
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) => texts.push(text.as_str()),
            Value::Array(items) => pending.extend(items),
            Value::Object(fields) => pending.extend(fields.values()),
            _ => {}
        }
    }
    texts
}
