use super::{Env, Eval, Fields, Frame, Head, Id, Thunk, validate};
use crate::bundle::{Bundle, TreeId};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::rc::Rc;

pub(super) struct Imports<'a> {
    pub(super) bundle: &'a Bundle<'a>,
    globals: Env<'a>,
    modules: BTreeMap<(TreeId, &'a str), Id>,
}

impl<'a> Imports<'a> {
    pub(super) fn new(bundle: &'a Bundle<'a>, globals: Env<'a>) -> Self {
        Self {
            bundle,
            globals,
            modules: BTreeMap::new(),
        }
    }

    pub(super) fn global_fields(&self) -> Result<&Rc<Fields<'a>>> {
        match &self.globals.frame {
            Frame::Shared(fields) => Ok(fields),
            _ => Err(Error::InvalidSourcePath),
        }
    }
}

impl<'a> Eval<'a> {
    pub(super) fn import(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        // Only an actual import of the exact archive token can use the
        // intrinsic. Never resolve strings, ambient search paths or files.
        #[cfg(feature = "verified-sources")]
        if let Thunk::Pending(crate::parse::Expr::FetchUrlPath, env) = self.heap[arg].clone()
            && self.archive_mode()
        {
            self.charge(128)?;
            if self.lexical("__findFile", &env)?.is_some()
                || self.lexical("__nixPath", &env)?.is_some()
            {
                return Err(Error::Unsupported("shadowed search path"));
            }
            return Ok(Head::Primitive(super::Primitive::FetchUrl));
        }
        let id = match self.force(arg, depth)? {
            Head::Path(literal) => {
                let (tree, path) = literal.target();
                self.module(tree, &path)?
            }
            Head::Raw(tree, _) => self.module(tree, "")?,
            Head::RawPath(tree, path) => self.module(tree, &path)?,
            #[cfg(feature = "verified-sources")]
            Head::String(text) if text.origin.is_some() => {
                let (tree, path) = self.lexical_source_path(&text)?.target();
                self.module(tree, &path)?
            }
            // Never interpret other text: load only a verified tree through
            // the ordinary confined module cache.
            #[cfg(feature = "verified-sources")]
            value => {
                let set = matches!(value, Head::Set(_));
                match self.archive_string_path(value, depth)? {
                    Some(literal) => {
                        let (tree, path) = literal.target();
                        self.module(tree, &path)?
                    }
                    None if set => {
                        return Err(Error::Unsupported("unverified archive input outPath"));
                    }
                    None => {
                        return Err(Error::Unsupported("import requires a relative path value"));
                    }
                }
            }
            #[cfg(not(feature = "verified-sources"))]
            _ => return Err(Error::Unsupported("import requires a relative path value")),
        };
        self.force(id, depth + 1)
    }

    pub(super) fn read_file(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        match self.force(arg, depth)? {
            Head::Path(literal) => {
                let (tree, path) = literal.target();
                self.read_text(tree, &path)
            }
            Head::RawPath(tree, path) => self.read_text(tree, &path),
            #[cfg(feature = "verified-sources")]
            Head::String(text) if text.origin.is_some() => {
                let (tree, path) = self.lexical_source_path(&text)?.target();
                self.read_text(tree, &path)
            }
            #[cfg(feature = "verified-sources")]
            value => match self.archive_string_path(value, depth)? {
                Some(literal) => {
                    let (tree, path) = literal.target();
                    self.read_text(tree, &path)
                }
                None => Err(Error::Unsupported("readFile requires a source path")),
            },
            #[cfg(not(feature = "verified-sources"))]
            _ => Err(Error::Unsupported("readFile requires a source path")),
        }
    }

    fn read_text(&mut self, tree: TreeId, path: &str) -> Result<Head<'a>> {
        self.charge(128 + path.len())?;
        let imports = self
            .imports
            .as_ref()
            .ok_or(Error::Unsupported("readFile"))?;
        let bundle = imports.bundle;
        let text = bundle.read(
            tree,
            path,
            #[cfg(feature = "verified-sources")]
            |source| self.index_manifest(source),
        )?;
        self.charge(text.len())?;
        if text.contains('\0') {
            return Err(Error::Unsupported("NUL in readFile"));
        }
        Ok(Head::String(text.into()))
    }

    pub(super) fn module(&mut self, tree: TreeId, path: &str) -> Result<Id> {
        self.charge(128 + path.len())?;
        let imports = self.imports.as_mut().ok_or(Error::Unsupported("import"))?;
        let (name, expr) = imports.bundle.load(tree, path)?;
        let key = (tree, name);
        if let Some(id) = imports.modules.get(&key) {
            return Ok(*id);
        }
        // Imported code starts with globals alone. Function arguments
        // are the only way to pass local bindings into the file.
        let names = imports
            .global_fields()?
            .iter()
            .map(|(name, _)| name.as_ref())
            .collect();
        validate(expr, &mut vec![names])?;
        // Publish the thunk before forcing it. Strict cycles hit Busy,
        // while a recursive set can expose other fields lazily.
        let id = self.heap.len();
        imports.modules.insert(key, id);
        self.heap
            .push(Thunk::Pending(expr, imports.globals.clone()));
        Ok(id)
    }
}

#[cfg(feature = "verified-sources")]
mod directory;
#[cfg(feature = "verified-sources")]
mod path;

#[cfg(test)]
mod tests;
