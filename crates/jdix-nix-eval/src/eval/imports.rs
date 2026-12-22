use super::{Env, Eval, Fields, Frame, Head, Id, Thunk, validate};
use crate::bundle::{Bundle, TreeId};
use crate::{Error, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::rc::Rc;

pub(super) struct Imports<'a> {
    pub(super) bundle: &'a Bundle<'a>,
    globals: Env<'a>,
    modules: BTreeMap<(TreeId, &'a str), Id>,
}

struct SourceFile<'b> {
    bytes: Cow<'b, [u8]>,
    #[cfg(feature = "verified-sources")]
    references: References,
}

// Where to find the store paths that can become the text's string context.
#[cfg(feature = "verified-sources")]
enum References {
    Tree(TreeId),
    Object(std::collections::BTreeSet<String>),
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
        let SourceFile {
            bytes,
            #[cfg(feature = "verified-sources")]
            references,
        } = self.source_file(arg, depth, "readFile requires a source path")?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
        if text.contains('\0') {
            return Err(Error::Unsupported("NUL in readFile"));
        }
        let text: Rc<str> = text.into();
        drop(bytes);
        #[cfg(feature = "verified-sources")]
        {
            let context = self.read_file_context(references, &text)?;
            Ok(super::context::contextual(text, context))
        }
        #[cfg(not(feature = "verified-sources"))]
        Ok(Head::String(text.into()))
    }

    #[cfg(feature = "verified-sources")]
    fn read_file_context(
        &mut self,
        references: References,
        text: &str,
    ) -> Result<super::context::Context> {
        let none = super::context::Context::new();
        let Some(bundle) = self.imports.as_ref().map(|imports| imports.bundle) else {
            return Ok(none);
        };
        let (object, hashes);
        let by_hash = match references {
            References::Tree(tree) => match bundle.archive_references(tree) {
                Some(by_hash) => by_hash,
                None => return Ok(none),
            },
            References::Object(references) => {
                object = references;
                hashes = crate::verified::import::reference_hashes(&object);
                &hashes
            }
        };
        let bytes = text.as_bytes();
        self.charge(by_hash.len() * 64 + bytes.len())?;
        let mut found = std::collections::BTreeSet::new();
        let mut run = 0usize;
        for (end, &byte) in bytes.iter().enumerate() {
            run = if crate::verified::import::is_nix32_byte(byte) {
                run + 1
            } else {
                0
            };
            if run >= 32 {
                let window: [u8; 32] = bytes[end + 1 - 32..=end].try_into().unwrap();
                if let Some(&path) = by_hash.get(&window) {
                    found.insert(path);
                }
            }
        }
        let mut context = none;
        for path in found {
            self.charge_insert(path, context.len())?;
            context.dependencies(path.into()).path = true;
        }
        Ok(context)
    }

    pub(super) fn source_bytes(
        &mut self,
        arg: Id,
        depth: usize,
        invalid: &'static str,
    ) -> Result<Cow<'_, [u8]>> {
        Ok(self.source_file(arg, depth, invalid)?.bytes)
    }

    fn source_file(
        &mut self,
        arg: Id,
        depth: usize,
        invalid: &'static str,
    ) -> Result<SourceFile<'_>> {
        let (tree, path) = match self.force(arg, depth)? {
            Head::Path(literal) => literal.target(),
            Head::RawPath(tree, path) => (tree, path.to_string()),
            #[cfg(feature = "verified-sources")]
            Head::String(text) if text.origin.is_some() => {
                self.lexical_source_path(&text)?.target()
            }
            #[cfg(feature = "verified-sources")]
            value => match self.archive_string_path(value.clone(), depth)? {
                Some(literal) => literal.target(),
                None => {
                    let text = match &value {
                        Head::String(text) => &**text,
                        Head::ContextString(text, context) if context.names_only_paths() => text,
                        _ => return Err(Error::Unsupported(invalid)),
                    };
                    let Some(at) = self.closure_text(text)? else {
                        return Err(Error::Unsupported(invalid));
                    };
                    return self.closure_file(&at);
                }
            },
            #[cfg(not(feature = "verified-sources"))]
            _ => return Err(Error::Unsupported(invalid)),
        };
        self.charge(128 + path.len())?;
        let imports = self.imports.as_ref().ok_or(Error::Unsupported(invalid))?;
        let bundle = imports.bundle;
        let bytes = bundle.read(
            tree,
            &path,
            #[cfg(feature = "verified-sources")]
            |source| self.index_manifest(source),
        );
        #[cfg(feature = "verified-sources")]
        if matches!(bytes, Err(Error::InvalidSourcePath))
            && let Some(at) = self.closure_link(tree, &path)
        {
            return self.closure_file(&at);
        }
        let bytes = bytes?;
        self.charge(bytes.len())?;
        Ok(SourceFile {
            bytes: bytes.into(),
            #[cfg(feature = "verified-sources")]
            references: References::Tree(tree),
        })
    }

    #[cfg(feature = "verified-sources")]
    /// Supply an additional expression that runs with the globals alone,
    /// as an imported file does.
    pub(super) fn extra_expression(&mut self, expr: &'a crate::parse::Expr) -> Result<Id> {
        let imports = self.imports.as_ref().ok_or(Error::Unsupported("import"))?;
        let names = imports
            .global_fields()?
            .iter()
            .filter_map(|(name, _)| name.as_str())
            .collect();
        validate(expr, &mut vec![names])?;
        let globals = imports.globals.clone();
        Ok(self.push(Thunk::Pending(expr, globals)))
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
            .filter_map(|(name, _)| name.as_str())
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
mod closure;
#[cfg(feature = "verified-sources")]
mod directory;
#[cfg(feature = "verified-sources")]
mod path;

#[cfg(test)]
mod tests;
