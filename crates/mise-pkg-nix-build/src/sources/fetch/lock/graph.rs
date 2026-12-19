//! A v7 flake lock as a graph of nodes, independent of node labels.
//! Labels are assigned again on every write, so copied subtrees and
//! re-resolved inputs get stable, upstream-compatible names.

use super::reference::Attrs;
use crate::BuildError;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) const ROOT: usize = 0;
const MAX_LOCK_BYTES: usize = 4 << 20;
const MAX_NODES: usize = 10_000;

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
    BuildError::Invalid(format!("flake lock: {reason}"))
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
        if text.len() > MAX_LOCK_BYTES {
            return Err(invalid("lock file exceeds 4 MiB"));
        }
        let value: Value = serde_json::from_str(text).map_err(invalid)?;
        let version = value["version"].as_u64();
        if !matches!(version, Some(5..=7)) {
            return Err(BuildError::Unsupported(format!(
                "flake lock version {}",
                value["version"]
            )));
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
                .ok_or_else(|| invalid(format!("node '{label}' is not an object")))?;
            let mut parsed = Node {
                flake: true,
                ..Node::default()
            };
            for (key, value) in object {
                match key.as_str() {
                    "inputs" => {
                        let inputs = value
                            .as_object()
                            .ok_or_else(|| invalid(format!("node '{label}': bad inputs")))?;
                        for (name, edge) in inputs {
                            let edge = match edge {
                                Value::String(target) => {
                                    Edge::Node(*ids.get(target.as_str()).ok_or_else(|| {
                                        invalid(format!(
                                            "node '{label}' refers to a missing node '{target}'"
                                        ))
                                    })?)
                                }
                                Value::Array(path) => Edge::Follows(
                                    path.iter()
                                        .map(|part| part.as_str().map(str::to_owned))
                                        .collect::<Option<_>>()
                                        .ok_or_else(|| {
                                            invalid(format!("node '{label}': bad follows path"))
                                        })?,
                                ),
                                _ => return Err(invalid(format!("node '{label}': bad input"))),
                            };
                            parsed.inputs.insert(name.clone(), edge);
                        }
                    }
                    "locked" | "original" => {
                        let attrs = value
                            .as_object()
                            .ok_or_else(|| invalid(format!("node '{label}': bad {key}")))?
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
                            .ok_or_else(|| invalid(format!("node '{label}': bad flake flag")))?;
                    }
                    _ => {
                        parsed.extra.insert(key.clone(), value.clone());
                    }
                }
            }
            let id = ids[label.as_str()];
            if id != ROOT && (parsed.locked.is_empty() || parsed.original.is_empty()) {
                return Err(invalid(format!("node '{label}' is not locked")));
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
        let mut text = serde_json::to_string_pretty(&Value::Object(lock))
            .expect("JSON values always serialize");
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
        let mut stack = vec![(ROOT, 0)];
        while let Some((id, next)) = stack.last_mut() {
            let Some((name, edge)) = self.nodes[*id].inputs.iter().nth(*next) else {
                stack.pop();
                continue;
            };
            *next += 1;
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
            stack.push((*child, 0));
        }
        labels
    }

    /// Every input path reachable from the root and its edge, visiting each
    /// node's inputs once, through the first path that reaches it.
    pub(super) fn flatten(&self) -> BTreeMap<Vec<String>, Flat<'_>> {
        let mut out = BTreeMap::new();
        let mut seen = HashSet::from([ROOT]);
        let mut prefix: Vec<String> = Vec::new();
        let mut stack = vec![(ROOT, 0)];
        while let Some((id, next)) = stack.last_mut() {
            let Some((name, edge)) = self.nodes[*id].inputs.iter().nth(*next) else {
                stack.pop();
                prefix.pop();
                continue;
            };
            *next += 1;
            let mut path = prefix.clone();
            path.push(name.clone());
            match edge {
                Edge::Node(child) => {
                    out.insert(path, Flat::Locked(&self.nodes[*child].locked));
                    if seen.insert(*child) {
                        prefix.push(name.clone());
                        stack.push((*child, 0));
                    }
                }
                Edge::Follows(target) => {
                    out.insert(path, Flat::Follows(target));
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Flat<'a> {
    Locked(&'a Attrs),
    Follows(&'a [String]),
}
