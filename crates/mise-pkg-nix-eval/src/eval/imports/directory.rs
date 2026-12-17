use super::{Eval, Head, Id, Thunk};
use crate::bundle::ROOT_TREE;
use crate::eval::{Fields, Primitive};
use crate::{Error, Result};
use mise_pkg_store::source::{Entry, LargeSource};
use std::io::ErrorKind;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn archive_source(&self) -> Option<&'a LargeSource<'a>> {
        self.imports.as_ref()?.bundle.archive_source()
    }

    pub(in crate::eval) fn archive_query(
        &mut self,
        op: Primitive,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let literal = match self.force(arg, depth)? {
            Head::Path(literal) => literal,
            Head::String(text) if matches!(op, Primitive::PathExists) && text.starts_with('/') => {
                return self.absent_outside_store(&text);
            }
            _ => return Err(Error::Unsupported("expected an archive path")),
        };
        self.charge(128 + literal.target_len())?;
        let (tree, path) = literal.target();
        if tree != ROOT_TREE {
            return Err(Error::InvalidSourcePath);
        }
        let source = self.archive_source().ok_or(Error::InvalidSourcePath)?;
        // pathExists checks the final directory entry, including a dangling
        // symlink. readDir follows only confined links to the directory.
        let listing = matches!(op, Primitive::ReadDir);
        let resolved = source.resolve_metered(&path, listing, |bytes| {
            self.charge(32 + bytes)
                .map_err(|_| ErrorKind::QuotaExceeded.into())
        });
        let dir = match resolved {
            Ok(_) if !listing => return Ok(Head::Bool(true)),
            Ok((name, Entry::Directory)) => name,
            Ok(_) => return Err(Error::Type("directory for readDir")),
            Err(err) => {
                return match err.kind() {
                    ErrorKind::NotFound | ErrorKind::NotADirectory if !listing => {
                        Ok(Head::Bool(false))
                    }
                    ErrorKind::NotFound => Err(Error::MissingSource(path)),
                    ErrorKind::QuotaExceeded => Err(Error::Limit),
                    _ => Err(Error::InvalidSourcePath),
                };
            }
        };
        // Reopening this canonical directory walks its prefixes without
        // following links. The iterator skips entire descendant subtrees.
        self.charge((dir.len() + 32) * (dir.split('/').count() + 1))?;
        let children = source
            .read_dir(&dir)
            .map_err(|_| Error::InvalidSourcePath)?;
        let mut fields = Fields::new();
        for (name, child) in children {
            self.charge(192 + dir.len() + 2 * name.len())?;
            let key = std::str::from_utf8(name)
                .map_err(|_| Error::Unsupported("non-UTF-8 directory entry"))?;
            let kind = match child {
                Entry::Directory => "directory",
                Entry::Regular { .. } => "regular",
                Entry::Symlink { .. } => "symlink",
            };
            // The store supplies unique names in byte order.
            let id = self.push(Thunk::Done(Head::String(kind.into())));
            fields.push((key.into(), id));
        }
        Ok(Head::Set(Rc::new(fields)))
    }

    // Pure evaluation denies access to absolute paths outside its inputs,
    // and pathExists reports a denied path as missing. Never consult the
    // host. Answering for the store, its parents or the archive would need
    // real lookups, so those strings stay unsupported. Plain strings only:
    // a string with context is rejected before this point.
    fn absent_outside_store(&mut self, text: &str) -> Result<Head<'a>> {
        self.charge(128 + text.len())?;
        // Resolve . and .. lexically, as Nix does for a path string.
        let mut parts = Vec::new();
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => parts.push(part),
            }
        }
        if parts
            .iter()
            .zip(["nix", "store"])
            .all(|(part, store)| *part == store)
        {
            return Err(Error::Unsupported("pathExists on a store path string"));
        }
        Ok(Head::Bool(false))
    }
}
