use super::{Eval, Head, Id};
use crate::bundle::ROOT_TREE;
use crate::eval::StringBuffer;
use crate::{Error, Result};
use std::io::ErrorKind;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn archive_path(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(Error::Type("attribute set for builtins.path"));
        };
        let mut name = None;
        let mut literal = None;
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
                    let Head::Path(path) = self.force(*id, depth)? else {
                        return Err(Error::Type("archive path for builtins.path"));
                    };
                    literal = Some(path);
                }
                "recursive" => match self.force(*id, depth)? {
                    Head::Bool(true) => {}
                    Head::Bool(false) => return Err(Error::Unsupported("flat path copy")),
                    _ => return Err(Error::Type("boolean recursive flag")),
                },
                "sha256" | "filter" => return Err(Error::Unsupported("filtered or hashed path")),
                _ => return Err(Error::Unexpected(key.to_string())),
            }
        }
        let literal = literal.ok_or_else(|| Error::Missing("path".into()))?;
        self.charge(512 + literal.target_len())?;
        let (tree, path) = literal.target();
        if tree != ROOT_TREE {
            return Err(Error::InvalidSourcePath);
        }

        let source = self.archive_source().ok_or(Error::InvalidSourcePath)?;
        // The root has no relative basename. Nix uses the last component
        // of the logical source path, including its hash.
        let basename = if path.is_empty() {
            self.imports
                .as_ref()
                .and_then(|i| i.archive_root())
                .ok_or(Error::InvalidSourcePath)?
        } else {
            &path
        };
        let name = name
            .as_deref()
            .unwrap_or_else(|| basename.rsplit('/').next().unwrap());
        let charge = |bytes| {
            self.charge(bytes + 32)
                .map_err(|_| ErrorKind::QuotaExceeded.into())
        };
        // A final symlink keeps its own basename but contributes the
        // referred node's contents, unlike string interpolation.
        let copied = source
            .named_path_metered(&path, name, charge)
            .map_err(|err| match err.kind() {
                ErrorKind::QuotaExceeded => Error::Limit,
                ErrorKind::NotFound => Error::MissingSource(path),
                _ => Error::InvalidSourcePath,
            })?;
        let mut output = StringBuffer::default();
        output
            .context
            .entry(copied.as_str().into())
            .or_default()
            .path = true;
        output.text = copied;
        Ok(output.finish())
    }
}
