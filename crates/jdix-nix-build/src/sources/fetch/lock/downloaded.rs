//! Which entries of a lock that came with a downloaded flake can stay. Only the
//! user decides which local files become flake inputs, so an entry with a local
//! path cannot.

use super::graph::Node;
use super::names_local_path;
use super::reference::{self, Attrs};
use crate::BuildError;
use crate::sources::fetch::notice::printable_text;
use crate::sources::fetch::{locked_error, node_and_reason};
use jdix_nix_eval::locked_inputs::{Error, FetchPin, Location, fetch_pins};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The reference with a local path in an entry of such a lock, if it has one. A
/// relative path has none, nor has a store path that [is_store_source] accepts.
pub(super) fn local_path(node: &Node) -> Option<&Attrs> {
    let attrs = [&node.original, &node.locked]
        .into_iter()
        .find(|attrs| names_local_path(attrs))?;
    (!is_store_source(node)).then_some(attrs)
}

// Whether an entry is nixpkgs as a store path that its hash alone determines.
// It names contents and no place: evaluation takes them from the source cache or
// a signed binary cache and never opens the path. The evaluator decides which
// entries it reads that way.
fn is_store_source(node: &Node) -> bool {
    if !node.extra.is_empty() {
        return false;
    }
    pins(&node.original, &node.locked, node.flake)
        .is_ok_and(|pins| matches!(pins["source"].location, Location::CachedPath))
}

/// Where evaluation fetches the source of a locked entry, or why it refuses that.
pub(super) fn fetch_pin(label: &str, locked: &Attrs) -> Result<FetchPin, BuildError> {
    // The type of the original only matters for a file.
    let mut pins = pins(locked, locked, true).map_err(|err| {
        // That lock has only this input, so an error without a label is about it too.
        let (_, reason) = node_and_reason(&err);
        locked_error(format!("flake.lock: input '{label}': {reason}"), err)
    })?;
    pins.remove("source")
        .ok_or_else(|| BuildError::Invalid(format!("input '{label}' has no source to fetch")))
}

fn pins(
    original: &Attrs,
    locked: &Attrs,
    flake: bool,
) -> Result<BTreeMap<String, FetchPin>, Error> {
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "source": "source" } },
        "source": { "original": original, "locked": locked, "flake": flake },
    }});
    fetch_pins(&lock.to_string())
}

/// Refuse the lock of a downloaded flake if any entry has a local path, whether
/// or not an input leads to it. A lock that is not valid is left to its reader.
pub(crate) fn check_lock(lock: &str) -> Result<(), BuildError> {
    let Ok(lock) = serde_json::from_str::<Value>(lock) else {
        return Ok(());
    };
    let Some(nodes) = lock["nodes"].as_object() else {
        return Ok(());
    };
    let attrs = |node: &Value, key: &str| node[key].as_object().cloned().unwrap_or_default();
    let mut paths = None;
    for (label, node) in nodes {
        let entry = Node {
            original: attrs(node, "original"),
            locked: attrs(node, "locked"),
            flake: node["flake"].as_bool().unwrap_or(true),
            inputs: BTreeMap::new(),
            extra: node
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| {
                    !matches!(key.as_str(), "original" | "locked" | "flake" | "inputs")
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        };
        if let Some(attrs) = local_path(&entry) {
            let paths = paths.get_or_insert_with(|| input_paths(&lock));
            let path = paths.remove(label.as_str());
            return Err(refuse(&path.unwrap_or_else(|| vec![label.clone()]), attrs));
        }
    }
    Ok(())
}

/// How a message names the node `label` of a lock: by its input path, which the user
/// can find in a flake.nix, and by the label if that is another name.
pub(in crate::sources::fetch) fn input_name(lock: &Value, label: &str) -> String {
    let shown = printable_text(label);
    match input_paths(lock).remove(label) {
        Some(path) if path.is_empty() => format!("root node '{shown}'"),
        Some(path) if path == [label] => format!("input '{shown}'"),
        Some(path) => format!(
            "input '{}' (node '{shown}')",
            printable_text(&path.join("/"))
        ),
        None => format!("node '{shown}'"),
    }
}

// A shortest input path to each node of a lock.
fn input_paths(lock: &Value) -> BTreeMap<&str, Vec<String>> {
    let mut paths = BTreeMap::new();
    let Some(root) = lock["root"].as_str() else {
        return paths;
    };
    let mut seen = BTreeSet::from([root]);
    let mut queue = VecDeque::from([(root, Vec::new())]);
    while let Some((label, path)) = queue.pop_front() {
        for (name, target) in lock["nodes"][label]["inputs"]
            .as_object()
            .into_iter()
            .flatten()
            .collect::<BTreeMap<_, _>>()
        {
            if let Some(target) = target.as_str()
                && seen.insert(target)
            {
                let path = [path.as_slice(), std::slice::from_ref(name)].concat();
                queue.push_back((target, path));
            }
        }
        paths.insert(label, path);
    }
    paths
}

/// The error for an entry of the lock that the downloaded root came with.
pub(super) fn refuse(path: &[String], attrs: &Attrs) -> BuildError {
    let input = path.join("/");
    BuildError::Invalid(format!(
        "input '{input}': the local path '{}' comes from the flake.lock of the downloaded flake \
         itself, and only your own flakes can name local paths; to use it anyway, pass \
         --override-input {input} REFERENCE or open the flake from a local checkout",
        reference::to_url(attrs)
    ))
}
