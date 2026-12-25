//! A v7 flake lock as a graph of nodes, independent of node labels.
//! Labels are assigned again on every write, so copied subtrees and
//! re-resolved inputs get stable, upstream-compatible names.

use super::downloaded::input_name;
use super::reference::Attrs;
use crate::BuildError;
use serde_json::{Map, Value};
use std::borrow::Borrow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;

pub(super) const ROOT: usize = 0;
const MAX_NODES: usize = 10_000;
// For all input paths that are kept at one time.
const MAX_PATH_BYTES: usize = 64 << 20;
// Follows edges taken while resolving one path. More means a cycle.
const MAX_FOLLOWS_HOPS: usize = 256;

/// For a [PathBudget] that the paths in a lock used up.
pub(super) fn too_deep() -> BuildError {
    invalid("its inputs are nested too deeply")
}

/// Makes every input path that is kept, and counts it first. Inputs below each
/// other repeat the names above them, so the paths can be far longer than the files
/// that name them. More than [MAX_PATH_BYTES] together is refused, which is more than
/// any real flake or lock has.
pub(super) struct PathBudget(Cell<usize>);

impl PathBudget {
    pub(super) fn new() -> Self {
        Self(Cell::new(MAX_PATH_BYTES))
    }

    /// Count a text that quotes a path.
    pub(super) fn count(&self, text: &str) -> Result<(), BuildError> {
        self.take(text.len())
    }

    /// The error if this budget is used up, for a caller that goes on after others.
    pub(super) fn check(&self) -> Result<(), BuildError> {
        match self.0.get() {
            0 => Err(super::declare::too_long()),
            _ => Ok(()),
        }
    }

    // Once this fails, it always does.
    fn take(&self, bytes: usize) -> Result<(), BuildError> {
        let left = self.0.get().checked_sub(bytes);
        self.0.set(left.unwrap_or(0));
        left.map(drop).ok_or_else(super::declare::too_long)
    }

    fn take_names(&self, above: &[String], below: &[String]) -> Result<(), BuildError> {
        let names = above.iter().chain(below);
        self.take(names.map(|name| name.len() + size_of::<String>()).sum())
    }

    /// The path of `below` from where `above` starts.
    pub(super) fn join(
        &self,
        above: &[String],
        below: &[String],
    ) -> Result<Vec<String>, BuildError> {
        self.take_names(above, below)?;
        Ok([above, below].concat())
    }

    /// [Self::join] for a path that many can share.
    pub(super) fn keep(&self, above: &[String], below: &[String]) -> Result<KeptPath, BuildError> {
        self.take_names(above, below)?;
        Ok(KeptPath(above.iter().chain(below).cloned().collect()))
    }

    /// The names in `path`, which has a slash between them.
    pub(super) fn split(&self, path: &str) -> Result<Vec<String>, BuildError> {
        let names = path.bytes().filter(|&byte| byte == b'/').count() + 1;
        self.take(path.len() + names * size_of::<String>())?;
        Ok(path.split('/').map(str::to_owned).collect())
    }

    /// A message about a path, which has it as text.
    pub(super) fn message(&self, text: &str) -> Result<Rc<str>, BuildError> {
        self.take(text.len())?;
        Ok(text.into())
    }
}

/// An input path from the root that only [PathBudget::keep] makes. Clones share it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct KeptPath(Rc<[String]>);

impl Deref for KeptPath {
    type Target = [String];

    fn deref(&self) -> &[String] {
        &self.0
    }
}

impl Borrow<[String]> for KeptPath {
    fn borrow(&self) -> &[String] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Edge {
    Node(usize),
    /// An input path from the lock's root.
    Follows(Vec<String>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Node {
    pub locked: Attrs,
    pub original: Attrs,
    pub flake: bool,
    pub inputs: BTreeMap<String, Edge>,
    /// Other node attributes, kept as they are.
    pub extra: Attrs,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Graph {
    pub nodes: Vec<Node>,
}

fn invalid(reason: impl std::fmt::Display) -> BuildError {
    BuildError::Invalid(format!("flake.lock: {reason}"))
}

impl Graph {
    /// A lock with only a root and no inputs.
    pub(super) fn empty() -> Self {
        Self {
            nodes: vec![Node {
                flake: true,
                ..Node::default()
            }],
        }
    }

    pub(super) fn add(&mut self, node: Node) -> Result<usize, BuildError> {
        if self.nodes.len() >= MAX_NODES {
            return Err(invalid(format!("more than {MAX_NODES} nodes")));
        }
        self.nodes.push(node);
        Ok(self.nodes.len() - 1)
    }

    /// Parse a version 5, 6 or 7 lock.
    pub(super) fn parse(text: &str) -> Result<Self, BuildError> {
        if text.len() > super::MAX_FLAKE_LOCK {
            return Err(invalid("lock file exceeds 4 MiB"));
        }
        let value: Value = serde_json::from_str(text).map_err(invalid)?;
        let version = value["version"].as_u64();
        if !matches!(version, Some(5..=7)) {
            return Err(BuildError::Unsupported(match &value["version"] {
                Value::Null => "flake.lock has no version".to_owned(),
                version => {
                    format!("flake.lock has version {version}, but jdix reads versions 5 to 7")
                }
            }));
        }
        let root = value["root"]
            .as_str()
            .ok_or_else(|| invalid("missing root"))?;
        let nodes = value["nodes"]
            .as_object()
            .ok_or_else(|| invalid("missing nodes"))?;
        if nodes.len() > MAX_NODES {
            return Err(invalid(format!("more than {MAX_NODES} nodes")));
        }
        if !nodes.contains_key(root) {
            return Err(invalid(format!("missing root node '{root}'")));
        }
        let at = |label: &str, reason: String| {
            invalid(format!("{}: {reason}", input_name(&value, label)))
        };
        let mut ids = HashMap::new();
        ids.insert(root, ROOT);
        for label in nodes.keys() {
            if label != root {
                ids.insert(label.as_str(), ids.len());
            }
        }
        let mut graph = Graph {
            nodes: vec![Node::default(); ids.len()],
        };
        for (label, node) in nodes {
            let object = node
                .as_object()
                .ok_or_else(|| at(label, "not an object".into()))?;
            let mut parsed = Node {
                flake: true,
                ..Node::default()
            };
            for (key, value) in object {
                match key.as_str() {
                    "inputs" => {
                        let inputs = value
                            .as_object()
                            .ok_or_else(|| at(label, "bad inputs".into()))?;
                        for (name, edge) in inputs {
                            let edge = match edge {
                                Value::String(target) => {
                                    Edge::Node(*ids.get(target.as_str()).ok_or_else(|| {
                                        at(
                                            label,
                                            format!("'{name}' refers to a missing node '{target}'"),
                                        )
                                    })?)
                                }
                                Value::Array(path) => Edge::Follows(
                                    path.iter()
                                        .map(|part| part.as_str().map(str::to_owned))
                                        .collect::<Option<_>>()
                                        .ok_or_else(|| {
                                            at(label, format!("bad follows path of '{name}'"))
                                        })?,
                                ),
                                _ => {
                                    return Err(at(label, format!("bad value of '{name}'")));
                                }
                            };
                            parsed.inputs.insert(name.clone(), edge);
                        }
                    }
                    "locked" | "original" => {
                        let attrs = value
                            .as_object()
                            .ok_or_else(|| at(label, format!("bad '{key}'")))?
                            .clone();
                        if key == "locked" {
                            parsed.locked = attrs;
                        } else {
                            parsed.original = attrs;
                        }
                    }
                    "flake" => {
                        parsed.flake = value
                            .as_bool()
                            .ok_or_else(|| at(label, "bad 'flake'".into()))?;
                    }
                    _ => {
                        parsed.extra.insert(key.clone(), value.clone());
                    }
                }
            }
            let id = ids[label.as_str()];
            if id != ROOT && (parsed.locked.is_empty() || parsed.original.is_empty()) {
                return Err(at(label, "not locked".into()));
            }
            graph.nodes[id] = parsed;
        }
        Ok(graph)
    }

    /// Serialize as Nix 2.36 writes `flake.lock`: version 7, nodes
    /// reachable from the root, keys sorted, two-space indentation and a
    /// trailing newline. Each node is labeled with the name of the first
    /// input that reaches it in a depth-first walk over sorted input names,
    /// with `_2`, `_3`, … appended on a collision.
    pub(super) fn serialize(&self) -> String {
        let labels = self.labels();
        let mut nodes = Map::new();
        for (id, label) in labels.iter().enumerate() {
            let Some(label) = label else { continue };
            let node = &self.nodes[id];
            let mut object = node.extra.clone();
            if !node.inputs.is_empty() {
                let inputs = node
                    .inputs
                    .iter()
                    .map(|(name, edge)| {
                        let value = match edge {
                            Edge::Node(child) => {
                                Value::String(labels[*child].clone().unwrap_or_default())
                            }
                            Edge::Follows(path) => {
                                Value::Array(path.iter().cloned().map(Value::String).collect())
                            }
                        };
                        (name.clone(), value)
                    })
                    .collect();
                object.insert("inputs".into(), Value::Object(inputs));
            }
            if id != ROOT {
                object.insert("locked".into(), Value::Object(node.locked.clone()));
                object.insert("original".into(), Value::Object(node.original.clone()));
                if !node.flake {
                    object.insert("flake".into(), Value::Bool(false));
                }
            }
            nodes.insert(label.clone(), Value::Object(object));
        }
        let mut lock = Map::new();
        lock.insert("nodes".into(), Value::Object(nodes));
        lock.insert("root".into(), "root".into());
        lock.insert("version".into(), 7.into());
        let mut lock = Value::Object(lock);
        // A program that enables serde_json's `preserve_order` would keep the order
        // of insertion.
        lock.sort_all_objects();
        let mut text = serde_json::to_string_pretty(&lock).expect("JSON values always serialize");
        text.push('\n');
        text
    }

    // Depth-first and pre-order: a node is labeled when first reached,
    // before its own inputs. Iterative, so deep locks cannot overflow.
    fn labels(&self) -> Vec<Option<String>> {
        let mut labels: Vec<Option<String>> = vec![None; self.nodes.len()];
        let mut used = HashSet::new();
        labels[ROOT] = Some("root".to_owned());
        used.insert("root".to_owned());
        let mut stack = vec![self.nodes[ROOT].inputs.iter()];
        while let Some(inputs) = stack.last_mut() {
            let Some((name, edge)) = inputs.next() else {
                stack.pop();
                continue;
            };
            let Edge::Node(child) = edge else { continue };
            if labels[*child].is_some() {
                continue;
            }
            let mut label = name.clone();
            let mut n = 2;
            while used.contains(&label) {
                label = format!("{name}_{n}");
                n += 1;
            }
            used.insert(label.clone());
            labels[*child] = Some(label);
            stack.push(self.nodes[*child].inputs.iter());
        }
        labels
    }

    /// Every input path reachable from the root and its edge, visiting each
    /// node's inputs once, through the first path that reaches it. See
    /// [PathBudget].
    pub(super) fn flatten(&self) -> Result<BTreeMap<Vec<String>, Flat<'_>>, BuildError> {
        let budget = PathBudget::new();
        let mut out = BTreeMap::new();
        let mut seen = HashSet::from([ROOT]);
        let mut prefix: Vec<String> = Vec::new();
        let mut stack = vec![self.nodes[ROOT].inputs.iter()];
        while let Some(inputs) = stack.last_mut() {
            let Some((name, edge)) = inputs.next() else {
                stack.pop();
                prefix.pop();
                continue;
            };
            let path = budget
                .join(&prefix, std::slice::from_ref(name))
                .map_err(|_| too_deep())?;
            match edge {
                Edge::Node(child) => {
                    out.insert(path, Flat::Locked(&self.nodes[*child].locked));
                    if seen.insert(*child) {
                        prefix.push(name.clone());
                        stack.push(self.nodes[*child].inputs.iter());
                    }
                }
                Edge::Follows(target) => {
                    out.insert(path, Flat::Follows(target));
                }
            }
        }
        Ok(out)
    }

    /// The node an input path from the root reaches, following `follows`
    /// edges. `None` when a name is missing or the edges loop.
    pub(super) fn find(&self, path: &[String]) -> Option<usize> {
        let mut hops = MAX_FOLLOWS_HOPS;
        self.walk(path, &mut hops)
    }

    fn walk(&self, path: &[String], hops: &mut usize) -> Option<usize> {
        let mut id = ROOT;
        for name in path {
            id = match self.nodes[id].inputs.get(name)? {
                Edge::Node(child) => *child,
                Edge::Follows(target) => {
                    *hops = hops.checked_sub(1)?;
                    self.walk(target, hops)?
                }
            };
        }
        Some(id)
    }

    /// Whether `path` names an input, through any of the paths that reach
    /// a shared node.
    pub(super) fn has_input(&self, path: &[String]) -> bool {
        let Some((name, parent)) = path.split_last() else {
            return false;
        };
        self.find(parent)
            .is_some_and(|id| self.nodes[id].inputs.contains_key(name))
    }

    /// Check that every `follows` edge leads to an input, without a cycle,
    /// as a reader of the lock requires. An empty path names the root.
    pub(super) fn check_follows(&self) -> Result<(), BuildError> {
        for (path, flat) in self.flatten()? {
            if let Flat::Follows(target) = flat
                && self.find(target).is_none()
            {
                return Err(BuildError::Invalid(format!(
                    "input '{}' follows '{}', which is not an input or is a cycle",
                    path.join("/"),
                    target.join("/")
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Flat<'a> {
    Locked(&'a Attrs),
    Follows(&'a [String]),
}
