use super::{Env, Eval, Head, Id, Thunk, validate};
use crate::bundle::Bundle;
use crate::parse::Expr;
use crate::{Error, Result};
use std::collections::BTreeMap;

pub(super) struct Imports<'a> {
    bundle: &'a Bundle<'a>,
    globals: Env<'a>,
    modules: BTreeMap<&'a str, Id>,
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
        // Accept only a literal path from a parsed bundle file. Never coerce
        // a value to a host path, or expose paths as plain strings.
        let Thunk::Pending(Expr::Path(literal), _) = &self.heap[arg] else {
            return Err(Error::Unsupported(
                "import requires a literal relative path",
            ));
        };
        let path = literal.name();
        self.charge(128 + path.len())?;
        let imports = self.imports.as_mut().ok_or(Error::Unsupported("import"))?;
        let (key, expr) = imports.bundle.load(&path)?;
        let id = if let Some(id) = imports.modules.get(key) {
            *id
        } else {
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
            id
        };
        self.force(id, depth + 1)
    }
}
