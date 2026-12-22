//! Inspect a version 7 [flake lock](https://nix.dev/manual/nix/2.36/command-ref/new-cli/nix3-flake#lock-files)
//! in memory. The graph is bounded and allows a `follows` alias to refer
//! back to a parent flake. It never opens a file,
//! contacts a forge, evaluates a flake or authenticates source bytes.
//!
//! [resolve] inspects only the graph. [reconcile] additionally checks root input
//! declarations. [reconcile_all] checks all supplied flake trees. Callers must
//! independently authenticate the lock and root and verify each source tree.
//! [crate::plan_locked_package_graph] accepts file maps for non-root nodes.
//! [fetch_pins] lists download locations without contacting them.
//! With `verified-sources`, the `verified` module accepts full archive indexes.

mod archives;
#[cfg(feature = "verified-sources")]
mod cached_path;
mod declarations;
mod fetch;
mod file;
mod git;
mod release;
mod source;
mod trees;
mod wire;

pub(crate) const MAX_NODES: usize = 512;

use std::collections::BTreeMap;
use std::fmt;

pub use declarations::reconcile;
#[cfg(feature = "verified-sources")]
pub(crate) use declarations::requests_submodules;
#[cfg(feature = "verified-sources")]
pub use fetch::{AvailablePins, fetch_available_pins};
pub use fetch::{FetchPin, Location, fetch_pins};
pub use release::nixos_release_path;
#[cfg(feature = "verified-sources")]
pub(crate) use source::sha256_sri as valid_nar_hash;
pub use source::{Forge, Source};
pub(crate) use trees::Prepared;
#[cfg(feature = "verified-sources")]
pub(crate) use trees::check_archives;
#[cfg(feature = "verified-sources")]
pub use trees::withheld;
pub use trees::{FlakeInput, reconcile_all, reconcile_all_with_overrides};

/// Labels are local to this lock. Two edges to one label share a single node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graph {
    pub root: String,
    pub nodes: BTreeMap<String, Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Input name to node label, with all root-relative follows resolved.
    pub inputs: BTreeMap<String, String>,
    /// The root and its optional in-snapshot ancestor share the caller's
    /// root NAR and have no separate pin. All other nodes have a source.
    pub source: Option<Source>,
    /// False for source-only inputs, which cannot have their own inputs.
    pub flake: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    InvalidLock,
    Flake(crate::Error),
    DeclarationMismatch(String),
    SharedNode(String),
    SourceSet,
    AtNode {
        node: String,
        error: Box<Error>,
    },
    UnsupportedVersion(u64),
    MissingNode(String),
    MissingInput {
        node: String,
        input: String,
    },
    Unlocked(String),
    UnsupportedSource(String),
    /// A locked option or URL that would change the fetched tree in a way
    /// this crate cannot reproduce, such as git `submodules = true`.
    UnsupportedFeature {
        node: String,
        feature: &'static str,
    },
    /// A node type that cannot be fetched, such as `path` or `mercurial`.
    UnsupportedType(String),
    InvalidSource(String),
    Cycle,
    Unreachable,
    Limit,
}

pub(crate) fn at_node(id: &str, error: Error) -> Error {
    Error::AtNode {
        node: id.into(),
        error: Box::new(error),
    }
}

impl Error {
    // The node is well formed but of a kind this crate cannot fetch.
    fn is_unsupported(&self) -> bool {
        match self {
            Self::UnsupportedSource(_)
            | Self::UnsupportedFeature { .. }
            | Self::UnsupportedType(_) => true,
            Self::AtNode { error, .. } => error.is_unsupported(),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flake(error) => write!(f, "checking flake declarations: {error}"),
            Self::DeclarationMismatch(name) => {
                write!(f, "input {name:?} does not match its lock declaration")
            }
            Self::SourceSet => f.write_str("expected one source per non-root lock node"),
            Self::AtNode { node, error } => write!(f, "flake node {node:?}: {error}"),
            Self::SharedNode(id) => write!(f, "multiple direct inputs share node {id:?}"),
            Self::InvalidLock => f.write_str("invalid flake lock structure"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported flake lock version {v}"),
            Self::MissingNode(id) => write!(f, "missing flake lock node {id:?}"),
            Self::MissingInput { node, input } => {
                write!(f, "missing input {input:?} on node {node:?}")
            }
            Self::Unlocked(id) => write!(f, "missing narHash or other source pin on node {id:?}"),
            Self::UnsupportedSource(id) => write!(f, "unsupported locked source on node {id:?}"),
            Self::UnsupportedFeature { node, feature } => {
                write!(f, "unsupported locked source on node {node:?}: {feature}")
            }
            Self::UnsupportedType(kind) => write!(f, "unsupported input type {kind:?}"),
            Self::InvalidSource(id) => write!(f, "invalid locked source on node {id:?}"),
            Self::Cycle => f.write_str("cyclic flake inputs or follows"),
            Self::Unreachable => f.write_str("unreachable flake lock nodes"),
            Self::Limit => f.write_str("flake lock exceeds graph limits"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Flake(error) => Some(error),
            Self::AtNode { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Resolve input names from the declared root of a v7 lock.
///
/// Accepts up to 256 KiB, 512 nodes, 4096 edges, 256 bytes per label or
/// input name and 64 components per follows path. Supports default-host GitHub
/// and GitLab sources and official stable and unstable nixexprs release archives.
/// All require a SHA-256 NAR pin. The archive forms described in [reconcile],
/// non-flake raw GitHub JSON files and verified cache-only nixpkgs paths
/// can also be resolved, even when revision metadata is absent.
/// This includes public GitHub smart HTTPS Git trees without submodules,
/// Git LFS, export filtering or a subdirectory selector.
/// Raw files and cached paths require matching original declarations.
/// No input is fetched and no registry lookup is performed.
/// A direct root input with `parent: []` may point to a single ancestor
/// using only parent components. This checks syntax only. The complete
/// root NAR and selected flake directory are required to bind the input.
/// A resolved `follows` can refer back to the root or a direct ancestor
/// along an unambiguous parent chain. Other cycles are rejected.
///
/// ```
/// use jdix_nix_eval::locked_inputs::resolve;
/// let graph = resolve(r#"{"version":7,"root":"top","nodes":{"top":{}}}"#).unwrap();
/// assert!(graph.nodes[&graph.root].inputs.is_empty());
/// ```
pub fn resolve(lock: &str) -> Result<Graph, Error> {
    resolve_lock(&wire::parse(lock)?)
}

#[cfg(feature = "verified-sources")]
pub(crate) fn in_snapshot(
    lock: &str,
    dir: &str,
    unavailable: &Unavailable,
) -> Result<(Graph, Option<String>), Error> {
    let raw = wire::parse(lock)?;
    let mut alias = None;
    for (label, node) in &raw.nodes {
        if let Some(path) = node.ancestor() {
            // The caller checked dir against the verified archive. Match
            // only its exact path back to the archive root, no host lookup.
            if dir.is_empty() || dir.split('/').count() != path.split('/').count() {
                return Err(Error::UnsupportedSource(label.clone()));
            }
            alias = Some(format!("{dir}/{path}"));
        }
    }
    Ok((resolve_available(&raw, unavailable)?, alias))
}

/// Lock labels without a fetched source, each with the reason.
pub(crate) type Unavailable = BTreeMap<String, String>;

// A node that locks a revision without a narHash, with a stand-in hash that
// lets its other fields be parsed. Nothing can verify such a source, so the
// node is never fetched and the copy must not become a pin.
fn unhashed(node: &wire::Node) -> Option<wire::Node> {
    let locked = node.locked.as_ref()?;
    let rev = locked.get("rev").and_then(|rev| rev.as_str())?;
    if locked.contains_key("narHash") || !source::revision(rev) {
        return None;
    }
    let mut copy = node.clone();
    let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    copy.locked.as_mut()?.insert("narHash".into(), hash.into());
    Some(copy)
}

fn resolve_lock(raw: &wire::Lock) -> Result<Graph, Error> {
    resolve_available(raw, &Unavailable::new())
}

// An unavailable node keeps its pin when the pin is one this crate reads,
// so its parent's declaration is still compared with it. Otherwise it has
// no source.
fn resolve_available(raw: &wire::Lock, unavailable: &Unavailable) -> Result<Graph, Error> {
    for label in unavailable.keys() {
        match raw.nodes.get(label) {
            Some(node) if *label != raw.root && node.ancestor().is_none() => {}
            _ => return Err(Error::SourceSet),
        }
    }
    let mut nodes = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    for (id, node) in &raw.nodes {
        let source = if id == &raw.root {
            if node.locked.is_some() || node.original.is_some() || !node.flake {
                return Err(Error::InvalidLock);
            }
            None
        } else if node.ancestor().is_some() {
            None
        } else if unavailable.contains_key(id) {
            let copy = unhashed(node);
            match Source::parse(id, copy.as_ref().unwrap_or(node)) {
                Err(err) if err.is_unsupported() => None,
                Err(err) => return Err(err),
                // The stand-in hash only lets the source be checked.
                Ok(source) => copy.is_none().then_some(source),
            }
        } else {
            Some(Source::parse(id, node)?)
        };
        let mut inputs = BTreeMap::new();
        for name in node.inputs.keys() {
            let target = resolve_edge(raw, (id, name), &mut resolved)?;
            inputs.insert(name.clone(), target.to_owned());
        }
        nodes.insert(
            id.clone(),
            Node {
                inputs,
                source,
                flake: node.flake,
            },
        );
    }
    let graph = Graph {
        root: raw.root.clone(),
        nodes,
    };
    graph.check_connected(raw)?;
    Ok(graph)
}

type Edge<'a> = (&'a str, &'a str);

// A follows path restarts at the root, including when another path references
// it. Keep suspended iterators on the heap. Each edge and each path component
// is processed once, even for deeply chained or repeatedly shared paths.
fn resolve_edge<'a>(
    lock: &'a wire::Lock,
    mut edge: Edge<'a>,
    resolved: &mut BTreeMap<Edge<'a>, Option<&'a str>>,
) -> Result<&'a str, Error> {
    let mut pending = Vec::new();
    loop {
        let target = match resolved.get(&edge) {
            Some(Some(id)) => *id,
            Some(None) => return Err(Error::Cycle),
            None => {
                let (node, input) = edge;
                let link =
                    lock.nodes[node]
                        .inputs
                        .get(input)
                        .ok_or_else(|| Error::MissingInput {
                            node: node.into(),
                            input: input.into(),
                        })?;
                match link {
                    wire::Input::Direct(id) => {
                        if !lock.nodes.contains_key(id) {
                            return Err(Error::MissingNode(id.clone()));
                        }
                        resolved.insert(edge, Some(id));
                        id.as_str()
                    }
                    wire::Input::Follows(path) => {
                        resolved.insert(edge, None);
                        pending.push((edge, path.iter()));
                        &lock.root
                    }
                }
            }
        };
        loop {
            let Some((owner, mut path)) = pending.pop() else {
                return Ok(target);
            };
            if let Some(next) = path.next() {
                edge = (target, next);
                pending.push((owner, path));
                break;
            }
            resolved.insert(owner, Some(target));
        }
    }
}

impl Graph {
    /// A direct ancestor shares the verified root NAR. Its literal relative
    /// path remains in the lock until the caller selects a snapshot directory.
    pub fn ancestor_label(&self) -> Option<&str> {
        self.nodes.iter().find_map(|(label, node)| {
            (label != &self.root && node.source.is_none()).then_some(label.as_str())
        })
    }

    // Alias loops above are distinct from cycles in the resulting graph.
    fn check_connected(&self, raw: &wire::Lock) -> Result<(), Error> {
        // A nested flake's empty follows is stored as the root-relative
        // path to that flake. Its child can reuse the enclosing lazy value.
        // Only direct inputs establish parentage. Never infer an ancestor
        // through another alias or choose between multiple parents.
        let mut parents = BTreeMap::new();
        for (id, node) in &raw.nodes {
            for link in node.inputs.values() {
                if let wire::Input::Direct(child) = link {
                    parents
                        .entry(child.as_str())
                        .and_modify(|parent| {
                            if *parent != Some(id.as_str()) {
                                *parent = None;
                            }
                        })
                        .or_insert(Some(id.as_str()));
                }
            }
        }
        let ancestor = |parent, target: &str| {
            // Direct cycles have not yet been ruled out.
            std::iter::successors(parent, |current| parents.get(current).copied().flatten())
                .take(self.nodes.len())
                .any(|parent| parent == target)
        };
        let edges = |id: &str| {
            let node = &raw.nodes[id];
            let parent = parents.get(id).copied().flatten();
            self.nodes[id]
                .inputs
                .iter()
                .filter_map(move |(name, target)| {
                    let alias = matches!(&node.inputs[name], wire::Input::Follows(_))
                        && (target == &self.root || ancestor(parent, target));
                    (!alias).then_some(target)
                })
        };
        let mut incoming: BTreeMap<_, usize> = self.nodes.keys().map(|id| (id, 0)).collect();
        for edge in self.nodes.keys().flat_map(|id| edges(id)) {
            *incoming.get_mut(edge).unwrap() += 1;
        }
        let mut pending = Vec::new();
        for (&id, &count) in &incoming {
            if count == 0 {
                if id != &self.root {
                    return Err(Error::Unreachable);
                }
                pending.push(id);
            }
        }
        let mut count = 0;
        while let Some(id) = pending.pop() {
            count += 1;
            for target in edges(id) {
                let n = incoming.get_mut(target).unwrap();
                *n -= 1;
                if *n == 0 {
                    pending.push(target);
                }
            }
        }
        if count != self.nodes.len() {
            return Err(Error::Cycle);
        }
        Ok(())
    }
}
