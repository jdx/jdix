use super::{Eval, Head, Id, Thunk};
use crate::eval::StringBuffer;
use crate::{Error, Result};
use mise_pkg_store::source::Entry;
use std::io::{self, ErrorKind};

impl<'a> Eval<'a> {
    pub(in crate::eval) fn archive_path(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(Error::Type("attribute set for builtins.path"));
        };
        let mut name = None;
        let mut literal = None;
        let mut filter = None;
        let mut plain_file = false;
        for (key, id) in args.iter() {
            self.charge(64 + key.len())?;
            match key.as_ref() {
                "name" => {
                    let Head::String(text) = self.force(*id, depth)? else {
                        return Err(Error::Type("plain name for builtins.path"));
                    };
                    if !text.is_empty() {
                        name = Some(text);
                    }
                }
                "path" => {
                    let path = match self.force(*id, depth)? {
                        Head::Path(path) => path,
                        // LLVM patch lists in nixpkgs construct names with
                        // toString and interpolation. Accept only an exact
                        // file identity in the authenticated closure. Never
                        // issue a path value or import/read authority for it.
                        Head::String(text) if self.identities.records.is_some() => {
                            self.charge(128 + text.len())?;
                            let (tree, path) = self
                                .archive_tree_of(&text)
                                .ok_or(Error::InvalidSourcePath)?;
                            plain_file = true;
                            crate::bundle::SourcePath::archive_entry(tree, path)?.into()
                        }
                        value => self
                            .archive_string_path(value, depth)?
                            .ok_or(Error::Type("archive path for builtins.path"))?,
                    };
                    literal = Some(path);
                }
                "filter" => {
                    let value = self.force(*id, depth)?;
                    match &value {
                        Head::Closure(..) | Head::Primitive(_) => {}
                        Head::Set(fields) if self.lookup(fields, "__functor")?.is_some() => {}
                        _ => return Err(Error::Type("function for builtins.path filter")),
                    }
                    filter = Some(value);
                }
                "recursive" => match self.force(*id, depth)? {
                    Head::Bool(true) => {}
                    Head::Bool(false) => return Err(Error::Unsupported("flat path copy")),
                    _ => return Err(Error::Type("boolean recursive flag")),
                },
                "sha256" => return Err(Error::Unsupported("hashed path")),
                _ => return Err(Error::Unexpected(key.to_string())),
            }
        }
        let literal = literal.ok_or_else(|| Error::Missing("path".into()))?;
        self.charge(512 + literal.target_len())?;
        let (tree, path) = literal.target();
        let (source, root) = self.archive(tree)?;
        // The root has no relative basename. Nix uses the last component
        // of the logical source path, including its hash.
        let basename = if path.is_empty() { root } else { &path };
        let name = name
            .as_deref()
            .unwrap_or_else(|| basename.rsplit('/').next().unwrap());
        let mut charge = |bytes| {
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
        if plain_file {
            if filter.is_some() {
                return Err(Error::Unsupported("filter on a plain path string"));
            }
            let (resolved, entry) = source
                .resolve_metered(&path, false, &mut charge)
                .map_err(source_error)?;
            if resolved != path || !matches!(entry, Entry::Regular { .. }) {
                return Err(Error::InvalidSourcePath);
            }
        }
        let copied = if let Some(filter) = filter {
            let (resolved, entry) = source
                .resolve_metered(&path, true, charge)
                .map_err(source_error)?;
            self.charge(256 + name.len())?;
            if let Entry::Regular { contents, .. } = entry {
                // A regular root is always included without a filter call.
                self.charge(2 * contents.len())?;
            }
            let (copied, nar) = source
                .filtered_path(&resolved, name, |child, entry, leaf_bytes| {
                    self.keep_path(&filter, root, child, entry, leaf_bytes, depth)
                        .map_err(io::Error::other)
                })
                .map_err(source_error)?;
            if self.identities.records.is_some() {
                self.identities
                    .generated_sources
                    .insert(copied.clone(), nar);
            }
            copied
        } else {
            source
                .named_path_metered(&path, name, charge)
                .map_err(source_error)?
        };
        let mut output = StringBuffer::default();
        output
            .context
            .entry(copied.as_str().into())
            .or_default()
            .path = true;
        output.text = copied;
        Ok(output.finish())
    }

    fn keep_path(
        &mut self,
        filter: &Head<'a>,
        root: &str,
        child: &[u8],
        entry: &Entry<'_>,
        leaf_bytes: usize,
        depth: usize,
    ) -> Result<bool> {
        self.charge(384 + root.len() + 2 * child.len())?;
        let child = std::str::from_utf8(child)
            .map_err(|_| Error::Unsupported("non-UTF-8 path filter entry"))?;
        let kind = match entry {
            Entry::Directory => "directory",
            Entry::Regular { .. } => "regular",
            Entry::Symlink { .. } => "symlink",
        };
        let path = self.push(Thunk::Done(Head::String(format!("{root}/{child}").into())));
        let kind = self.push(Thunk::Done(Head::String(kind.into())));
        let step = self.apply(filter.clone(), path, depth + 1)?;
        let Head::Bool(keep) = self.apply(step, kind, depth + 1)? else {
            return Err(Error::Type("boolean path filter result"));
        };
        if keep {
            self.charge(2 * leaf_bytes)?;
        }
        Ok(keep)
    }
}
