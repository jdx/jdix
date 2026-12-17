//! Plan from verified full source archives. Callers must independently
//! authenticate the root file map and the exact lock text. This API checks
//! each non-root archive against the lock and derives every selected file
//! from that same archive. It never reads the host filesystem.
//!
//! Across labels this accepts at most 64 MiB of NAR data, 100,000 entries
//! and 8 MiB of indexed paths. The root and all selected directories share
//! the file and text limits of [crate::plan_locked_package_bundle].

use crate::locked_inputs::{self, FlakeInput, Prepared};
use crate::{Error, PackagePlan, Result, eval, plan};
use mise_pkg_store::source::{Entry, VerifiedSource};
use std::collections::BTreeMap;

type Files = BTreeMap<String, String>;

/// Check all declarations and archive bindings without evaluating outputs.
/// The caller must independently authenticate the exact lock text and root map.
pub fn check_declarations(
    root: &Files,
    lock: &str,
    archives: &BTreeMap<String, &VerifiedSource<'_>>,
) -> Result<()> {
    with_graph(root, lock, archives, |_| Ok(()))
}

/// Plan a package using one verified directory archive per non-root label.
/// The caller must independently authenticate the exact lock text and root map.
/// Only this archive-based API supplies `narHash` on non-root inputs, including
/// source-only nodes. The hash covers the full NAR before selecting `dir`.
/// The metadata of the root and all other source fields remain unsupported.
/// As with [crate::plan_locked_package_graph], plans confer no execution authority.
pub fn plan_package(
    root: &Files,
    lock: &str,
    archives: &BTreeMap<String, &VerifiedSource<'_>>,
    system: &str,
    package: &str,
) -> Result<PackagePlan> {
    with_graph(root, lock, archives, |sources| {
        plan::recipe(eval::graph_package(sources, system, package)?, system)
    })
}

fn with_graph<T>(
    root: &Files,
    lock: &str,
    archives: &BTreeMap<String, &VerifiedSource<'_>>,
    run: impl FnOnce(&Prepared<'_>) -> Result<T>,
) -> Result<T> {
    let invalid = |err| Error::Inputs(Box::new(err));
    let graph = locked_inputs::resolve(lock).map_err(invalid)?;
    if archives.len() != graph.nodes.len() - 1 {
        return Err(invalid(locked_inputs::Error::SourceSet));
    }
    let mut budget = Budget {
        files: crate::bundle::MAX_FILES
            .checked_sub(root.len())
            .ok_or(Error::Limit)?,
        bytes: crate::parse::MAX_SOURCE,
        entries: 100_000,
        paths: 8 << 20,
    };
    for text in root.values() {
        budget.bytes = budget.bytes.checked_sub(text.len()).ok_or(Error::Limit)?;
    }
    let mut remaining = 64usize << 20;
    let mut inputs = BTreeMap::new();
    for (label, node) in &graph.nodes {
        let Some(pin) = &node.source else { continue };
        let archive = archives
            .get(label)
            .ok_or_else(|| invalid(locked_inputs::Error::SourceSet))?;
        if archive.nar_hash() != pin.nar_hash {
            return Err(invalid(locked_inputs::Error::InvalidSource(label.clone())));
        }
        remaining = remaining
            .checked_sub(archive.nar_size())
            .ok_or(Error::Limit)?;
        let files = budget
            .collect(archive, pin.dir.as_deref().unwrap_or_default())
            .map_err(|reason| {
                invalid(locked_inputs::at_node(
                    label,
                    locked_inputs::Error::Flake(Error::Unsupported(reason)),
                ))
            })?;
        inputs.insert(label.clone(), FlakeInput { source: pin, files });
    }
    let mut sources = Prepared::new(root, lock, &inputs).map_err(invalid)?;
    for (label, archive) in archives {
        sources
            .nar_hashes
            .insert(sources.trees[label], archive.nar_hash().to_owned());
    }
    run(&sources)
}

// Share the evaluator's limits across the root and all selected trees.
// Charge each file before copying its path or contents.
struct Budget {
    entries: usize,
    paths: usize,
    files: usize,
    bytes: usize,
}

impl Budget {
    fn collect(
        &mut self,
        source: &VerifiedSource<'_>,
        dir: &str,
    ) -> std::result::Result<Files, &'static str> {
        let mut files = BTreeMap::new();
        // Include the separator so selecting sub/ cannot admit submarine/.
        let mut prefix = dir.to_owned();
        if !prefix.is_empty() {
            prefix.push('/');
        }
        let mut found = false;
        for (path, entry) in source.entries() {
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or("source indexes exceed limits")?;
            self.paths = self
                .paths
                .checked_sub(path.len())
                .ok_or("source indexes exceed limits")?;
            if path == dir.as_bytes() && matches!(entry, Entry::Directory) {
                found = true;
            }
            let Some(relative) = path.strip_prefix(prefix.as_bytes()) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let path = std::str::from_utf8(relative).map_err(|_| "invalid source path")?;
            // The canonical NAR decoder already rejects empty, dot and parent components.
            if path.len() > crate::bundle::MAX_PATH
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
        if !found {
            return Err("missing source directory");
        }
        Ok(files)
    }
}
