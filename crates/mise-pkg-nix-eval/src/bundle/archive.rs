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
    sources: Vec<&'a LargeSource<'a>>,
    trees: Vec<OnceCell<Archive>>,
    slots: Vec<OnceCell<(TreeId, String, Source<String>)>>,
    bytes: Cell<usize>,
    // Lookup paths cached across all trees, including directories.
    cached: Cell<usize>,
}

struct Archive {
    source: usize,
    root: String,
    copied: Cell<bool>,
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
        let archives = self.archive.as_ref()?;
        let archive = archives.trees.get(tree.0)?.get()?;
        Some((archives.sources[archive.source], archive.root.as_str()))
    }

    /// A complete root copy has a deterministic new store name. Give it
    /// its own module cache and source positions, backed by the same
    /// verified bytes. Never register arbitrary strings or partial copies.
    pub(crate) fn register_root_copy(&self, tree: TreeId, root: &str) -> Result<()> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let trees = &archives.trees;
        let original = trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .ok_or(Error::InvalidSourcePath)?;
        if !original.copied.get() {
            let index = trees.partition_point(|slot| slot.get().is_some());
            trees
                .get(index)
                .ok_or(Error::Limit)?
                .set(Archive {
                    source: original.source,
                    root: root.into(),
                    copied: Cell::new(false),
                    paths: RefCell::default(),
                })
                .map_err(|_| Error::Limit)?;
            original.copied.set(true);
        }
        Ok(())
    }

    /// Find the archive whose logical store path is `text` or a parent of
    /// it, and return the remaining relative path. Copied subpaths have
    /// their own identities and are never resolved here.
    pub(crate) fn archive_tree<'t>(&self, text: &'t str) -> Option<(TreeId, &'t str)> {
        let archives = self.archive.as_ref()?;
        archives
            .trees
            .iter()
            .map_while(OnceCell::get)
            .enumerate()
            .find_map(|(i, archive)| {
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
        let state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        let expr = parse::parse_file(expression, Some(Origin::root()), &state)?;
        let mut trees = Vec::new();
        for source in sources {
            trees.push(OnceCell::from(Archive {
                copied: Cell::new(false),
                source: trees.len(),
                root: source.source_path().map_err(|_| Error::InvalidSourcePath)?,
                paths: RefCell::default(),
            }));
        }
        // One bounded arena for additional lexical roots. Each alias
        // shares its source bytes and spends the same import budgets.
        trees.resize_with(sources.len() + limits.files, OnceCell::new);
        Ok((
            Self {
                trees: Vec::new(),
                remaining_files: 0,
                remaining_bytes: 0,
                state,
                archive: Some(Archives {
                    sources: sources.to_vec(),
                    trees,
                    slots: (1..limits.files).map(|_| OnceCell::new()).collect(),
                    bytes: Cell::new(bytes),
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
        match self.lookup(tree, path)? {
            Some(slot) => Ok(slot),
            None if import => {
                let default = if path.is_empty() {
                    "default.nix".into()
                } else {
                    format!("{path}/default.nix")
                };
                self.lookup(tree, &default)?
                    .ok_or(Error::MissingSource(default))
            }
            None => Err(Error::MissingSource(path.into())),
        }
    }

    /// The logical store path of a tree, used for source positions.
    pub(super) fn root(&self, tree: TreeId) -> Result<&str> {
        self.trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .map(|archive| archive.root.as_str())
            .ok_or(Error::InvalidSourcePath)
    }

    fn lookup(&self, tree: TreeId, path: &str) -> Result<Option<(&str, &Source<String>)>> {
        if path.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let archive = self
            .trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .ok_or(Error::InvalidSourcePath)?;
        let mut paths = archive.paths.borrow_mut();
        let index = match paths.get(path) {
            Some(index) => *index,
            None => {
                if self.cached.get() >= 2 * (self.slots.len() + 1) {
                    return Err(Error::Limit);
                }
                let (name, entry) =
                    self.sources[archive.source]
                        .resolve(path)
                        .map_err(|e| match e.kind() {
                            ErrorKind::NotFound => Error::MissingSource(path.into()),
                            _ => Error::InvalidSourcePath,
                        })?;
                let index = match entry {
                    Entry::Directory => None,
                    Entry::Regular { contents, .. } => Some(self.admit(tree, name, contents)?),
                    Entry::Symlink { .. } => return Err(Error::InvalidSourcePath),
                };
                paths.insert(path.into(), index);
                self.cached.set(self.cached.get() + 1);
                index
            }
        };
        Ok(index.map(|i| {
            let (_, name, file) = self.slots[i].get().expect("admitted file");
            (name.as_str(), file)
        }))
    }

    fn admit(&self, tree: TreeId, name: String, contents: &[u8]) -> Result<usize> {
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
            let left = self
                .bytes
                .get()
                .checked_sub(contents.len())
                .ok_or(Error::Limit)?;
            let text = std::str::from_utf8(contents)
                .map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
            self.bytes.set(left);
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

#[test]
fn only_verified_closures_get_the_larger_file_and_source_budgets() {
    use crate::archive::{ArchiveProfile, Limits};

    const MIB: usize = 1 << 20;
    let chunk = vec![b' '; MIB];
    for (limits, files, mib) in [
        (ArchiveProfile::Nixpkgs.limits(), 512, 6),
        (Limits::verified_closure(), 1024, 7),
    ] {
        // The expression occupies one file and one byte. Both trees
        // spend the remaining allowance together.
        let archives = || {
            Bundle::from_archives("1", &[], &limits)
                .unwrap()
                .0
                .archive
                .unwrap()
        };
        let slots = archives();
        for i in 1..files {
            slots.admit(TreeId(i % 2), i.to_string(), b"1").unwrap();
        }
        assert_eq!(
            slots.admit(TreeId(0), "extra".into(), b"1"),
            Err(Error::Limit)
        );

        let bytes = archives();
        for i in 0..mib {
            bytes
                .admit(TreeId(i % 2), i.to_string(), &chunk[usize::from(i == 0)..])
                .unwrap();
        }
        assert_eq!(
            bytes.admit(TreeId(0), "extra".into(), b"1"),
            Err(Error::Limit)
        );
    }
}
