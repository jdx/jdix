//! Bind relative `path` inputs to the verified archive of the flake that
//! declared them. Nothing outside that archive is reachable.
use crate::bundle::{MAX_PATH, TreeId, lexical_join};
use crate::locked_inputs::{Error, Graph};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

/// A relative input inside the archive of the root or a pinned input.
pub(super) struct Place {
    /// Label of the node that owns the archive.
    pub source: String,
    /// The normalized path inside the archive, or empty.
    pub dir: String,
    /// The path as Nix spells it in `outPath`, which is not normalized.
    pub display: String,
}

/// Locate every relative input and add its tree and `flake.nix` to `trees`,
/// which already holds the root and all pinned inputs.
///
/// A path leaving the archive fails, even if later components would return
/// to it. So does a flake directory reached through a link. Like Nix, leave
/// a missing or linked source-only path to fail when it is read.
pub(super) fn bind(
    graph: &Graph,
    root_dir: &str,
    sources: &[&LargeSource<'_>],
    trees: &mut BTreeMap<String, (TreeId, String)>,
) -> Result<BTreeMap<String, Place>, Error> {
    let mut places = BTreeMap::<String, Place>::new();
    for start in graph.nodes.keys() {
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
            let (source, dir, display) = match places.get(&relative.parent) {
                Some(place) => (&place.source, place.dir.as_str(), place.display.as_str()),
                None => {
                    let dir = match &parent.source {
                        Some(pin) => pin.dir.as_deref().unwrap_or(""),
                        None => root_dir,
                    };
                    (&relative.parent, dir, dir)
                }
            };
            let display = if display.is_empty() {
                relative.path.clone()
            } else {
                format!("{display}/{}", relative.path)
            };
            if display.len() > MAX_PATH {
                return Err(Error::Limit);
            }
            let dir = lexical_join(dir.into(), &relative.path).ok_or_else(invalid)?;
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
                display,
            };
            trees.insert(label.clone(), (tree, flake));
            places.insert(label.clone(), place);
        }
    }
    Ok(places)
}
