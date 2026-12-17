use super::{Env, Eval, Head, Id, Thunk, validate};
use crate::bundle::{Bundle, TreeId};
use crate::{Error, Result};
use std::collections::BTreeMap;

pub(super) struct Imports<'a> {
    bundle: &'a Bundle<'a>,
    globals: Env<'a>,
    modules: BTreeMap<(TreeId, &'a str), Id>,
}

impl<'a> Imports<'a> {
    #[cfg(feature = "verified-sources")]
    pub(super) fn archive_root(&self) -> Option<&'a str> {
        self.bundle.archive_root()
    }

    pub(super) fn new(bundle: &'a Bundle<'a>, globals: Env<'a>) -> Self {
        Self {
            bundle,
            globals,
            modules: BTreeMap::new(),
        }
    }
}

impl<'a> Eval<'a> {
    pub(super) fn import(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        // Only an actual import of the exact archive token can use the
        // intrinsic. Never resolve strings, ambient search paths or files.
        #[cfg(feature = "verified-sources")]
        if let Thunk::Pending(crate::parse::Expr::FetchUrlPath, env) = self.heap[arg].clone()
            && self.archive_source().is_some()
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
            #[cfg(feature = "verified-sources")]
            Head::Set(fields) if self.archive_source().is_some() => {
                self.import_input(&fields, depth + 1)?
            }
            Head::Raw(tree, _) => self.module(tree, "")?,
            Head::RawPath(tree, path) => self.module(tree, &path)?,
            _ => return Err(Error::Unsupported("import requires a relative path value")),
        };
        self.force(id, depth + 1)
    }

    #[cfg(feature = "verified-sources")]
    fn import_input(&mut self, fields: &super::Fields<'a>, depth: usize) -> Result<Id> {
        use crate::bundle::ROOT_TREE;
        // Nix gives a custom coercion hook precedence over outPath. Don't
        // silently skip one or use its string result as a path.
        if self.lookup(fields, "__toString")?.is_some() {
            return Err(Error::Unsupported("custom import coercion"));
        }
        let id = self
            .lookup(fields, "outPath")?
            .ok_or(Error::Unsupported("import requires a relative path value"))?;
        let authenticated = match self.force(id, depth)? {
            Head::Path(literal) => {
                self.charge(128 + literal.target_len())?;
                let (tree, path) = literal.target();
                tree == ROOT_TREE && path.is_empty()
            }
            Head::ContextString(text, context) => {
                self.charge(128 + text.len())?;
                let root = self
                    .imports
                    .as_ref()
                    .and_then(Imports::archive_root)
                    .ok_or(Error::InvalidSourcePath)?;
                text.as_ref() == root
                    && context.len() == 1
                    && context.get(root).is_some_and(|deps| deps.archive_root_copy)
            }
            _ => false,
        };
        if !authenticated {
            return Err(Error::Unsupported("unverified archive input outPath"));
        }
        // Never interpret the rendered text. Load only the already
        // verified root through the ordinary confined module cache.
        self.module(ROOT_TREE, "")
    }

    pub(super) fn read_file(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        match self.force(arg, depth)? {
            Head::Path(literal) => {
                let (tree, path) = literal.target();
                self.read_text(tree, &path)
            }
            Head::RawPath(tree, path) => self.read_text(tree, &path),
            _ => Err(Error::Unsupported("readFile requires a source path")),
        }
    }

    fn read_text(&mut self, tree: TreeId, path: &str) -> Result<Head<'a>> {
        self.charge(128 + path.len())?;
        let imports = self
            .imports
            .as_ref()
            .ok_or(Error::Unsupported("readFile"))?;
        let text = imports.bundle.read(tree, path)?;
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
        let globals = imports.globals.clone();
        let names = globals
            .fields
            .iter()
            .map(|(name, _)| name.as_ref())
            .collect();
        validate(expr, &mut vec![names])?;
        // Publish the thunk before forcing it. Strict cycles hit Busy,
        // while a recursive set can expose other fields lazily.
        let id = self.heap.len();
        imports.modules.insert(key, id);
        self.heap.push(Thunk::Pending(expr, globals));
        Ok(id)
    }
}

#[cfg(feature = "verified-sources")]
mod directory;
#[cfg(feature = "verified-sources")]
mod path;

#[cfg(test)]
mod tests;
