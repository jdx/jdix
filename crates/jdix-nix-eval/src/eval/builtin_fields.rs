use super::globals::{GLOBAL_NAMES, builtin_name};
use super::{Eval, FieldName, Fields};
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    // The namespace is immutable. Share the individual lazy selections across
    // overlays, so inspecting a key or overriding it cannot run the builtin.
    /// Whether `builtins` is the whole pure Nix 2.36 set: it can be listed
    /// and updated, and a name it lacks is a missing attribute. True in
    /// verified closures and when printing a value.
    pub(super) fn builtin_namespace(&self) -> bool {
        self.namespace || self.identities.records.is_some()
    }

    pub(super) fn builtin_fields(&mut self) -> Result<Rc<Fields<'a>>> {
        if let Some(fields) = &self.builtin_fields {
            return Ok(fields.clone());
        }
        self.charge(128)?;
        // Nix shares global values with their entries in builtins. Use
        // the original lexical globals, never the caller's visible names.
        let globals = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .global_fields()?
            .clone();
        let mut fields = Vec::with_capacity(GLOBAL_NAMES.len());
        for &global in GLOBAL_NAMES {
            let name = builtin_name(global);
            self.charge(192 + name.len())?;
            let id = self
                .lookup(&globals, global)?
                .ok_or_else(|| Error::Missing(global.into()))?;
            fields.push((FieldName::from(name), id));
        }
        let fields = Rc::new(Fields::Flat(fields));
        self.builtin_fields = Some(fields.clone());
        Ok(fields)
    }

    pub(super) fn builtin_exists(&mut self, key: &str) -> Result<bool> {
        let fields = self.builtin_fields()?;
        Ok(self.lookup(&fields, key)?.is_some())
    }
}
