//! Bind relative `path` inputs to the verified archive of the flake that
//! declared them. Nothing outside that archive is reachable.
use crate::bundle::{MAX_PATH, TreeId, lexical_join};
use crate::locked_inputs::{Error, Graph, Spelling};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

/// A relative input inside the archive of the root or a pinned input.
pub(super) struct Place {
    /// Label of the node that owns the archive.
    pub source: String,
    /// The normalized path inside the archive, or empty.
    pub dir: String,
}

/// Locate every relative input and add its tree and `flake.nix` to `trees`,
/// which already holds the root and all pinned inputs that are not `withheld`.
/// Nothing inside a withheld flake can be placed, and `withheld` names it all.
///
/// A path leaving the archive fails, even if later components would return
/// to it. So does a flake directory reached through a link. Like Nix, leave
/// a missing or linked source-only path to fail when it is read.
pub(super) fn bind(
    graph: &Graph,
    root_dir: &str,
    sources: &[&LargeSource<'_>],
    withheld: &BTreeMap<String, String>,
    trees: &mut BTreeMap<String, (TreeId, String)>,
) -> Result<BTreeMap<String, Place>, Error> {
    let mut places = BTreeMap::<String, Place>::new();
    for start in graph.nodes.keys() {
        if withheld.contains_key(start) {
            continue;
        }
        // Place the declaring flakes first. The graph rejects cycles.
        let mut pending = Vec::new();
        let mut label = start;
        while let Some(relative) = &graph.nodes[label].relative
            && !places.contains_key(label)
        {
            pending.push((label, relative));
            label = &relative.parent;
        }
        for (label, relative) in pending.into_iter().rev() {
            let invalid = || Error::InvalidSource(label.clone());
            let parent = &graph.nodes[&relative.parent];
            let (source, dir) = match places.get(&relative.parent) {
                Some(place) => (&place.source, place.dir.clone()),
                None => {
                    let dir = match &parent.source {
                        Some(pin) => pin.directory(),
                        None => root_dir.to_owned(),
                    };
                    (&relative.parent, dir)
                }
            };
            let dir = lexical_join(dir, &relative.path).ok_or_else(invalid)?;
            let (tree, _) = trees[source];
            if graph.nodes[label].flake
                && !sources[tree.index()]
                    .resolve(&dir)
                    .is_ok_and(|(resolved, _)| resolved == dir)
            {
                return Err(invalid());
            }
            let flake = if dir.is_empty() {
                "flake.nix".into()
            } else {
                format!("{dir}/flake.nix")
            };
            let place = Place {
                source: source.clone(),
                dir,
            };
            trees.insert(label.clone(), (tree, flake));
            places.insert(label.clone(), place);
        }
    }
    Ok(places)
}

/// The directory of an input as Nix spells it in `outPath`. See [Spelling].
pub(super) fn display(
    graph: &Graph,
    label: &str,
    places: &BTreeMap<String, Place>,
    root_dir: &str,
    spellings: &BTreeMap<String, Spelling>,
) -> Result<String, Error> {
    let normalized = |label: &str| match (places.get(label), &graph.nodes[label].source) {
        (Some(place), _) => place.dir.clone(),
        (None, Some(pin)) => pin.directory(),
        (None, None) => root_dir.to_owned(),
    };
    // Every relative path is appended to the text of its parent.
    let mut parts = Vec::new();
    let mut at = label;
    let base = loop {
        let node = &graph.nodes[at];
        if spellings[at] == Spelling::Normalized {
            break normalized(at);
        }
        let Some(relative) = &node.relative else {
            break node
                .source
                .as_ref()
                .and_then(|pin| pin.dir.clone())
                .unwrap_or_default();
        };
        parts.push(relative.path.as_str());
        at = &relative.parent;
    };
    if !base.is_empty() {
        parts.push(&base);
    }
    parts.reverse();
    if parts.iter().map(|part| part.len() + 1).sum::<usize>() > MAX_PATH + 1 {
        return Err(Error::Limit);
    }
    let display = parts.join("/");
    // Nix can also leave out the directory of a source without a flake.
    if spellings[label] == Spelling::Unsettled
        && (display != normalized(label) || !graph.nodes[label].flake && !display.is_empty())
    {
        return Err(Error::UnsettledDirectory(label.to_owned()));
    }
    Ok(display)
}
