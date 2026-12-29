//! What can't be relocated, before a build that will probably refer to it.
use super::{ClosurePlan, base};
use crate::BuildError;
use crate::derivation::STORE;
use crate::derivation::store::relocation_trees;
use jdix_nix_eval::verified::FlakeClosure;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

/// What was found for the last few sets of dependencies, the newest first.
type Known = Vec<(String, BTreeMap<String, String>)>;
const MAX_KNOWN: usize = 64;
const MAX_KNOWN_BYTES: u64 = 1 << 20;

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
    /// This reads all of those objects. It is empty if nothing has to be built. `known`
    /// is a file that keeps the results for the last sets of objects, so that only the
    /// first build with one takes that time. It is made if its directory is there. One
    /// that is damaged counts as missing, and any can be deleted.
    pub fn unrelocatable_inputs(
        &self,
        closure: &FlakeClosure,
        prefix: &Path,
        known: &Path,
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
        // All that the result depends on. The names in a prefix are as long as it lets them.
        let mut key = Sha256::new();
        let version = (env!("CARGO_PKG_VERSION"), jdix_relocate::TRANSFORM_VERSION);
        key.update(format!("{version:?} {}\n", prefix.as_os_str().len()));
        for (path, object) in &wanted {
            key.update(format!("{path} {}\n", object.nar_hash));
        }
        let key = hex::encode(key.finalize());
        let mut results = read(known).unwrap_or_default();
        if let Some((_, found)) = results.iter().find(|(set, _)| *set == key) {
            return Ok(found.clone());
        }
        let trees = relocation_trees(wanted.into_values());
        let refused = jdix_relocate::refused_trees(&trees, prefix)?;
        let found: BTreeMap<_, _> = (refused.into_iter())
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
            .collect();
        results.insert(0, (key, found.clone()));
        results.truncate(MAX_KNOWN);
        // Without it, the next build only looks again.
        let _ = write(known, &results);
        Ok(found)
    }
}

fn read(path: &Path) -> Option<Known> {
    let mut text = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(MAX_KNOWN_BYTES).read_to_end(&mut text).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Without the oldest of `known` if they are more than [read] reads, and not at all if the
/// newest alone is.
fn write(path: &Path, known: &[(String, BTreeMap<String, String>)]) -> io::Result<()> {
    let mut known = known;
    let text = loop {
        let text = serde_json::to_vec(known)?;
        if text.len() as u64 <= MAX_KNOWN_BYTES {
            break text;
        }
        known = &known[..known.len() - 1];
        if known.is_empty() {
            return Ok(());
        }
    };
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&text)?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_can_be_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known.json");
        let set = |n: usize, bytes: usize| {
            let reason = "x".repeat(bytes);
            let found = BTreeMap::from([("path".to_owned(), reason)]);
            (n.to_string(), found)
        };
        let many: Known = (0..MAX_KNOWN).map(|n| set(n, 30_000)).collect();
        write(&path, &many).unwrap();
        let kept = read(&path).unwrap();
        assert!((30..MAX_KNOWN).contains(&kept.len()), "{}", kept.len());
        assert_eq!(kept, many[..kept.len()]);
        // One that is too large leaves the others.
        write(&path, &[set(0, 2 << 20)]).unwrap();
        assert_eq!(read(&path).unwrap(), kept);
    }
}
