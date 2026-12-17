use super::{BoundSource, FlakeSources};
use crate::{BuildError, LockedFlakeBundle};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::{FlakeInput, locked_inputs};
use mise_pkg_store::source::Entry;
use std::collections::BTreeMap;

type Files = BTreeMap<String, String>;

impl FlakeSources<'_> {
    /// Authenticate the root source bundle and check every flake's declared
    /// inputs against the original, unresolved lock edges. Supply an independently
    /// trusted [LockedFlakeBundle::digest] of the full root map.
    ///
    /// The root and selected input directories together must fit 128 files and
    /// 1 MiB of UTF-8 text, with canonical paths up to 512 bytes. Source-only
    /// inputs and symlinks in the selected directories are unsupported.
    /// This does not evaluate outputs, follow imports or authorize a build.
    pub fn check_declarations(
        &self,
        root: &BTreeMap<String, String>,
        root_sha256: [u8; 32],
    ) -> Result<(), BuildError> {
        let inputs = self.inputs(root, root_sha256)?;
        locked_inputs::reconcile_all(root, self.lock(), &inputs)
            .map(|_| ())
            .map_err(|err| Invalid(format!("flake declarations: {err}")))
    }

    /// Plan a package from the authenticated root and locked input archives.
    /// Supply the same independently trusted bundle digest as for
    /// [Self::check_declarations]. All declaration checks run before evaluation.
    ///
    /// Returns untrusted attributes only. This never runs a builder, fetches
    /// a source or grants permission to execute the returned plan.
    pub fn plan_package(
        &self,
        root: &BTreeMap<String, String>,
        root_sha256: [u8; 32],
        system: &str,
        package: &str,
    ) -> Result<mise_pkg_nix_eval::PackagePlan, BuildError> {
        let inputs = self.inputs(root, root_sha256)?;
        mise_pkg_nix_eval::plan_locked_package_graph(root, self.lock(), &inputs, system, package)
            .map_err(|err| Invalid(format!("flake package: {err}")))
    }

    fn inputs(
        &self,
        root: &Files,
        root_sha256: [u8; 32],
    ) -> Result<BTreeMap<String, FlakeInput<'_>>, BuildError> {
        // Authenticate even unused files before admitting any root expressions.
        if LockedFlakeBundle::digest(root)? != root_sha256 {
            return Err(Invalid("root source bundle digest mismatch".into()));
        }
        let mut budget = Budget {
            files: 128 - root.len(),
            bytes: (1 << 20) - root.values().map(String::len).sum::<usize>(),
        };
        let mut inputs = BTreeMap::new();
        for (label, source) in &self.sources {
            if source.flake_nix().is_none() {
                return Err(Unsupported(format!("non-flake input {label:?}")));
            }
            let files = budget
                .collect(source)
                .map_err(|err| Invalid(format!("source node {label:?}: {err}")))?;
            let pin = self.graph.nodes[label]
                .source
                .as_ref()
                .ok_or_else(|| Invalid(format!("missing source pin for {label:?}")))?;
            inputs.insert(label.clone(), FlakeInput { source: pin, files });
        }
        Ok(inputs)
    }
}

// Share the evaluator's limits across the root and all selected trees.
// Charge each file before copying its path or contents.
struct Budget {
    files: usize,
    bytes: usize,
}

impl Budget {
    fn collect(&mut self, source: &BoundSource<'_>) -> Result<Files, &'static str> {
        let mut files = BTreeMap::new();
        // Include the separator so selecting sub/ cannot admit submarine/.
        let mut prefix = source.dir.clone();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        for (path, entry) in source.tree.entries() {
            let Some(relative) = path.strip_prefix(prefix.as_bytes()) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let path = std::str::from_utf8(relative).map_err(|_| "invalid source path")?;
            // The canonical NAR decoder already rejects empty, dot and parent components.
            if path.len() > 512
                || !path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-._/".contains(&byte))
            {
                return Err("invalid evaluator source path");
            }
            match entry {
                Entry::Directory => {}
                Entry::Symlink { .. } => return Err("symlink in flake source"),
                Entry::Regular { contents, .. } => {
                    if self.files == 0 || contents.len() > self.bytes {
                        return Err("combined source trees exceed evaluator limits");
                    }
                    self.files -= 1;
                    self.bytes -= contents.len();
                    let text =
                        std::str::from_utf8(contents).map_err(|_| "non-UTF-8 flake source")?;
                    files.insert(path.to_owned(), text.to_owned());
                }
            }
        }
        Ok(files)
    }
}
