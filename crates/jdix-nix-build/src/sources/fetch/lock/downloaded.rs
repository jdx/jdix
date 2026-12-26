//! Which entries of a lock that came with a downloaded flake can stay. Only the
//! user decides which local files become flake inputs, so an entry with a local
//! path cannot.

use super::graph::Node;
use super::reference::{self, Attrs};
use super::{MAX_INPUT_DEPTH, names_local_path};
use crate::BuildError;
use crate::sources::fetch::{locked_error, node_and_reason};
use jdix_nix_eval::locked_inputs::{Error, FetchPin, Location, fetch_pins};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque, btree_map};

// A longer path than this, in bytes, is shortened for a message, and each of its names
// to so many characters.
const MAX_SHOWN: usize = 300;
const MAX_SHOWN_NAME: usize = 60;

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
            let path = input_path(&lock, label).unwrap_or_else(|| vec![label]);
            return Err(refuse(&path, attrs));
        }
    }
    Ok(())
}

/// How a message names the node `label` of a lock: by its input path, which the user
/// can find in a flake.nix, and by the label if that is another name.
pub(in crate::sources::fetch) fn input_name(lock: &Value, label: &str) -> String {
    let shown = short(&[label]);
    match input_path(lock, label) {
        Some(path) if path.is_empty() => format!("root node '{shown}'"),
        Some(path) if path == [label] => format!("input '{shown}'"),
        Some(path) => format!("input '{}' (node '{shown}')", short(&path)),
        None => format!("node '{shown}'"),
    }
}

// An input path for a message. A long one keeps its ends, and as much of each name as
// is of use.
fn short(path: &[&str]) -> String {
    let len: usize = path.iter().map(|name| name.len() + 1).sum();
    if path.len() <= MAX_INPUT_DEPTH && len <= MAX_SHOWN {
        return path.join("/");
    }
    let name = |name: &&str| match name.char_indices().nth(MAX_SHOWN_NAME) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => (*name).to_owned(),
    };
    let names = |part: &[&str]| part.iter().map(name).collect::<Vec<_>>();
    if path.len() <= 4 {
        return names(path).join("/");
    }
    let mut shown = names(&path[..2]);
    shown.push("…".to_owned());
    shown.extend(names(&path[path.len() - 2..]));
    shown.join("/")
}

// A shortest input path to the node `label` of a lock, if one leads to it. The lock can
// have thousands of nodes below each other, so this keeps only how it got to each of
// them, not every path.
fn input_path<'a>(lock: &'a Value, label: &str) -> Option<Vec<&'a str>> {
    let root = lock["root"].as_str()?;
    if root == label {
        return Some(Vec::new());
    }
    let mut from: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    let mut queue = VecDeque::from([root]);
    'search: while let Some(node) = queue.pop_front() {
        for (name, target) in lock["nodes"][node]["inputs"]
            .as_object()
            .into_iter()
            .flatten()
            .collect::<BTreeMap<_, _>>()
        {
            let Some(target) = target.as_str().filter(|target| *target != root) else {
                continue;
            };
            if let btree_map::Entry::Vacant(entry) = from.entry(target) {
                entry.insert((node, name));
                if target == label {
                    break 'search;
                }
                queue.push_back(target);
            }
        }
    }
    let mut path = Vec::new();
    let mut node = label;
    while node != root {
        let (above, name) = *from.get(node)?;
        path.push(name);
        node = above;
    }
    path.reverse();
    Some(path)
}

/// The error for an entry of the lock that the downloaded root came with.
pub(super) fn refuse(path: &[&str], attrs: &Attrs) -> BuildError {
    let input = short(path);
    // Only a whole path can be an argument.
    let argument = if path.join("/") == input {
        &input
    } else {
        "INPUT"
    };
    BuildError::Invalid(format!(
        "input '{input}': the local path '{}' comes from the flake.lock of the downloaded flake \
         itself, and only your own flakes can name local paths; to use it anyway, pass \
         --override-input {argument} REFERENCE or open the flake from a local checkout",
        reference::shown_url(attrs)
    ))
}
