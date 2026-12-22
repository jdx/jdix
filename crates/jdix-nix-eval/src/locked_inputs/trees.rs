use super::declarations::{Declaring, check_inputs, direct_urls};
use super::{Error, Graph, Source, at_node, resolve_lock, wire};
use crate::bundle::{Bundle, ROOT, ROOT_TREE, TreeId};
use std::collections::{BTreeMap, BTreeSet};

/// A caller-authenticated source tree for one non-root lock node.
///
/// The caller must verify the complete NAR against the trusted pin before
/// selecting `source.dir`. Supply regular UTF-8 files relative to that
/// directory, including `flake.nix` for flakes, without following symlinks. The
/// evaluator checks descriptor agreement but cannot authenticate these bytes.
/// The selected directory is a hard boundary. A relative literal that
/// would leave an input tree has no target and fails if evaluated.
/// Checking declarations alone does not force these expressions.
pub struct FlakeInput<'a> {
    pub source: &'a Source,
    pub files: BTreeMap<String, String>,
}

/// Check the declarations of every flake before any outputs are evaluated.
///
/// Supply exactly one [FlakeInput] per non-root node, keyed by its lock
/// label. The root and lock must be independently authenticated. Equal pins
/// with distinct labels need separate entries. For `flake = false`, the
/// tree shares the file and byte limits but has no flake declarations.
/// A `follows` path starts at the declaring flake, including when it
/// overrides a child's supported literal forge URL.
/// The corresponding lock path starts at the graph root.
/// A parent override may also replace a literal HTTPS archive URL with a
/// recognized extension and an optional `?dir=SUBDIR`.
///
/// Uses the [same declaration subset](super::reconcile) and the
/// [bundle limits](crate::plan_locked_package_bundle) across all trees
/// together. A successful check establishes neither authenticity nor
/// permission to execute a package.
pub fn reconcile_all(
    root: &BTreeMap<String, String>,
    lock: &str,
    inputs: &BTreeMap<String, FlakeInput<'_>>,
) -> Result<Graph, Error> {
    reconcile_all_with_overrides(root, lock, inputs, &[])
}

/// Like [reconcile_all], allowing `overridden_inputs` (from `--override-input`)
/// to differ from their original declarations in `flake.nix`.
pub fn reconcile_all_with_overrides(
    root: &BTreeMap<String, String>,
    lock: &str,
    inputs: &BTreeMap<String, FlakeInput<'_>>,
    overridden_inputs: &[String],
) -> Result<Graph, Error> {
    Ok(Prepared::new_with_overrides(root, lock, inputs, overridden_inputs)?.graph)
}

pub(crate) struct Prepared<'a> {
    pub graph: Graph,
    pub bundle: Bundle<'a>,
    pub trees: BTreeMap<String, TreeId>,
    // Empty for plain file maps, even when descriptors agree with the lock.
    pub nar_hashes: BTreeMap<TreeId, String>,
}

impl<'a> Prepared<'a> {
    pub(crate) fn new(
        root: &'a BTreeMap<String, String>,
        lock: &str,
        inputs: &'a BTreeMap<String, FlakeInput<'_>>,
    ) -> Result<Self, Error> {
        Self::new_with_overrides(root, lock, inputs, &[])
    }

    pub(crate) fn new_with_overrides(
        root: &'a BTreeMap<String, String>,
        lock: &str,
        inputs: &'a BTreeMap<String, FlakeInput<'_>>,
        overridden_inputs: &[String],
    ) -> Result<Self, Error> {
        let raw = wire::parse(lock)?;
        let graph = resolve_lock(&raw)?;
        if inputs.len() != graph.nodes.len() - 1 || graph.has_relative_inputs() {
            return Err(Error::SourceSet);
        }
        let urls = direct_urls(&raw, &graph)?;
        let mut bundle = Bundle::new(root).map_err(Error::Flake)?;
        let mut trees = BTreeMap::from([(graph.root.clone(), ROOT_TREE)]);
        for (id, node) in &graph.nodes {
            let Some(pin) = &node.source else { continue };
            let input = inputs.get(id).ok_or(Error::SourceSet)?;
            if input.source != pin {
                return Err(Error::InvalidSource(id.clone()));
            }
            let tree = bundle
                .add_tree(&input.files, node.flake)
                .map_err(|e| at_node(id, Error::Flake(e)))?;
            trees.insert(id.clone(), tree);
        }
        let prepared = Self {
            graph,
            bundle,
            trees,
            nar_hashes: BTreeMap::new(),
        };
        check_declarations(
            &raw,
            &urls,
            prepared.graph.nodes.len(),
            RootTree::Git { submodules: false },
            overridden_inputs,
            |id| {
                prepared
                    .bundle
                    .load(prepared.trees[id], ROOT)
                    .map(|(_, expr)| expr)
            },
        )?;
        Ok(prepared)
    }
}

/// How the root's source was made, which decides what `inputs.self` options
/// of the root flake mean.
#[derive(Clone, Copy)]
pub(crate) enum RootTree {
    /// A Git tree, with or without the files of its submodules.
    Git { submodules: bool },
    /// An archive or a plain directory. Nix ignores the options there.
    #[cfg(feature = "verified-sources")]
    Archive,
}

/// Check each flake's declarations against a lock whose nodes are bound to
/// archive trees. `trees` maps every lock label to its tree and the path
/// of its `flake.nix` inside that tree. Report each ignored setting once.
#[cfg(feature = "verified-sources")]
pub(crate) fn check_archives(
    lock: &str,
    bundle: &Bundle<'_>,
    trees: &BTreeMap<String, (TreeId, String)>,
    tree: RootTree,
    overridden_inputs: &[String],
) -> Result<Vec<&'static str>, Error> {
    let raw = wire::parse(lock)?;
    let graph = resolve_lock(&raw)?;
    let urls = direct_urls(&raw, &graph)?;
    check_declarations(
        &raw,
        &urls,
        graph.nodes.len(),
        tree,
        overridden_inputs,
        |id| {
            let (tree, path) = &trees[id];
            bundle.load(*tree, path).map(|(_, expr)| expr)
        },
    )
}

// A command-line override has no declaring flake, and Nix makes its path
// absolute. A relative node there would skip the check against flake.nix.
fn check_overridden_paths(raw: &wire::Lock, overridden_inputs: &[String]) -> Result<(), Error> {
    for spec in overridden_inputs {
        let mut label = &raw.root;
        let mut names = spec.split('/').peekable();
        while let Some(name) = names.next() {
            let Some(wire::Input::Direct(next)) = raw.nodes[label].inputs.get(name) else {
                break;
            };
            if names.peek().is_none() && raw.nodes[next].parent.is_some() {
                return Err(Error::DeclarationMismatch(spec.clone()));
            }
            label = next;
        }
    }
    Ok(())
}

fn check_declarations<'e>(
    raw: &wire::Lock,
    urls: &BTreeMap<&str, String>,
    nodes: usize,
    tree: RootTree,
    overridden_inputs: &[String],
    mut load: impl FnMut(&str) -> crate::Result<&'e crate::parse::Expr>,
) -> Result<Vec<&'static str>, Error> {
    // direct_urls rejected repeated direct targets. Visit each label
    // along its unique declaration path, never along an alias. Carry
    // input names, not labels, to compare root-relative lock paths.
    check_overridden_paths(raw, overridden_inputs)?;
    let root_overridden: BTreeSet<String> = overridden_inputs
        .iter()
        .filter(|path| !path.contains('/'))
        .cloned()
        .collect();
    let mut overridden_by_node: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if !root_overridden.is_empty() {
        overridden_by_node.insert(raw.root.clone(), root_overridden);
    }
    let mut pending = vec![(&raw.root, Vec::new())];
    let mut visited = 0;
    let mut ignored = BTreeSet::new();
    while let Some((id, prefix)) = pending.pop() {
        visited += 1;
        // The wire parser requires source-only nodes to be leaves.
        if !raw.nodes[id].flake {
            continue;
        }
        let expr = load(id).map_err(|e| at_node(id, Error::Flake(e)))?;
        let edges = &raw.nodes[id].inputs;
        let checked = check_inputs(
            expr,
            raw,
            urls,
            Declaring {
                id,
                prefix: &prefix,
            },
            &overridden_by_node,
            &mut ignored,
        )
        .map_err(|e| at_node(id, e))?;
        if let RootTree::Git { submodules } = tree {
            let options = checked.root_options;
            if options.lfs == Some(true) {
                return Err(Error::Flake(crate::Error::Unsupported(
                    "inputs.self.lfs = true, which needs files from Git LFS",
                )));
            }
            match options.submodules {
                Some(true) if !submodules => return Err(Error::MissingSubmodules),
                Some(false) if submodules => {
                    return Err(Error::DeclarationMismatch("self.submodules".into()));
                }
                _ => {}
            }
        }
        for (target_id, deps) in checked.overrides {
            overridden_by_node
                .entry(target_id)
                .or_default()
                .extend(deps);
        }
        for (name, edge) in edges {
            if let wire::Input::Direct(child) = edge {
                let mut path = prefix.clone();
                path.push(name.as_str());
                let child_prefix = format!("{}/", path.join("/"));
                for spec in overridden_inputs {
                    if let Some(rest) = spec.strip_prefix(&child_prefix)
                        && !rest.contains('/')
                    {
                        overridden_by_node
                            .entry(child.clone())
                            .or_default()
                            .insert(rest.to_owned());
                    }
                }
                pending.push((child, path));
            }
        }
    }
    if visited != nodes {
        return Err(Error::Unreachable);
    }
    Ok(ignored.into_iter().collect())
}
