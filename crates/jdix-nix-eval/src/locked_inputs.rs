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
mod download;
mod fetch;
mod file;
mod forge;
mod git;
mod mismatch;
mod release;
mod replaced;
mod source;
mod trees;
mod wire;

/// The most nodes of a `flake.lock` that jdix evaluates, with the root.
pub const MAX_NODES: usize = 512;

/// The most inputs of all nodes together, also those that follow another one.
pub const MAX_INPUTS: usize = 4096;

/// The largest `flake.lock` that jdix evaluates, in bytes.
pub const MAX_LOCK_BYTES: usize = 256 * 1024;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[cfg(feature = "verified-sources")]
pub(crate) use declarations::{Replaced, output_argument_names, requests_submodules};
pub use declarations::{ignored_setting, reconcile};
pub use download::{canonical_download_url, names_archive, same_download_url, same_typed_url};
#[cfg(feature = "verified-sources")]
pub use fetch::{AvailablePins, fetch_available_pins, fetch_available_pins_with};
pub use fetch::{FetchPin, Location, fetch_pins};
#[cfg(feature = "verified-sources")]
pub(crate) use fetch::{KeptHash, KeptSource, kept_hashes};
pub use forge::{ForeignHost, forge_host, forge_path};
pub use mismatch::{InputMismatch, InputSource};
pub use release::nixos_release_path;
pub use replaced::{
    ReplacedInput, SeparateInput, SeparateInputs, replaced_input_warnings, replaced_inputs,
    separate_input_warning,
};
#[cfg(feature = "verified-sources")]
pub(crate) use source::sha256_sri as valid_nar_hash;
pub use source::{Forge, Source, flake_directory};
pub(crate) use trees::Prepared;
#[cfg(feature = "verified-sources")]
pub use trees::withheld;
pub use trees::{FlakeInput, reconcile_all, reconcile_all_with, reconcile_all_with_overrides};
#[cfg(feature = "verified-sources")]
pub(crate) use trees::{RootTree, Spelling, check_archives};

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
    /// The root and every [relative](Self::relative) input have no separate
    /// pin. All other nodes have a source.
    pub source: Option<Source>,
    /// Set for an input inside the source tree of the flake declaring it.
    pub relative: Option<RelativePath>,
    /// False for source-only inputs, which cannot have their own inputs.
    pub flake: bool,
}

impl Node {
    /// Construct a lock node with no inputs, source or relative path.
    #[must_use]
    pub fn new(flake: bool) -> Self {
        Self {
            inputs: BTreeMap::new(),
            source: None,
            relative: None,
            flake,
        }
    }

    /// Set [Self::inputs].
    #[must_use]
    pub fn with_inputs(mut self, inputs: BTreeMap<String, String>) -> Self {
        self.inputs = inputs;
        self
    }

    /// Set [Self::source].
    #[must_use]
    pub fn with_source(mut self, source: Option<Source>) -> Self {
        self.source = source;
        self
    }

    /// Set [Self::relative].
    #[must_use]
    pub fn with_relative(mut self, relative: Option<RelativePath>) -> Self {
        self.relative = relative;
        self
    }

    /// Set [Self::flake].
    #[must_use]
    pub fn with_flake(mut self, flake: bool) -> Self {
        self.flake = flake;
        self
    }
}

/// A `path:./sub` input. It shares the NAR of the flake that declared it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelativePath {
    /// Label of the declaring flake, whose directory the path starts at.
    pub parent: String,
    /// The literal path from the lock. It can contain `.` and `..`, so it
    /// may still leave the source tree.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    InvalidLock,
    Flake(crate::Error),
    DeclarationMismatch(String),
    /// As [Self::DeclarationMismatch], where the sources of all flakes are
    /// known, with what the two files say.
    InputMismatch(Box<InputMismatch>),
    /// The root flake sets `inputs.self.submodules = true`, but its source
    /// was supplied without the files of its Git submodules.
    MissingSubmodules,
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
    /// An input is locked to another source than its flake declares, as after an override,
    /// and the caller does not accept that. See [replaced_inputs].
    ReplacedInput(Box<ReplacedInput>),
    /// An input below one from `--override-input` whose `outPath` Nix spells
    /// in more than one way, such as with `dir=/sub` or a relative path.
    UnsettledDirectory(String),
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

impl Error {
    /// Whether a flake uses an input that its lock does not have, by its
    /// `inputs` or only by the arguments of `outputs`. That is the error for a
    /// flake that has inputs and no lock.
    pub fn is_undeclared(&self) -> bool {
        matches!(self, Self::AtNode { error, .. } if matches!(
            **error,
            Self::DeclarationMismatch(_)
                | Self::InputMismatch(_)
                | Self::Flake(crate::Error::Unsupported("implicit flake inputs"))
        ))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flake(error) => write!(f, "checking flake declarations: {error}"),
            Self::DeclarationMismatch(name) => {
                write!(f, "input {name:?} does not match its lock declaration")
            }
            Self::InputMismatch(mismatch) => mismatch.fmt(f),
            Self::ReplacedInput(replaced) => write!(
                f,
                "{replaced}, which is not accepted here; an update of that input locks what is declared"
            ),
            Self::MissingSubmodules => f.write_str(
                "the flake sets inputs.self.submodules = true, but its source has no submodule files",
            ),
            Self::SourceSet => f.write_str("expected one source per non-root lock node"),
            Self::AtNode { node, error } => write!(f, "flake node {node:?}: {error}"),
            Self::SharedNode(id) => write!(f, "multiple direct inputs share node {id:?}"),
            Self::InvalidLock => f.write_str("invalid flake lock structure"),
            Self::UnsettledDirectory(id) => write!(
                f,
                "unsupported directory on node {id:?}: below an overridden input, Nix does not always spell it as the lock does"
            ),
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
            Self::Limit => write!(
                f,
                "flake lock exceeds a limit: {MAX_NODES} nodes, {MAX_INPUTS} inputs, \
                 {} KiB, 256 bytes for a name and 64 names for a path",
                MAX_LOCK_BYTES / 1024
            ),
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
/// A `path` node with a relative path and a `parent` names a directory or
/// file in the source tree of the flake at that input path. This checks
/// syntax only. The complete NAR containing the declaring flake is required
/// to bind the input. Paths may use ASCII letters, digits and `+-._/`.
/// A `follows` path must lead to an input without passing through itself.
/// The flakes it connects may refer to each other or to themselves, as each
/// is one lazy value. A cycle of direct inputs is rejected.
///
/// ```
/// use jdix_nix_eval::locked_inputs::resolve;
/// let graph = resolve(r#"{"version":7,"root":"top","nodes":{"top":{}}}"#).unwrap();
/// assert!(graph.nodes[&graph.root].inputs.is_empty());
/// ```
pub fn resolve(lock: &str) -> Result<Graph, Error> {
    resolve_lock(&wire::parse(lock)?)
}

/// Like [resolve], for a lock whose `unavailable` labels have no source.
#[cfg(feature = "verified-sources")]
pub(crate) fn resolve_without(lock: &str, unavailable: &Unavailable) -> Result<Graph, Error> {
    resolve_available(&wire::parse(lock)?, unavailable)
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
            Some(node) if *label != raw.root && node.relative().is_none() => {}
            _ => return Err(Error::SourceSet),
        }
    }
    let mut nodes = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    for (id, node) in &raw.nodes {
        let relative = relative_path(raw, id, node)?;
        let source = if id == &raw.root {
            if node.locked.is_some() || node.original.is_some() || !node.flake {
                return Err(Error::InvalidLock);
            }
            None
        } else if relative.is_some() {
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
                relative,
                flake: node.flake,
            },
        );
    }
    let graph = Graph {
        root: raw.root.clone(),
        nodes,
    };
    graph.check_connected(raw)?;
    graph.check_relative()?;
    Ok(graph)
}

// Nix records the input path of the declaring flake, which it locked itself.
// Follow only direct edges, so an alias cannot select another source tree.
fn relative_path(
    raw: &wire::Lock,
    id: &str,
    node: &wire::Node,
) -> Result<Option<RelativePath>, Error> {
    let (Some(path), Some(parent)) = (node.relative(), &node.parent) else {
        return Ok(None);
    };
    let unsupported = || Error::UnsupportedSource(id.into());
    let mut label = &raw.root;
    for name in parent {
        let Some(wire::Input::Direct(next)) = raw.nodes[label].inputs.get(name) else {
            return Err(unsupported());
        };
        if !raw.nodes.get(next).is_some_and(|node| node.flake) {
            return Err(unsupported());
        }
        label = next;
    }
    Ok(Some(RelativePath {
        parent: label.clone(),
        path: path.into(),
    }))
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
    /// Whether any input shares the NAR of its declaring flake. Such an
    /// input cannot be supplied as an independent source or file map.
    pub fn has_relative_inputs(&self) -> bool {
        self.nodes.values().any(|node| node.relative.is_some())
    }

    // Every chain of declaring flakes must end at the root or a pinned
    // source. An untrusted lock can name an input as its own parent.
    fn check_relative(&self) -> Result<(), Error> {
        let mut settled = BTreeSet::new();
        for start in self.nodes.keys() {
            let mut chain = BTreeSet::new();
            let mut label = start;
            while let Some(relative) = &self.nodes[label].relative {
                if settled.contains(label) {
                    break;
                }
                if !chain.insert(label) {
                    return Err(Error::Cycle);
                }
                label = &relative.parent;
            }
            settled.append(&mut chain);
        }
        Ok(())
    }

    // Only direct edges can form a cycle here. Evaluation binds each label to
    // one lazy value, so flakes may follow each other, as devenv and cachix
    // do, or themselves. Outputs that demand each other fail when they are
    // forced, as in Nix. A follows path crosses direct edges only, so it adds
    // no node that they do not reach.
    fn check_connected(&self, raw: &wire::Lock) -> Result<(), Error> {
        let edges = |id: &str| {
            raw.nodes[id].inputs.values().filter_map(|link| match link {
                wire::Input::Direct(child) => Some(child),
                wire::Input::Follows(_) => None,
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
