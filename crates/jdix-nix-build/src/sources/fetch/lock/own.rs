//! What the user's own flakes name. An update reads them to tell a local path
//! that the user named from one that a downloaded flake named, since a lock does
//! not say. Every flake here is the root, one that the user names by an absolute
//! local path, or one at a relative path in the source of another flake here.

use super::graph::Node;
use super::reference::Attrs;
use super::{MAX_FLAKE_NIX, Source, declare, is_local, names_local_path, optional};
use super::{flake_directory, same_declaration};
use crate::BuildError;
use declare::Named;
use jdix_store::source::{Entry, LargeSource, PinnedArchive};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

#[derive(Default)]
pub(super) struct OwnFlakes<'a> {
    // By the input path that a reference is for.
    references: BTreeMap<Vec<String>, Vec<Reference>>,
    // By input path, where to look for the relative paths that a flake names.
    places: BTreeMap<Vec<String>, Place<'a>>,
    // The input paths of flakes with an absolute path.
    absolute: BTreeSet<Vec<String>>,
}

struct Reference {
    named: Named,
    // The input path of the flake that names it, its text and its directory.
    named_by: Vec<String>,
    flake_nix: Rc<str>,
    dir: Rc<str>,
}

impl Reference {
    fn matches(&self, path: &[String], recorded: &Attrs) -> bool {
        let path = &path[self.named_by.len()..];
        matches(&self.named, &self.flake_nix, &self.dir, path, recorded)
    }
}

// Whether what a flake in `dir` of its source names for its input at `path` is the
// reference that a lock has.
fn matches(named: &Named, flake_nix: &str, dir: &str, path: &[String], recorded: &Attrs) -> bool {
    match named {
        Named::Reference(attrs) => same_declaration(recorded, attrs),
        Named::Literal => {
            optional(recorded, "type") == Some("path")
                && optional(recorded, "path")
                    .is_some_and(|relative| declare::names_literal(flake_nix, dir, path, relative))
        }
    }
}

/// Whether the flake in `dir` of its source names the reference `recorded` for its
/// input at `path`, or as an override below an input.
pub(super) fn names_input(
    flake_nix: &str,
    dir: &str,
    path: &[String],
    recorded: &Attrs,
) -> Result<bool, BuildError> {
    let references = declare::references(flake_nix, dir)?;
    Ok(references
        .iter()
        .any(|(input, named)| input == path && matches(named, flake_nix, dir, path, recorded)))
}

/// Where the files of a flake are.
#[derive(Clone)]
pub(super) struct Place<'a> {
    tree: Tree<'a>,
    /// The directory of the flake in it, or empty.
    pub(super) dir: String,
}

impl<'a> Place<'a> {
    /// The flake of an input, unless evaluation refuses its directory.
    pub(super) fn of_input(source: Source) -> Option<Self> {
        Some(Self {
            dir: directory(&source)?,
            tree: Tree::Input(Rc::new(source.archive)),
        })
    }

    /// A flake at a relative path from this one, in the same source.
    pub(super) fn join(&self, relative: &str) -> Option<Self> {
        Some(Self {
            tree: self.tree.clone(),
            dir: join(&self.dir, relative)?,
        })
    }

    pub(super) fn flake_nix(&self) -> Option<String> {
        self.tree.flake_nix(&self.dir)
    }
}

fn directory(source: &Source) -> Option<String> {
    optional(&source.locked, "dir").map_or(Some(String::new()), flake_directory)
}

/// Whether an entry has a relative path, so that its source is that of a flake above.
pub(super) fn is_relative(node: &Node) -> bool {
    optional(&node.locked, "type") == Some("path") && !names_local_path(&node.locked)
}

/// For an entry with a relative path, the input path of the flake that names it
/// and the path from there. Evaluation accepts nothing else in such an entry.
pub(super) fn relative_place(node: &Node) -> Option<(Vec<String>, String)> {
    if node.locked != node.original
        || node.original.len() != 2
        || optional(&node.original, "type") != Some("path")
        || names_local_path(&node.original)
    {
        return None;
    }
    let relative = optional(&node.original, "path")?.to_owned();
    let Value::Array(names) = node.extra.get("parent")? else {
        return None;
    };
    let parent = names
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    Some((parent, relative))
}

#[derive(Clone)]
enum Tree<'a> {
    Root(&'a LargeSource<'a>),
    Input(Rc<PinnedArchive>),
}

impl Tree<'_> {
    // The `flake.nix` in a directory of the tree. As in evaluation, the directory
    // cannot be a link or below one.
    fn flake_nix(&self, dir: &str) -> Option<String> {
        let index;
        let source = match self {
            Tree::Root(source) => *source,
            Tree::Input(archive) => {
                index = archive.index().ok()?;
                &index
            }
        };
        match source.resolve(dir).ok()? {
            (resolved, Entry::Directory) if resolved == dir => {}
            _ => return None,
        }
        let bytes = source.file(&join(dir, "flake.nix")?).ok()?;
        if bytes.len() > MAX_FLAKE_NIX {
            return None;
        }
        String::from_utf8(bytes.to_vec()).ok()
    }
}

impl<'a> OwnFlakes<'a> {
    /// Start with the user's root flake in `dir` of `source`, unless its
    /// `flake.nix` is not `flake_nix`.
    pub(super) fn of_root(source: &'a LargeSource<'a>, dir: &str, flake_nix: &str) -> Self {
        let mut own = Self::default();
        let tree = Tree::Root(source);
        if tree.flake_nix(dir).as_deref() == Some(flake_nix)
            && let Ok(references) = declare::references(flake_nix, dir)
        {
            let place = Place {
                tree,
                dir: dir.to_owned(),
            };
            own.add(&[], flake_nix, dir, references, Some(place));
        }
        own
    }

    pub(super) fn place(&self, path: &[String]) -> Option<Place<'a>> {
        self.places.get(path).cloned()
    }

    /// Whether one of these flakes names `reference` for the input at `path`.
    pub(super) fn names(&self, path: &[String], reference: &Attrs) -> bool {
        self.named(path, reference).next().is_some()
    }

    fn named(&self, path: &[String], reference: &Attrs) -> impl Iterator<Item = &'_ [String]> {
        self.references
            .get(path)
            .into_iter()
            .flatten()
            .filter(move |own| own.matches(path, reference))
            .map(|own| own.named_by.as_slice())
    }

    /// Add the user's flake at an absolute path, whose input path is `path`.
    pub(super) fn read_absolute(
        &mut self,
        path: &[String],
        source: Source,
        flake_nix: &str,
    ) -> Result<(), BuildError> {
        let dir = directory(&source);
        let in_dir = dir.clone().unwrap_or_default();
        let references = declare::references(flake_nix, &in_dir)?;
        self.absolute.insert(path.to_vec());
        // Do not hold a source that no relative path needs.
        let relative = |(_, named): &(_, Named)| match named {
            Named::Reference(attrs) => is_local(attrs) && !names_local_path(attrs),
            Named::Literal => true,
        };
        let place = dir
            .filter(|_| references.iter().any(relative))
            .map(|dir| Place {
                tree: Tree::Input(Rc::new(source.archive)),
                dir,
            });
        self.add(path, flake_nix, &in_dir, references, place);
        Ok(())
    }

    /// Add the flake that `node` has at a relative path, if one of these flakes
    /// names it and has it in its source.
    pub(super) fn read_relative(&mut self, path: &[String], node: &Node) {
        if let Some(place) = self.locate(path, node)
            && let Some(flake_nix) = place.flake_nix()
            && let Ok(references) = declare::references(&flake_nix, &place.dir)
        {
            let dir = place.dir.clone();
            self.add(path, &flake_nix, &dir, references, Some(place));
        }
    }

    fn add(
        &mut self,
        path: &[String],
        flake_nix: &str,
        dir: &str,
        references: Vec<(Vec<String>, Named)>,
        place: Option<Place<'a>>,
    ) {
        let (flake_nix, dir): (Rc<str>, Rc<str>) = (flake_nix.into(), dir.into());
        for (names, named) in references {
            self.references
                .entry([path, &names].concat())
                .or_default()
                .push(Reference {
                    named,
                    named_by: path.to_vec(),
                    flake_nix: flake_nix.clone(),
                    dir: dir.clone(),
                });
        }
        if let Some(place) = place {
            self.places.insert(path.to_vec(), place);
        }
    }

    fn locate(&self, path: &[String], node: &Node) -> Option<Place<'a>> {
        let (parent, relative) = relative_place(node)?;
        // The flake that names the path must be the one that the lock records.
        let named_by = self
            .named(path, &node.original)
            .find(|flake| self.is_parent(flake, &parent))?;
        self.places.get(named_by)?.join(&relative)
    }

    // Earlier releases copied `parent` as it was from the lock of an input, where
    // it starts at that input. So in their locks the path can also start at a flake
    // above this one that has its own source.
    fn is_parent(&self, flake: &[String], parent: &[String]) -> bool {
        (0..=flake.len())
            .filter(|&start| start == 0 || self.absolute.contains(&flake[..start]))
            .any(|start| flake[start..] == *parent)
    }
}

// Follow a relative path from a directory of a source without leaving it, not
// even to come back.
pub(super) fn join(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()?),
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}
