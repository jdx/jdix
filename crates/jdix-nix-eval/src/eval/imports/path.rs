use super::directory::entry_kind;
use super::{Eval, Head, Id, Thunk};
use crate::bundle::{SourcePath, TreeId};
use crate::eval::context::{ArchiveCopy, FilteredCopy};
use crate::eval::{Plain, StringBuffer};
use crate::{Error, Result};
use jdix_store::source::Entry;
use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn archive_path(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(Error::Type("attribute set argument to builtins.path"));
        };
        // Nix processes these three first, wherever they are written, and
        // the remaining attributes before it looks at the source.
        let name = match self.lookup(&args, "name")? {
            Some(id) => Some(
                self.force(id, depth)?
                    .plain_string("context-free name for builtins.path")?,
            ),
            None => None,
        };
        let filter = self.lookup(&args, "filter")?;
        let path = match self.lookup(&args, "path")? {
            Some(id) => Some(self.source_argument(id, depth, filter.is_some())?),
            None => None,
        };
        let filter = match filter {
            Some(id) => Some(self.source_filter(id, depth)?),
            None => None,
        };
        for (key, id) in args.iter() {
            self.charge(64 + key.len())?;
            match key.as_str() {
                Some("name" | "path" | "filter") => {}
                Some("recursive") => match self.force(*id, depth)? {
                    Head::Bool(true) => {}
                    Head::Bool(false) => return Err(Error::Unsupported("flat builtins.path")),
                    _ => return Err(Error::Type("boolean recursive for builtins.path")),
                },
                Some("sha256") => return Err(Error::Unsupported("sha256 for builtins.path")),
                _ => return Err(Error::Unexpected(key.to_string())),
            }
        }
        let path = path.ok_or_else(|| Error::Missing("path".into()))?;
        // An empty name selects the default, as if it were absent.
        let name = name.as_deref().filter(|name| !name.is_empty());
        self.copy_archive_path(&path, name, filter, depth)
    }

    pub(in crate::eval) fn filter_source(
        &mut self,
        filter: Id,
        path: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let path = self.source_argument(path, depth, true)?;
        let filter = self.source_filter(filter, depth)?;
        self.copy_archive_path(&path, None, Some(filter), depth)
    }

    fn source_argument(&mut self, id: Id, depth: usize, filtered: bool) -> Result<Rc<SourcePath>> {
        match self.force(id, depth)? {
            Head::Path(path) => Ok(path),
            // LLVM patch lists in nixpkgs use toString and interpolation.
            // Permit only hashing an exact file in a verified closure.
            // Neither filtering API may use plain strings to walk a tree.
            Head::String(text) if !filtered && self.identities.records.is_some() => {
                self.charge(128 + text.len())?;
                // Public archive strings can extend a filename as well as a
                // directory. Generated trees are hidden from archive_tree_of
                // and still require the original evaluator-issued capability.
                let literal = if let Some((tree, path)) = self.archive_tree_of(&text) {
                    Rc::new(SourcePath::archive_entry(tree, path)?)
                } else {
                    self.lexical_source_path(&text)?
                };
                let (tree, path) = literal.target();
                let source = self.archive_source(tree)?;
                let (resolved, entry) = source
                    .resolve_metered(&path, false, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })
                    .map_err(|err| match err.kind() {
                        ErrorKind::QuotaExceeded => Error::Limit,
                        _ => Error::InvalidSourcePath,
                    })?;
                if resolved != path || !matches!(entry, Entry::Regular { .. }) {
                    return Err(Error::InvalidSourcePath);
                }
                Ok(literal)
            }
            value => self
                .archive_string_path(value, depth)?
                .ok_or(Error::Type("verified archive path")),
        }
    }

    // Checked even if the filter is never called, as for a regular file.
    fn source_filter(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        self.list_function(id, depth, "function to filter a source path")
    }

    /// Ask a path filter about one entry below the copied root. `child` is
    /// its canonical archive path.
    fn filter_accepts(
        &mut self,
        filter: &Head<'a>,
        tree: TreeId,
        child: &[u8],
        entry: &Entry<'_>,
        depth: usize,
    ) -> Result<bool> {
        let child = std::str::from_utf8(child)
            .map_err(|_| Error::Unsupported("non-UTF-8 name in a filtered source"))?;
        let (source, root) = self.archive_unobserved(tree)?;
        // Up to three thunks, the text and its origin.
        self.charge(3 * 128 + root.len() + 2 * child.len())?;
        // A few valid names, such as `a:b`, cannot be opened by path. The
        // filter still sees their text, but reading one fails.
        let origin = SourcePath::archive_entry(tree, child).ok().map(Rc::new);
        let text = format!("{root}/{child}").into();
        let mut path = self.push(Thunk::Done(Head::String(Plain { text, origin })));
        if source.is_traced() {
            // The store path depends on every node of the tree. Record that
            // only if the filter looks at it.
            path = self.push(Thunk::Observed {
                tree,
                value: path,
                metadata: false,
            });
        }
        let kind = self.push(Thunk::Done(Head::String(entry_kind(entry).into())));
        let partial = self.apply(filter.clone(), path, depth + 1)?;
        match self.apply(partial, kind, depth + 1)? {
            Head::Bool(keep) => Ok(keep),
            _ => Err(Error::Type("boolean source filter result")),
        }
    }

    fn copy_archive_path(
        &mut self,
        literal: &SourcePath,
        name: Option<&str>,
        filter: Option<Head<'a>>,
        depth: usize,
    ) -> Result<Head<'a>> {
        self.charge(512 + literal.target_len())?;
        let (tree, path) = literal.target();
        // The root has no relative basename. Nix uses the last component
        // of the logical source path, including its hash. A filter can
        // leave out files that hash, so that name exposes the identity.
        let (source, root) = if path.is_empty() && name.is_none() {
            self.archive(tree)?
        } else {
            self.archive_unobserved(tree)?
        };
        let basename = if path.is_empty() { root } else { &path };
        let name = name.unwrap_or_else(|| basename.rsplit('/').next().unwrap());
        let charge = |bytes| {
            self.charge(bytes + 32)
                .map_err(|_| ErrorKind::QuotaExceeded.into())
        };
        // A final symlink keeps its own basename but contributes the
        // referred node's contents, unlike string interpolation.
        let source_error = |err: io::Error| {
            if let Some(error) = err
                .get_ref()
                .and_then(|error| error.downcast_ref::<Error>())
            {
                return error.clone();
            }
            match err.kind() {
                ErrorKind::QuotaExceeded => Error::Limit,
                ErrorKind::NotFound => {
                    source.record_missing(&path);
                    Error::MissingSource(path.to_string())
                }
                _ => Error::InvalidSourcePath,
            }
        };
        let mut filtered = None;
        let mut named = None;
        let copied = if let Some(filter) = filter {
            let (resolved, entry) = source
                .resolve_metered(&path, true, charge)
                .map_err(source_error)?;
            // The walk looks up the canonical path again. A regular root is
            // copied without a filter call, so pay for its contents here.
            let contents = match entry {
                Entry::Regular { contents, .. } => contents.len(),
                _ => 0,
            };
            let lookups = resolved.split('/').count() + 1;
            self.charge(name.len() + contents + (resolved.len() + 32) * lookups)?;
            let mut kept = BTreeSet::new();
            let (copied, digest, nar_size) = source
                .filtered_digest(&resolved, name, |child, entry, size| {
                    // Wrap the error so that it leaves the walk unchanged.
                    let keep = self
                        .filter_accepts(&filter, tree, child, entry, depth)
                        .map_err(io::Error::other)?;
                    if keep {
                        self.charge(128 + 2 * child.len() + size)
                            .map_err(io::Error::other)?;
                        kept.insert(child.into());
                    }
                    Ok(keep)
                })
                .map_err(source_error)?;
            // Nix parses a store object with this name as a derivation,
            // which rejects ordinary contents and every directory.
            if self.identities.records.is_some() && name.ends_with(".drv") {
                return Err(Error::Unsupported("filtered copy with a .drv name"));
            }
            let copy = Rc::new(FilteredCopy {
                tree,
                path: resolved,
                digest,
                nar_size,
                kept,
            });
            let directory = matches!(entry, Entry::Directory);
            if self.identities.records.is_some() {
                // This also pays for the archive the closure may rebuild.
                self.record_filtered_copy(&copied, &copy, name)?;
            } else if directory {
                self.charge(nar_size)?;
            }
            filtered = directory.then_some(copy);
            copied
        } else if let Some((copied, copy)) = self
            .copy_view_directory(tree, &path, true, name)
            .map_err(source_error)?
        {
            filtered = Some(copy);
            copied
        } else {
            let copied = source
                .named_path_metered(&path, name, |bytes| {
                    self.charge(bytes + 32)
                        .map_err(|_| ErrorKind::QuotaExceeded.into())
                })
                .map_err(source_error)?;
            let view = self
                .imports
                .as_ref()
                .and_then(|i| i.bundle.filtered_copy(tree));
            if let Some(view) = view {
                // A plain copy of a filtered copy has the same contents, so
                // the same decisions rebuild it. Its subdirectories were
                // copied above, which leaves its root and regular files.
                let (resolved, _) = source
                    .resolve_metered(&path, true, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })
                    .map_err(source_error)?;
                if resolved.is_empty() {
                    if self.identities.records.is_some() {
                        self.record_filtered_copy(&copied, &view, name)?;
                    }
                    filtered = Some(view);
                } else if self.identities.records.is_some() {
                    // A regular file keeps its own bytes in the view. The
                    // closure serializes it, metered, only if it is exported.
                    self.charge(128 + resolved.len())?;
                    let locked = self.imports.as_ref().is_some_and(|i| {
                        i.bundle.is_locked_input_tree(tree) && !i.bundle.is_import_tree(tree)
                    });
                    self.identities.record_copy(&copied, tree, resolved, locked);
                }
            } else if self.identities.records.is_some() {
                // builtins.path copies the target of a final link. Retain
                // that exact node until the reachable sources are known.
                let (resolved, entry) = source
                    .resolve_metered(&path, true, |bytes| {
                        self.charge(bytes + 32)
                            .map_err(|_| ErrorKind::QuotaExceeded.into())
                    })
                    .map_err(source_error)?;
                self.charge(128 + resolved.len() + name.len())?;
                if let Some(imports) = self.imports.as_ref() {
                    let imported = imports.bundle.is_import_tree(tree);
                    let input = imports.bundle.is_locked_input_tree(tree);
                    // Whole-root copies are planned from the snapshot itself,
                    // matching string coercion in `strings.rs`. Mounted
                    // subdirectories share `source == ROOT_TREE` but have
                    // `Storage::Directory`, so recopying their root must be
                    // exported too.
                    let local_subpath = imports.bundle.is_local_root_tree(tree)
                        && (!resolved.is_empty() || !imports.bundle.is_local_root_snapshot(tree));
                    if imported || input || local_subpath {
                        let locked = input && !imported;
                        self.identities
                            .record_copy(&copied, tree, resolved.clone(), locked);
                    }
                }
                // Nix reads a directory through the copy, as crane does with
                // `cleanCargoSource (craneLib.path ./.) + "/Cargo.lock"`.
                if matches!(entry, Entry::Directory) {
                    named = Some(ArchiveCopy::Named(
                        Rc::new(SourcePath::archive_entry(tree, &resolved)?),
                        name.into(),
                    ));
                }
            }
            copied
        };
        let mut output = StringBuffer::default();
        let deps = output.context.dependencies(copied.as_str().into());
        deps.path = true;
        deps.archive_copy = filtered.map(ArchiveCopy::Filtered).or(named);
        output.text = copied;
        Ok(output.finish())
    }
}

impl Eval<'_> {
    /// Copy a directory below the root of a filtered view, as Nix copies
    /// any directory inside a store path. The view keeps no archive bytes
    /// for it, so serialize the retained entries again, as a filter that
    /// accepts all of them would. The result reaches only those entries.
    /// Return `None` for any other tree or path, which can be copied whole.
    pub(in crate::eval) fn copy_view_directory(
        &mut self,
        tree: crate::bundle::TreeId,
        path: &str,
        follow_final: bool,
        name: &str,
    ) -> io::Result<Option<(String, Rc<FilteredCopy>)>> {
        let over = |_| io::Error::from(ErrorKind::QuotaExceeded);
        let is_view = self
            .imports
            .as_ref()
            .is_some_and(|i| i.bundle.filtered_copy(tree).is_some());
        if !is_view || path.is_empty() {
            return Ok(None);
        }
        let source = self.archive_source(tree).map_err(io::Error::other)?;
        let (resolved, entry) = source.resolve_metered(path, follow_final, |bytes| {
            self.charge(bytes + 32).map_err(over)
        })?;
        if resolved.is_empty() || !matches!(entry, Entry::Directory) {
            return Ok(None);
        }
        self.charge(256 + name.len()).map_err(over)?;
        let mut kept = BTreeSet::new();
        let (copied, digest, nar_size) =
            source.filtered_digest(&resolved, name, |child, _, leaf_bytes| {
                // Charge an entry before hashing its bytes.
                self.charge(384 + 2 * child.len() + 2 * leaf_bytes)
                    .map_err(over)?;
                kept.insert(Box::from(child));
                Ok(true)
            })?;
        // The closure may rebuild the archive.
        self.charge(nar_size).map_err(over)?;
        let copy = Rc::new(FilteredCopy {
            tree,
            path: resolved,
            digest,
            nar_size,
            kept,
        });
        if self.identities.records.is_some() {
            self.identities
                .filtered_copies
                .entry(copied.clone())
                .or_insert_with(|| (copy.clone(), name.to_owned()));
        }
        Ok(Some((copied, copy)))
    }

    /// Record a renamed copy of a filtered view for the closure to rebuild.
    /// Its digest is cached, so charge the archive the closure will build
    /// now, once for each new store path.
    pub(in crate::eval) fn record_filtered_copy(
        &mut self,
        copied: &str,
        view: &Rc<FilteredCopy>,
        name: &str,
    ) -> Result<()> {
        if self.identities.filtered_copies.contains_key(copied) {
            return Ok(());
        }
        self.charge(view.nar_size + copied.len())?;
        self.identities
            .filtered_copies
            .insert(copied.to_owned(), (view.clone(), name.to_owned()));
        Ok(())
    }
}
