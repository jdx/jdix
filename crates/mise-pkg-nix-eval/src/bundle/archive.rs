use super::{Bundle, MAX_PATH, Origin, Source, TreeId};
use crate::{Error, Result, parse};
use mise_pkg_store::source::{Entry, LargeSource};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::io::ErrorKind;

// Imported closures borrow their syntax until evaluation ends. Only populate
// slots on demand, never copy or UTF-8 decode the rest of an archive. All
// trees of one evaluation share the file slots and the byte budget.
pub(super) struct Archives<'a> {
    trees: Vec<Archive<'a>>,
    slots: Vec<OnceCell<(TreeId, String, Source<String>)>>,
    bytes: Cell<usize>,
    // Only a verified closure can spend this allowance. The ordinary file
    // and path counters apply even to this one oversized import.
    large: Option<LargeImport>,
    // Lookup paths cached across all trees, including directories.
    cached: Cell<usize>,
}

struct LargeImport {
    module_bytes: usize,
    slot: OnceCell<usize>,
    charged_as_text: Cell<bool>,
}

struct Archive<'a> {
    source: &'a LargeSource<'a>,
    root: String,
    // Cache link traversal too. A directory has no file slot.
    paths: RefCell<BTreeMap<String, Option<usize>>>,
}

impl<'a> Bundle<'a> {
    /// True when paths resolve inside verified archives.
    pub(crate) fn is_archive(&self) -> bool {
        self.archive.is_some()
    }

    /// The verified source and logical store path of an archive tree.
    pub(crate) fn archive(&self, tree: TreeId) -> Option<(&'a LargeSource<'a>, &str)> {
        let archive = self.archive.as_ref()?.trees.get(tree.0)?;
        Some((archive.source, archive.root.as_str()))
    }

    /// Find the archive whose logical store path is `text` or a parent of
    /// it, and return the remaining relative path. Copied subpaths have
    /// their own identities and are never resolved here.
    pub(crate) fn archive_tree<'t>(&self, text: &'t str) -> Option<(TreeId, &'t str)> {
        let archives = self.archive.as_ref()?;
        archives.trees.iter().enumerate().find_map(|(i, archive)| {
            let rest = text.strip_prefix(archive.root.as_str())?;
            let rest = match rest.strip_prefix('/') {
                Some(rest) => rest,
                None if rest.is_empty() => rest,
                None => return None,
            };
            Some((TreeId(i), rest))
        })
    }

    pub(crate) fn from_archive(
        expression: &str,
        source: &'a LargeSource<'a>,
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        Self::from_archives(expression, &[source], limits)
    }

    /// The first source is the root tree. Each tree's logical path is
    /// its complete archive copied with Nix's default `source` name.
    pub(crate) fn from_archives(
        expression: &str,
        sources: &[&'a LargeSource<'a>],
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        let bytes = limits
            .bytes
            .checked_sub(expression.len())
            .ok_or(Error::Limit)?;
        let mut state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        state.large_set = limits.large_set;
        let expr = parse::parse_file(expression, Some(Origin::root()), &state)?;
        let mut trees = Vec::new();
        for source in sources {
            trees.push(Archive {
                source,
                root: source.source_path().map_err(|_| Error::InvalidSourcePath)?,
                paths: RefCell::default(),
            });
        }
        Ok((
            Self {
                trees: Vec::new(),
                remaining_files: 0,
                remaining_bytes: 0,
                state,
                archive: Some(Archives {
                    trees,
                    slots: (1..limits.files).map(|_| OnceCell::new()).collect(),
                    bytes: Cell::new(bytes),
                    large: limits.large_set.then(|| LargeImport {
                        module_bytes: limits.module_bytes,
                        slot: OnceCell::new(),
                        charged_as_text: Cell::new(false),
                    }),
                    cached: Cell::new(0),
                }),
            },
            expr,
        ))
    }
}

impl Archives<'_> {
    pub(super) fn get(
        &self,
        tree: TreeId,
        path: &str,
        import: bool,
    ) -> Result<(&str, &Source<String>)> {
        match self.lookup(tree, path, import)? {
            Some(slot) => Ok(slot),
            None if import => {
                let default = if path.is_empty() {
                    "default.nix".into()
                } else {
                    format!("{path}/default.nix")
                };
                self.lookup(tree, &default, true)?
                    .ok_or(Error::MissingSource(default))
            }
            None => Err(Error::MissingSource(path.into())),
        }
    }

    /// The logical store path of a tree, used for source positions.
    pub(super) fn root(&self, tree: TreeId) -> Result<&str> {
        self.trees
            .get(tree.0)
            .map(|archive| archive.root.as_str())
            .ok_or(Error::InvalidSourcePath)
    }

    fn lookup(
        &self,
        tree: TreeId,
        path: &str,
        import: bool,
    ) -> Result<Option<(&str, &Source<String>)>> {
        if path.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let archive = self.trees.get(tree.0).ok_or(Error::InvalidSourcePath)?;
        let mut paths = archive.paths.borrow_mut();
        let index = match paths.get(path) {
            Some(index) => *index,
            None => {
                if self.cached.get() >= 2 * (self.slots.len() + 1) {
                    return Err(Error::Limit);
                }
                let (name, entry) = archive.source.resolve(path).map_err(|e| match e.kind() {
                    ErrorKind::NotFound => Error::MissingSource(path.into()),
                    _ => Error::InvalidSourcePath,
                })?;
                let index = match entry {
                    Entry::Directory => None,
                    Entry::Regular { contents, .. } => {
                        Some(self.admit(tree, name, contents, import)?)
                    }
                    Entry::Symlink { .. } => return Err(Error::InvalidSourcePath),
                };
                paths.insert(path.into(), index);
                self.cached.set(self.cached.get() + 1);
                index
            }
        };
        let Some(i) = index else {
            return Ok(None);
        };
        let (_, name, file) = self.slots[i].get().expect("admitted file");
        if let Some(large) = &self.large
            && file.text.len() > large.module_bytes
        {
            if import {
                // A readFile may already have charged this file as ordinary text.
                if *large.slot.get_or_init(|| {
                    large.charged_as_text.set(true);
                    i
                }) != i
                {
                    return Err(Error::Limit);
                }
            } else if large.slot.get() == Some(&i) && !large.charged_as_text.get() {
                // Importing first must not raise the ordinary readFile budget.
                self.bytes.set(
                    self.bytes
                        .get()
                        .checked_sub(file.text.len())
                        .ok_or(Error::Limit)?,
                );
                large.charged_as_text.set(true);
            }
        }
        Ok(Some((name.as_str(), file)))
    }

    fn admit(&self, tree: TreeId, name: String, contents: &[u8], import: bool) -> Result<usize> {
        // resolve() confines the canonical path to this archive. A symlink
        // can name entries that cannot be spelled as a Nix path literal.
        if name.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some((owner, existing, _)) = slot.get() {
                if *owner == tree && *existing == name {
                    return Ok(i);
                }
                continue;
            }
            let overflow = self
                .large
                .as_ref()
                .filter(|large| import && contents.len() > large.module_bytes);
            let debit = if let Some(large) = overflow {
                if contents.len() > parse::large::MAX_BYTES || large.slot.get().is_some() {
                    return Err(Error::Limit);
                }
                0
            } else {
                contents.len()
            };
            let left = self.bytes.get().checked_sub(debit).ok_or(Error::Limit)?;
            let text = std::str::from_utf8(contents)
                .map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
            self.bytes.set(left);
            if let Some(large) = overflow {
                large.slot.set(i).map_err(|_| Error::Limit)?;
            }
            slot.get_or_init(|| {
                (
                    tree,
                    name,
                    Source {
                        text: text.to_owned(),
                        expr: OnceCell::new(),
                    },
                )
            });
            return Ok(i);
        }
        Err(Error::Limit)
    }
}
