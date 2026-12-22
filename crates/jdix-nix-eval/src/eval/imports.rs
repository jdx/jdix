use super::context::{Context, contextual};
use super::{Env, Eval, Fields, Frame, Head, Id, Thunk, validate};
use crate::bundle::{Bundle, TreeId};
use crate::{Error, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::rc::Rc;

// Nix resolves these through the lexical scope when a file uses `-`, `<`, `*`,
// `/` or `<name>`. This evaluator does not, so a scope must not define them.
const SYNTAX_NAMES: [&str; 6] = [
    "__div",
    "__findFile",
    "__lessThan",
    "__mul",
    "__nixPath",
    "__sub",
];

pub(super) struct Imports<'a> {
    pub(super) bundle: &'a Bundle<'a>,
    globals: Env<'a>,
    modules: BTreeMap<(TreeId, &'a str), Id>,
}

struct SourceFile<'b> {
    bytes: Cow<'b, [u8]>,
    origin: FileOrigin,
}

// What holds a source file, and with it the references its text can mention.
enum FileOrigin {
    Tree(TreeId),
    /// An object of an imported output's closure, with its references.
    #[cfg(feature = "verified-sources")]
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
            let globals = self
                .imports
                .as_ref()
                .ok_or(Error::InvalidSourcePath)?
                .global_fields()?
                .clone();
            for name in ["__findFile", "__nixPath"] {
                let visible = self.lexical(name, &env)?.map(|(_, id)| id);
                if visible != self.lookup(&globals, name)? {
                    return Err(Error::Unsupported("shadowed search path"));
                }
            }
            return Ok(Head::Primitive(super::Primitive::FetchUrl));
        }
        let (tree, path) = self.import_target(arg, depth)?;
        let id = self.module(tree, &path)?;
        self.force(id, depth + 1)
    }

    /// `scopedImport scope file`: evaluate the file with the names of `scope`
    /// between its own bindings and the globals. As in Nix, a file that it
    /// imports in turn sees the globals alone, and each call evaluates anew.
    pub(super) fn scoped_import(&mut self, scope: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let (tree, path) = self.import_target(arg, depth)?;
        // Nix demands the set, even for a file that never uses it. Its fields
        // stay lazy.
        let fields = self.ordinary_fields(scope, depth)?;
        for name in SYNTAX_NAMES {
            if self.lookup(&fields, name)?.is_some() {
                return Err(Error::Unsupported(
                    "scopedImport scope that redefines operators or search paths",
                ));
            }
        }
        let imports = self.imports.as_ref().ok_or(Error::Unsupported("import"))?;
        let (bundle, globals) = (imports.bundle, imports.globals.clone());
        let global_fields = imports.global_fields()?.clone();
        self.charge(128 + path.len() + 32 * (fields.len() + global_fields.len()))?;
        for (name, _) in fields.iter() {
            self.charge(name.len())?;
        }
        let (_, expr, bytes) = bundle.load_sized(tree, &path)?;
        // Parsing is shared, but every call checks the names in the file.
        self.charge(bytes)?;
        let names = [&global_fields, &fields].map(|fields| {
            fields
                .iter()
                .filter_map(|(name, _)| name.as_str())
                .collect()
        });
        validate(expr, &mut names.into())?;
        let env = globals.extend(Frame::Import(fields.clone()));
        let id = self.push(Thunk::Pending(expr, env));
        self.force(id, depth + 1)
    }

    /// The verified tree and the path in it that an import names.
    fn import_target(&mut self, arg: Id, depth: usize) -> Result<(TreeId, String)> {
        Ok(match self.force(arg, depth)? {
            Head::Path(literal) => literal.target(),
            Head::Raw(tree, _) => (tree, String::new()),
            Head::RawPath(tree, path) => (tree, path.to_string()),
            #[cfg(feature = "verified-sources")]
            Head::String(text) if text.origin.is_some() => {
                self.lexical_source_path(&text)?.target()
            }
            // Never interpret other text: load only a verified tree through
            // the ordinary confined module cache.
            #[cfg(feature = "verified-sources")]
            value => {
                let set = matches!(value, Head::Set(_));
                match self.archive_string_path(value, depth)? {
                    Some(literal) => literal.target(),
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
        })
    }

    pub(super) fn read_file(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let SourceFile { bytes, origin } =
            self.source_file(arg, depth, "readFile requires a source path")?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
        if text.contains('\0') {
            return Err(Error::Unsupported("NUL in readFile"));
        }
        let text: Rc<str> = text.into();
        drop(bytes);
        let context = self.mentioned_references(origin, &text)?;
        Ok(contextual(text, context))
    }

    // The text of an imported output depends on the references it mentions,
    // but not on the output itself. They come from the output's record, so
    // no text can name a dependency that the output does not have. The tree
    // holds the file after its links, however the path was spelled.
    #[cfg(feature = "verified-sources")]
    fn mentioned_references(&mut self, origin: FileOrigin, text: &str) -> Result<Context> {
        let mut context = Context::new();
        let object;
        let references = match origin {
            FileOrigin::Tree(tree) => self
                .imports
                .as_ref()
                .and_then(|imports| imports.bundle.import_references(tree)),
            FileOrigin::Object(paths) => {
                self.charge(64 * paths.len())?;
                object = crate::verified::References::new(paths)?;
                Some(&object)
            }
        };
        if let Some(references) = references {
            for path in references.mentioned(text, |cost| self.charge(cost))? {
                self.charge_insert(path, context.len())?;
                context.dependencies(path.into()).path = true;
            }
        }
        Ok(context)
    }

    // Imported outputs need verified archives.
    #[cfg(not(feature = "verified-sources"))]
    fn mentioned_references(&mut self, _: FileOrigin, _: &str) -> Result<Context> {
        Ok(Context::new())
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
            origin: FileOrigin::Tree(tree),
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
