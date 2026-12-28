use super::declarations::{Declaring, Replaced, check_inputs, direct_urls};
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
/// An entry that is locked to another source than its `original`, as after an override,
/// is refused with [Error::ReplacedInput]. See [reconcile_all_with].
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
    reconcile_all_with(root, lock, inputs, overridden_inputs, false)
}

/// Like [reconcile_all_with_overrides]. With `accept_replaced`, also accept entries that
/// are locked to another source than their flake declares. Nothing else says so: the
/// caller must show the user what [super::replaced_inputs] returns for this lock.
pub fn reconcile_all_with(
    root: &BTreeMap<String, String>,
    lock: &str,
    inputs: &BTreeMap<String, FlakeInput<'_>>,
    overridden_inputs: &[String],
    accept_replaced: bool,
) -> Result<Graph, Error> {
    let replaced = Replaced {
        all: accept_replaced,
        overridden: overridden_inputs,
        separate: false,
    };
    Ok(Prepared::new_with_overrides(root, lock, inputs, replaced)?.graph)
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
        Self::new_with_overrides(root, lock, inputs, Replaced::default())
    }

    pub(crate) fn new_with_overrides(
        root: &'a BTreeMap<String, String>,
        lock: &str,
        inputs: &'a BTreeMap<String, FlakeInput<'_>>,
        replaced: Replaced<'_>,
    ) -> Result<Self, Error> {
        let raw = wire::parse(lock)?;
        let graph = resolve_lock(&raw)?;
        if inputs.len() != graph.nodes.len() - 1 || graph.has_relative_inputs() {
            return Err(Error::SourceSet);
        }
        let urls = direct_urls(&raw, &graph, &Unavailable::new(), replaced)?;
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
            RootTree::Git { submodules: false },
            replaced,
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
    /// The source of a flake that `builtins.getFlake` loads. Nix ignores the
    /// options there, too, and never applies the settings of its `nixConfig`.
    #[cfg(feature = "verified-sources")]
    Loaded,
}

impl RootTree {
    fn is_loaded(self) -> bool {
        match self {
            Self::Git { .. } => false,
            #[cfg(feature = "verified-sources")]
            Self::Archive => false,
            #[cfg(feature = "verified-sources")]
            Self::Loaded => true,
        }
    }
}

/// Check each flake's declarations against a lock whose nodes are bound to
/// archive trees. `trees` maps every lock label to its tree and the path
/// of its `flake.nix` inside that tree.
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
    tree: RootTree,
    replaced: Replaced<'_>,
    unavailable: &Unavailable,
) -> Result<Checked, Error> {
    let raw = wire::parse(lock)?;
    let graph = super::resolve_available(&raw, unavailable)?;
    let urls = direct_urls(&raw, &graph, unavailable, replaced)?;
    check_declarations(&raw, &urls, unavailable, tree, replaced, |id| {
        let (tree, path) = trees.get(id).ok_or(crate::Error::InvalidSourcePath)?;
        bundle.load(*tree, path).map(|(_, expr)| expr)
    })
}

/// The labels evaluation must not use, each with the reason: the
/// `unavailable` ones, and every node locked below one, as no declaration
/// that leads to it could be compared with the lock. A relative input inside a
/// withheld flake has no source either. A label that is not in the lock is an
/// error.
#[cfg(feature = "verified-sources")]
pub fn withheld(
    lock: &str,
    unavailable: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    let raw = wire::parse(lock)?;
    // A relative input is part of its parent's tree. An untrusted lock can
    // name a parent that is not the flake it is locked below.
    let mut inside: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for (label, node) in &raw.nodes {
        if let Some(relative) = super::relative_path(&raw, label, node)? {
            inside.entry(relative.parent).or_default().push(label);
        }
    }
    let mut found = unavailable.clone();
    for (top, reason) in unavailable {
        // Each label with whether its source is part of the top's.
        let mut pending = vec![(top, true)];
        while let Some((label, part)) = pending.pop() {
            let node = raw.nodes.get(label);
            let node = node.ok_or_else(|| Error::MissingNode(label.clone()))?;
            let parts = inside.get(label).into_iter().flatten().copied();
            let locked = node.inputs.values().filter_map(|edge| match edge {
                wire::Input::Direct(child) => Some(child),
                wire::Input::Follows(_) => None,
            });
            // The parts come first, so that they get the closer reason.
            for (child, part) in parts
                .map(|child| (child, part))
                .chain(locked.map(|child| (child, false)))
            {
                if !found.contains_key(child) {
                    let how = if part { "part of" } else { "locked below" };
                    let reason = format!("it is {how} {top:?}, which is unavailable: {reason}");
                    found.insert(child.clone(), reason);
                    pending.push((child, part));
                }
            }
        }
    }
    Ok(found)
}

/// What the declarations of all flakes say beyond the lock.
#[derive(Default)]
pub(crate) struct Checked {
    /// The names of the ignored settings, each once.
    #[cfg(feature = "verified-sources")]
    pub ignored: Vec<&'static str>,
    /// How the `outPath` of each lock label spells its directory.
    #[cfg(feature = "verified-sources")]
    pub spellings: BTreeMap<String, Spelling>,
    /// Only with [Replaced::separate].
    #[cfg(feature = "verified-sources")]
    pub separate: Vec<super::SeparateInput>,
}

/// How Nix 2.36 spells the directory of an input in its `outPath`. No manual
/// describes this. The rules are the results of black-box runs, each with an
/// empty cache:
///
/// - An input keeps the text of the lock.
/// - It gets a normalized directory if its own `flake.nix` has an input with
///   `follows` that no other flake or option replaces, and if every flake on
///   the way there from the root has one too. The root needs none.
/// - A flake from `--override-input` is normalized, as are the relative
///   inputs inside its tree. For its other inputs it matters whether they
///   come from its own lock file, which the caller's lock does not say.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spelling {
    Locked,
    Normalized,
    /// Refuse an input whose directory has more than one spelling.
    Unsettled,
}

#[derive(Clone, Copy)]
struct Spelled {
    spelling: Spelling,
    /// Every flake from the root to here has its own `follows`.
    follows: bool,
    /// At or below an input from the command line.
    overridden: bool,
}

impl Spelled {
    const ROOT: Self = Self {
        spelling: Spelling::Normalized,
        follows: true,
        overridden: false,
    };

    fn input(self, node: &wire::Node, overridden: bool, follows: bool) -> Self {
        let follows = self.follows && follows;
        let relative = node.parent.is_some();
        let spelling = if overridden && node.flake {
            Spelling::Normalized
        } else if self.overridden && relative {
            self.spelling
        } else if (overridden || self.overridden) && !(node.flake && follows) {
            Spelling::Unsettled
        } else if follows {
            Spelling::Normalized
        } else {
            Spelling::Locked
        };
        Self {
            spelling,
            follows,
            overridden: overridden || self.overridden,
        }
    }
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
    unavailable: &Unavailable,
    tree: RootTree,
    replaced: Replaced<'_>,
    mut load: impl FnMut(&str) -> crate::Result<&'e crate::parse::Expr>,
) -> Result<Checked, Error> {
    // direct_urls rejected repeated direct targets. Visit each label
    // along its unique declaration path, never along an alias. Carry
    // input names, not labels, to compare root-relative lock paths.
    let overridden_inputs = replaced.overridden;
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
    let mut pending = vec![(&raw.root, Vec::new(), Spelled::ROOT, true)];
    let mut spellings = BTreeMap::new();
    let mut visited = 0;
    let mut ignored = BTreeSet::new();
    let mut separate = BTreeMap::new();
    let mut accepted = Vec::new();
    while let Some((id, prefix, parent, checked)) = pending.pop() {
        visited += 1;
        let spelled = if id == &raw.root {
            parent
        } else {
            let replaced = overridden_by_node.get(id);
            let follows = raw.nodes[id].inputs.iter().any(|(name, edge)| {
                matches!(edge, wire::Input::Follows(_))
                    && !replaced.is_some_and(|names| names.contains(name))
            });
            let overridden = overridden_inputs
                .iter()
                .any(|spec| spec.split('/').eq(prefix.iter().copied()));
            parent.input(&raw.nodes[id], overridden, follows)
        };
        spellings.insert(id.clone(), spelled.spelling);
        // The wire parser requires source-only nodes to be leaves.
        if !raw.nodes[id].flake {
            continue;
        }
        let edges = &raw.nodes[id].inputs;
        // Still visit every child, so that the reachability check holds.
        if !checked || unavailable.contains_key(id) {
            for edge in edges.values() {
                if let wire::Input::Direct(child) = edge {
                    pending.push((child, Vec::new(), spelled, false));
                }
            }
            continue;
        }
        let expr = load(id).map_err(|e| at_node(id, Error::Flake(e)))?;
        let checked = check_inputs(
            expr,
            raw,
            urls,
            Declaring {
                id,
                prefix: &prefix,
                loaded: tree.is_loaded(),
                separate: separate.remove(id).unwrap_or_default(),
            },
            &overridden_by_node,
            replaced.separate,
            &mut ignored,
        )
        .map_err(|err| at_node(id, err))?;
        accepted.extend(checked.accepted);
        for (target_id, inputs) in checked.separate {
            // Only an ancestor can say something about it, and the closest one to the
            // root is first. What it says is checked, too.
            for (name, input) in inputs {
                let of: &mut BTreeMap<_, _> = separate.entry(target_id.clone()).or_default();
                of.entry(name).or_insert(input);
            }
        }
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
                pending.push((child, path, spelled, true));
            }
        }
    }
    if visited != raw.nodes.len() {
        return Err(Error::Unreachable);
    }
    // An unavailable flake was not read, so nothing says that it declares such a pin.
    if let Some(input) = separate.into_values().flatten().next() {
        return Err(input.1.refused);
    }
    #[cfg(not(feature = "verified-sources"))]
    drop((ignored, spellings, accepted));
    Ok(Checked {
        #[cfg(feature = "verified-sources")]
        ignored: ignored.into_iter().collect(),
        #[cfg(feature = "verified-sources")]
        spellings,
        #[cfg(feature = "verified-sources")]
        separate: accepted,
    })
}
