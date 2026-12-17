use super::{Bundle, MAX_PATH, Origin, Source, TreeId};
use crate::{Error, Result, parse};
use mise_pkg_store::source::{Entry, LargeSource};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, btree_map};
use std::io::ErrorKind;
use std::rc::Rc;

// Imported closures borrow their syntax until evaluation ends. Only populate
// slots on demand, never copy or UTF-8 decode the rest of an archive. All
// trees of one evaluation share the file slots and the byte budget.
pub(super) struct Archives<'a> {
    sources: Vec<&'a LargeSource<'a>>,
    trees: Vec<OnceCell<Archive>>,
    slots: Vec<OnceCell<(Rc<str>, Source<String>)>>,
    // Symlinks to one canonical path share a slot. A copied root has
    // a distinct tree ID, even when its source bytes are identical.
    canonical: RefCell<BTreeMap<(TreeId, Rc<str>), usize>>,
    bytes: Cell<usize>,
    // Only a verified closure can spend this allowance. The ordinary file
    // and path counters apply even to this one oversized import.
    large: Option<LargeImport>,
    // Lookup paths cached across all trees, including directories.
    cached: Cell<usize>,
    path_limit: usize,
}

struct LargeImport {
    module_bytes: usize,
    slot: OnceCell<usize>,
    charged_as_text: Cell<bool>,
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

    /// The local root snapshot also backs its registered copies.
    pub(crate) fn is_local_root_tree(&self, tree: TreeId) -> bool {
        self.archive
            .as_ref()
            .and_then(|archives| archives.trees.get(tree.0)?.get())
            .is_some_and(|archive| archive.source == super::ROOT_TREE.0)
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
        let mut state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        state.large_set = limits.large_set;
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
        // Additional file slots do not increase the number of copied
        // roots or distinct lookups that an evaluation can request.
        let roots = limits.files.min(1024);
        trees.resize_with(sources.len() + roots, OnceCell::new);
        Ok((
            Self {
                trees: Vec::new(),
                remaining_files: 0,
                remaining_bytes: 0,
                state,
                archive: Some(Archives {
                    sources: sources.to_vec(),
                    trees,
                    canonical: RefCell::default(),
                    slots: (1..limits.files).map(|_| OnceCell::new()).collect(),
                    bytes: Cell::new(bytes),
                    large: limits.large_set.then(|| LargeImport {
                        module_bytes: limits.module_bytes,
                        slot: OnceCell::new(),
                        charged_as_text: Cell::new(false),
                    }),
                    cached: Cell::new(0),
                    path_limit: 2 * roots,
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
            .and_then(OnceCell::get)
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
        let archive = self
            .trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .ok_or(Error::InvalidSourcePath)?;
        let mut paths = archive.paths.borrow_mut();
        let index = match paths.get(path) {
            Some(index) => *index,
            None => {
                if self.cached.get() >= self.path_limit {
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
        let (name, file) = self.slots[i].get().expect("admitted file");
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
        Ok(Some((name.as_ref(), file)))
    }

    fn admit(&self, tree: TreeId, name: String, contents: &[u8], import: bool) -> Result<usize> {
        // resolve() confines the canonical path to this archive. A symlink
        // can name entries that cannot be spelled as a Nix path literal.
        if name.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let mut canonical = self.canonical.borrow_mut();
        let i = canonical.len();
        let name: Rc<str> = name.into();
        let entry = match canonical.entry((tree, Rc::clone(&name))) {
            btree_map::Entry::Occupied(entry) => return Ok(*entry.get()),
            btree_map::Entry::Vacant(entry) => entry,
        };
        let slot = self.slots.get(i).ok_or(Error::Limit)?;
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
        let text =
            std::str::from_utf8(contents).map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
        self.bytes.set(left);
        if let Some(large) = overflow {
            large.slot.set(i).map_err(|_| Error::Limit)?;
        }
        slot.get_or_init(|| {
            (
                name,
                Source {
                    text: text.to_owned(),
                    expr: OnceCell::new(),
                },
            )
        });
        entry.insert(i);
        Ok(i)
    }
}

#[test]
fn only_verified_closures_get_the_larger_file_and_source_budgets() {
    use crate::archive::{ArchiveProfile, Limits};

    const CHUNK: usize = 256 * 1024;
    let chunk = vec![b' '; CHUNK];
    for (limits, files, chunks, paths) in [
        (ArchiveProfile::Standard.limits(), 128, 4, 256),
        (ArchiveProfile::Nixpkgs.limits(), 512, 24, 1024),
        (Limits::verified_closure(), 1408, 33, 2048),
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
        assert_eq!(slots.path_limit, paths);
        assert_eq!(slots.trees.len(), paths / 2);
        for i in 1..files {
            slots
                .admit(TreeId(i % 2), i.to_string(), b"1", true)
                .unwrap();
        }
        // A canonical hit remains valid when the last slot is full.
        // The same path in another tree needs a fresh slot.
        assert_eq!(slots.admit(TreeId(1), "1".into(), b"1", true), Ok(0));
        assert_eq!(
            slots.admit(TreeId(0), "1".into(), b"1", true),
            Err(Error::Limit)
        );

        let bytes = archives();
        for i in 0..chunks {
            bytes
                .admit(
                    TreeId(i % 2),
                    i.to_string(),
                    &chunk[usize::from(i == 0)..],
                    true,
                )
                .unwrap();
        }
        assert_eq!(
            bytes.admit(TreeId(0), "extra".into(), b"1", true),
            Err(Error::Limit)
        );
    }
}

#[test]
fn file_capacity_does_not_allow_unbounded_directory_lookups() {
    use crate::archive::Limits;
    use mise_pkg_store::source::{nar_from_files, nar_hash};

    // A directory import costs two lookup keys but only one file. Force
    // every slot with near-identical names, then try a new spelling of
    // an already admitted file. Its bytes do not grant a new lookup.
    const FILES: usize = 1407;
    const DIRS: usize = 2048 - FILES;
    let names = (0..FILES)
        .map(|i| format!("modules/module-{i:04}/default.nix"))
        .collect::<Vec<_>>();
    let nar = nar_from_files(
        names
            .iter()
            .map(|name| (name.as_str(), b"1".as_slice(), false)),
    )
    .unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &Limits::verified_closure()).unwrap();
    let files = bundle.archive.unwrap();
    for (i, name) in names.iter().enumerate() {
        let path = if i < DIRS {
            name.strip_suffix("/default.nix").unwrap()
        } else {
            name
        };
        assert_eq!(files.get(TreeId(0), path, true).unwrap().0, name);
    }
    assert!(matches!(
        files.get(TreeId(0), &format!("modules/module-{DIRS:04}"), true),
        Err(Error::Limit)
    ));
    assert!(files.get(TreeId(0), &names[DIRS], true).is_ok());
}
