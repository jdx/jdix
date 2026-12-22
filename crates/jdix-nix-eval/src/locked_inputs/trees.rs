use super::declarations::{check_inputs, direct_urls};
use super::{Error, Graph, Source, Unavailable, at_node, resolve_lock, wire};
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
        if inputs.len() != graph.nodes.len() - 1 || graph.ancestor_label().is_some() {
            return Err(Error::SourceSet);
        }
        let urls = direct_urls(&raw, &graph, &Unavailable::new())?;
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
            &Unavailable::new(),
            false,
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

/// Check each flake's declarations against a lock whose nodes are bound to
/// archive trees. `trees` maps every lock label to its tree and the path
/// of its `flake.nix` inside that tree. Report each ignored setting once.
///
/// An `unavailable` label has no tree. Its own declarations cannot be read,
/// and they may override any input locked below it, so neither its edges nor
/// those of the flakes locked only through it are compared. Evaluation must
/// not use those flakes: [withheld] lists them.
#[cfg(feature = "verified-sources")]
pub(crate) fn check_archives(
    lock: &str,
    bundle: &Bundle<'_>,
    trees: &BTreeMap<String, (TreeId, String)>,
    submodules: bool,
    overridden_inputs: &[String],
    unavailable: &Unavailable,
) -> Result<Vec<&'static str>, Error> {
    let raw = wire::parse(lock)?;
    let graph = super::resolve_available(&raw, unavailable)?;
    let urls = direct_urls(&raw, &graph, unavailable)?;
    check_declarations(
        &raw,
        &urls,
        unavailable,
        submodules,
        overridden_inputs,
        |id| {
            let (tree, path) = &trees[id];
            bundle.load(*tree, path).map(|(_, expr)| expr)
        },
    )
}

/// The labels evaluation must not use, each with the reason: the
/// `unavailable` ones, and every node locked below one, as no declaration
/// that leads to it could be compared with the lock. A label that is not in
/// the lock is an error.
#[cfg(feature = "verified-sources")]
pub fn withheld(
    lock: &str,
    unavailable: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    let raw = wire::parse(lock)?;
    let mut found = unavailable.clone();
    for (top, reason) in unavailable {
        let mut pending = vec![top];
        while let Some(label) = pending.pop() {
            let node = raw.nodes.get(label);
            let node = node.ok_or_else(|| Error::MissingNode(label.clone()))?;
            for edge in node.inputs.values() {
                if let wire::Input::Direct(child) = edge
                    && !found.contains_key(child)
                {
                    let reason =
                        format!("it is locked below {top:?}, which is unavailable: {reason}");
                    found.insert(child.clone(), reason);
                    pending.push(child);
                }
            }
        }
    }
    Ok(found)
}

fn check_declarations<'e>(
    raw: &wire::Lock,
    urls: &BTreeMap<&str, String>,
    unavailable: &Unavailable,
    submodules: bool,
    overridden_inputs: &[String],
    mut load: impl FnMut(&str) -> crate::Result<&'e crate::parse::Expr>,
) -> Result<Vec<&'static str>, Error> {
    // direct_urls rejected repeated direct targets. Visit each label
    // along its unique declaration path, never along an alias. Carry
    // input names, not labels, to compare root-relative lock paths.
    let root_overridden: BTreeSet<String> = overridden_inputs
        .iter()
        .filter(|path| !path.contains('/'))
        .cloned()
        .collect();
    let mut overridden_by_node: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if !root_overridden.is_empty() {
        overridden_by_node.insert(raw.root.clone(), root_overridden);
    }
    let mut pending = vec![(&raw.root, Vec::new(), true)];
    let mut visited = 0;
    let mut ignored = BTreeSet::new();
    while let Some((id, prefix, checked)) = pending.pop() {
        visited += 1;
        // The wire parser requires source-only nodes to be leaves.
        if !raw.nodes[id].flake {
            continue;
        }
        let edges = &raw.nodes[id].inputs;
        // Still visit every child, so that the reachability check holds.
        if !checked || unavailable.contains_key(id) {
            for edge in edges.values() {
                if let wire::Input::Direct(child) = edge {
                    pending.push((child, Vec::new(), false));
                }
            }
            continue;
        }
        let expr = load(id).map_err(|e| at_node(id, Error::Flake(e)))?;
        let checked = check_inputs(
            expr,
            raw,
            urls,
            id,
            &prefix,
            &overridden_by_node,
            &mut ignored,
        )
        .map_err(|e| at_node(id, e))?;
        if checked
            .submodules
            .is_some_and(|requested| requested != submodules)
        {
            return Err(Error::DeclarationMismatch("self.submodules".into()));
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
                pending.push((child, path, true));
            }
        }
    }
    if visited != raw.nodes.len() {
        return Err(Error::Unreachable);
    }
    Ok(ignored.into_iter().collect())
}
