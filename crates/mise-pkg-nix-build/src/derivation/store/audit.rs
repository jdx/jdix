//! Audit built outputs and assemble their runtime closures.

use super::{Built, LocalObject, STORE, StoreOutput, StorePlan, hash_part, nix32};
use crate::{BuildError, output};
use std::collections::{BTreeMap, BTreeSet};

impl StorePlan {
    /// Hash and scan every output, reject reference cycles between them,
    /// then apply the derivation's output checks.
    pub(crate) fn audit(&self) -> Result<Built, BuildError> {
        let mut candidates = BTreeMap::new();
        for name in self.closure.keys().chain(self.outputs.values()) {
            candidates.insert(hash_part(name), format!("{STORE}{name}"));
        }
        let mut audits = BTreeMap::new();
        for (name, path) in &self.outputs {
            // Like Nix, every output must exist, even one already valid.
            let path = self.directory.join(path);
            if path.symlink_metadata().is_err() {
                return Err(BuildError::Output(path));
            }
            let audit = output::audit_store(&path, &candidates)?;
            // macOS stages inputs with relocate_store, which keeps store
            // names and cannot point a dangling reference anywhere safe.
            // Refuse the output here, before a dependent build would.
            #[cfg(target_os = "macos")]
            if let Some(reference) = audit.dangling.first() {
                return Err(BuildError::Reference {
                    output: path,
                    reference: reference.clone(),
                });
            }
            audits.insert(name.as_str(), audit);
        }
        self.check_cycles(&audits)?;
        let nar_hashes = audits
            .iter()
            .map(|(name, audit)| ((*name).to_owned(), nix32(&audit.nar_sha256)))
            .collect();
        let objects: BTreeMap<&str, LocalObject> = audits
            .iter()
            .map(|(name, audit)| {
                let path = &self.outputs[*name];
                let object = match self.kept_closure.get(path) {
                    Some(kept) if self.kept.contains(*name) => kept.clone(),
                    _ => LocalObject {
                        store_path: format!("{STORE}{path}"),
                        nar_hash: nix32(&audit.nar_sha256),
                        path: self.directory.join(path),
                        references: audit.references.clone(),
                    },
                };
                (path.as_str(), object)
            })
            .collect();
        let mut outputs = BTreeMap::new();
        for (name, audit) in &audits {
            let path = self.outputs[*name].as_str();
            let mut output = self.finish(&objects, path);
            output.dangling = audit.dangling.clone();
            if self.kept.contains(*name) {
                // Both the rebuilt copy and the valid object kept in its
                // place must pass the output's checks.
                if let Some(checks) = self.checks.get(*name) {
                    let mut rebuilt = objects.clone();
                    rebuilt.insert(
                        path,
                        LocalObject {
                            store_path: format!("{STORE}{path}"),
                            nar_hash: nix32(&audit.nar_sha256),
                            path: self.directory.join(path),
                            references: audit.references.clone(),
                        },
                    );
                    checks.check(&self.finish(&rebuilt, path), audit.nar_size)?;
                    checks.check(&output, output::nar_size(&output.object.path)?)?;
                }
                continue;
            }
            if let Some(checks) = self.checks.get(*name) {
                checks.check(&output, audit.nar_size)?;
            }
            outputs.insert((*name).to_owned(), output);
        }
        Ok(Built {
            nar_hashes,
            outputs,
        })
    }

    /// Nix registers the outputs of one build in dependency order and fails
    /// when the outputs refer to each other in a cycle. A self-reference is
    /// fine.
    fn check_cycles(&self, audits: &BTreeMap<&str, output::Audit>) -> Result<(), BuildError> {
        let by_path: BTreeMap<String, &str> = self
            .outputs
            .iter()
            .map(|(name, path)| (format!("{STORE}{path}"), name.as_str()))
            .collect();
        let edges = |name: &str| -> Vec<&str> {
            audits[name]
                .references
                .iter()
                .filter_map(|r| by_path.get(r).copied())
                .filter(|other| *other != name)
                .collect()
        };
        // Iterative depth-first search: grey on the stack, black when done.
        let mut done = BTreeSet::new();
        for &start in audits.keys() {
            if done.contains(start) {
                continue;
            }
            let mut stack = vec![(start, edges(start), 0)];
            let mut grey = BTreeSet::from([start]);
            while let Some((name, next, index)) = stack.last_mut() {
                let Some(&child) = next.get(*index) else {
                    grey.remove(*name);
                    done.insert(*name);
                    stack.pop();
                    continue;
                };
                *index += 1;
                if grey.contains(child) {
                    return Err(BuildError::OutputCycle {
                        output: child.to_owned(),
                        from: (*name).to_owned(),
                    });
                }
                if !done.contains(child) {
                    grey.insert(child);
                    stack.push((child, edges(child), 0));
                }
            }
        }
        Ok(())
    }

    /// One output's object and runtime closure. Sibling outputs come from
    /// `objects`, the rest from the mounted or kept closures.
    fn finish(&self, objects: &BTreeMap<&str, LocalObject>, path: &str) -> StoreOutput {
        let object = objects[path].clone();
        let mut pending: Vec<_> = object
            .references
            .iter()
            .map(|r| r[STORE.len()..].to_owned())
            .collect();
        let mut seen = BTreeSet::from([path.to_owned()]);
        let mut runtime_closure = vec![object.clone()];
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            // Audited references and closure members are always mounted,
            // outputs of this build or kept.
            let dependency = objects
                .get(name.as_str())
                .or_else(|| self.closure.get(&name))
                .or_else(|| self.kept_closure.get(&name))
                .expect("audited references are known objects");
            pending.extend(
                dependency
                    .references
                    .iter()
                    .map(|r| r[STORE.len()..].to_owned()),
            );
            runtime_closure.push(dependency.clone());
        }
        StoreOutput {
            object,
            recipe_id: self.id.clone(),
            runtime_closure,
            dangling: BTreeSet::new(),
        }
    }
}
