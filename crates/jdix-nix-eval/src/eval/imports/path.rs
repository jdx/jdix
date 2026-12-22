use super::{Eval, Head, Id, Thunk};
use crate::bundle::SourcePath;
use crate::eval::context::{ArchiveCopy, FilteredCopy};
use crate::eval::{Plain, StringBuffer};
use crate::{Error, Result};
use jdix_store::source::Entry;
use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn archive_path(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        todo!()
    }

    pub(in crate::eval) fn filter_source(
        &mut self,
        filter: Id,
        path: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        todo!()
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

    fn source_filter(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        todo!()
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
                ErrorKind::NotFound => Error::MissingSource(path.to_string()),
                _ => Error::InvalidSourcePath,
            }
        };
        let mut filtered = None;
        let mut named = None;
        let copied = if let Some(filter) = filter {
            todo!()
        } else {
            let copied = source
                .named_path_metered(&path, name, charge)
                .map_err(source_error)?;
            let view = self
                .imports
                .as_ref()
                .and_then(|i| i.bundle.filtered_copy(tree));
            if let Some(view) = view {
                // A plain copy of a filtered copy has the same contents, so
                // the same decisions rebuild it. Only its root and its
                // regular files can be copied; its subdirectories keep no
                // archive bytes.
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
