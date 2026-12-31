//! What the user's own flakes name. An update reads them to tell a local path
//! that the user named from one that a downloaded flake named, since a lock does
//! not say. Every flake here is the root, one that the user names by an absolute
//! local path, or one at a relative path in the source of another flake here.

use super::graph::Node;
use super::graph::{KeptPath, PathBudget};
use super::reference::Attrs;
use super::{FlakeFiles, Held, MAX_FLAKE_NIX, Source, declare, names_local_path, optional};
use super::{flake_directory, read_flake_in, same_declaration};
use crate::BuildError;
use jdix_core::redact;
use jdix_store::source::{Entry, LargeSource, PinnedArchive};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::rc::Rc;

#[derive(Default)]
pub(super) struct OwnFlakes<'a> {
    // By the input path that a reference is for.
    references: BTreeMap<KeptPath, Vec<Reference>>,
    // By input path, where to look for the relative paths that a flake names.
    places: BTreeMap<KeptPath, Place<'a>>,
    // The input paths of flakes with an absolute path.
    absolute: BTreeSet<KeptPath>,
}

struct Reference {
    named: Attrs,
    // The input path of the flake that names it.
    named_by: KeptPath,
}

/// Whether the flake in `dir` of its source names the reference `recorded` for its
/// input at `path`, or as an override below an input.
pub(super) fn names_input(
    flake_nix: &str,
    dir: &str,
    path: &[String],
    recorded: &Attrs,
) -> Result<bool, BuildError> {
    let references = declare::references(flake_nix, dir, &PathBudget::new())?;
    Ok(references
        .iter()
        .any(|(input, named)| input == path && same_declaration(recorded, named, false)))
}

/// Where the files of a flake are.
#[derive(Clone)]
pub(super) struct Place<'a> {
    tree: Tree<'a>,
    /// The directory of the flake in it, or empty.
    pub(super) dir: String,
}

impl<'a> Place<'a> {
    /// The root flake in `dir` of `source`, unless its `flake.nix` is not
    /// `flake_nix`.
    pub(super) fn of_root(source: &'a LargeSource<'a>, dir: &str, flake_nix: &str) -> Option<Self> {
        let place = Self {
            tree: Tree::Root(source),
            dir: dir.to_owned(),
        };
        (place.flake_nix().as_deref() == Some(flake_nix)).then_some(place)
    }

    /// The flake of an input, unless evaluation refuses its directory.
    pub(super) fn of_input(source: Source, held: Held) -> Option<Self> {
        Some(Self {
            dir: directory(&source)?,
            tree: Tree::Input(Rc::new((source.archive, held))),
        })
    }

    /// A flake at a relative path from this one, in the same source.
    pub(super) fn join(&self, relative: &str) -> Option<Self> {
        Some(Self {
            tree: self.tree.clone(),
            dir: join(&self.dir, relative)?,
        })
    }

    /// The hash of the whole source of an input.
    pub(super) fn nar_hash(&self) -> Option<String> {
        match &self.tree {
            Tree::Root(_) => None,
            Tree::Input(input) => Some(input.0.nar_hash()),
        }
    }

    pub(super) fn flake_nix(&self) -> Option<String> {
        self.tree.with(|source| {
            check_directory(source, &self.dir).ok()?;
            let contents = source.file_contents(&join(&self.dir, "flake.nix")?).ok()?;
            if contents.len() > MAX_FLAKE_NIX {
                return None;
            }
            String::from_utf8(contents.bytes().ok()?.to_vec()).ok()
        })?
    }

    /// The files of the flake of the input `label`.
    pub(super) fn read(&self, label: &str) -> Result<FlakeFiles, BuildError> {
        let read = |source: &LargeSource<'_>| {
            check_directory(source, &self.dir).map_err(|reason| {
                let dir = redact::directory(&self.dir);
                BuildError::Invalid(format!("input '{label}': '{dir}' {reason}"))
            })?;
            read_flake_in(source, &self.dir, label)
        };
        self.tree.with(read).unwrap_or_else(|| {
            Err(BuildError::Invalid(format!(
                "input '{label}': cannot read its source"
            )))
        })
    }

    /// Refuse a path without a flake if a link there leads out of the source. As in
    /// Nix, a missing file fails only when something reads it.
    pub(super) fn check_link(&self, label: &str) -> Result<(), BuildError> {
        let found = self
            .tree
            .with(|source| source.resolve(&self.dir).map(|_| ()));
        match found {
            Some(Ok(())) => Ok(()),
            Some(Err(err))
                if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                Ok(())
            }
            _ => Err(BuildError::Invalid(format!(
                "input '{label}': a link at '{}' leads out of the source or nowhere",
                redact::directory(&self.dir)
            ))),
        }
    }
}

fn directory(source: &Source) -> Option<String> {
    optional(&source.locked, "dir").map_or(Some(String::new()), flake_directory)
}

/// Whether an entry or a declaration has a relative path, so that its source is that
/// of a flake above.
pub(super) fn is_relative(attrs: &Attrs) -> bool {
    optional(attrs, "type") == Some("path") && !names_local_path(attrs)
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
    Some((parent(node)?, relative))
}

/// The `parent` of an entry, an input path from the root of its lock.
pub(super) fn parent(node: &Node) -> Option<Vec<String>> {
    let names = node.extra.get("parent")?.as_array()?.iter();
    names.map(|name| name.as_str().map(str::to_owned)).collect()
}

#[derive(Clone)]
enum Tree<'a> {
    Root(&'a LargeSource<'a>),
    // The archive is first, so that it is gone when its bytes are given back.
    Input(Rc<(PinnedArchive, Held)>),
}

impl Tree<'_> {
    fn with<T>(&self, read: impl FnOnce(&LargeSource<'_>) -> T) -> Option<T> {
        match self {
            Tree::Root(source) => Some(read(source)),
            Tree::Input(input) => input.0.index().ok().map(|source| read(&source)),
        }
    }
}

// As in evaluation, the directory of a flake cannot be a link or below one.
fn check_directory(source: &LargeSource<'_>, dir: &str) -> Result<(), &'static str> {
    match source.resolve(dir) {
        Ok((resolved, _)) if resolved != dir => Err("is a link or below one"),
        Ok((_, Entry::Directory)) => Ok(()),
        Ok(_) => Err("is not a directory"),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            Err("does not exist in its source (a Git repository has only files that Git tracks)")
        }
        Err(_) => Err("cannot be read, or a link there leads out of the source"),
    }
}

impl<'a> OwnFlakes<'a> {
    /// Start with the user's root flake.
    pub(super) fn of_root(
        root: &Place<'a>,
        flake_nix: &str,
        paths: &PathBudget,
    ) -> Result<Self, BuildError> {
        let mut own = Self::default();
        match declare::references(flake_nix, &root.dir, paths) {
            Ok(references) => own.add(&[], references, Some(root.clone()), paths)?,
            Err(_) => paths.check()?,
        }
        Ok(own)
    }

    pub(super) fn place(&self, path: &[String]) -> Option<Place<'a>> {
        self.places.get(path).cloned()
    }

    /// The flake among these that names `reference` for the input at `path`. For a
    /// relative path it must be the one that the lock records as `parent`.
    pub(super) fn names(
        &self,
        path: &[String],
        reference: &Attrs,
        parent: Option<&[String]>,
    ) -> Option<KeptPath> {
        self.references
            .get(path)?
            .iter()
            .filter(|own| same_declaration(reference, &own.named, false))
            .map(|own| own.named_by.clone())
            .find(|flake| parent.is_none_or(|parent| self.is_parent(flake, parent)))
    }

    /// Add the user's flake at an absolute path, whose input path is `path`.
    pub(super) fn read_absolute(
        &mut self,
        path: &[String],
        (source, held): (Source, Held),
        flake_nix: &str,
        paths: &PathBudget,
    ) -> Result<(), BuildError> {
        let dir = directory(&source);
        let in_dir = dir.clone().unwrap_or_default();
        let references = declare::references(flake_nix, &in_dir, paths)?;
        self.absolute.insert(paths.keep(path, &[])?);
        // Do not hold a source that no relative path needs.
        let relative = |(_, named): &(_, Attrs)| is_relative(named);
        let place = dir
            .filter(|_| references.iter().any(relative))
            .map(|dir| Place {
                tree: Tree::Input(Rc::new((source.archive, held))),
                dir,
            });
        self.add(path, references, place, paths)
    }

    /// Add the flake that `node` has at a relative path, which the flake at `named_by`
    /// names, if that is one of these and has it in its source.
    pub(super) fn read_relative(
        &mut self,
        path: &[String],
        named_by: &[String],
        node: &Node,
        paths: &PathBudget,
    ) -> Result<(), BuildError> {
        if let Some((_, relative)) = relative_place(node)
            && let Some(place) = self.places.get(named_by)
            && let Some(place) = place.join(&relative)
            && let Some(flake_nix) = place.flake_nix()
        {
            match declare::references(&flake_nix, &place.dir, paths) {
                Ok(references) => self.add(path, references, Some(place), paths)?,
                Err(_) => paths.check()?,
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        path: &[String],
        references: Vec<(Vec<String>, Attrs)>,
        place: Option<Place<'a>>,
        paths: &PathBudget,
    ) -> Result<(), BuildError> {
        let named_by = paths.keep(path, &[])?;
        for (names, named) in references {
            self.references
                .entry(paths.keep(path, &names)?)
                .or_default()
                .push(Reference {
                    named,
                    named_by: named_by.clone(),
                });
        }
        if let Some(place) = place {
            self.places.insert(paths.keep(path, &[])?, place);
        }
        Ok(())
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
