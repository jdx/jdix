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
        // Force the argument just far enough to obtain a typed literal.
        // Its origin belongs to the defining file, even across function calls.
        let Head::Path(literal) = self.force(arg, depth)? else {
            return Err(Error::Unsupported("import requires a relative path value"));
        };
        let (tree, path) = literal.target();
        let id = self.module(tree, &path)?;
        self.force(id, depth + 1)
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

#[cfg(test)]
mod tests;
