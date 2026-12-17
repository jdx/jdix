use super::{Eval, Fields, Head, Id, Thunk};
use crate::{Error, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::rc::Rc;

impl<'a> Eval<'a> {
    // Only the verified archive evaluator exposes metadata. A package
    // planner must keep the original arguments as an opaque recipe.
    pub(super) fn derivation_metadata(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(attrs) = self.force(arg, depth)? else {
            return Err(Error::Type("derivation attribute set"));
        };
        self.charge(8 * 128)?;
        // The default is used to construct the outputs, but is not added
        // to the original arguments when the caller omitted it.
        let names = if let Some(id) = self.lookup(&attrs, "outputs")? {
            let Head::List(items) = self.force(id, depth)? else {
                return Err(Error::Type("derivation outputs list"));
            };
            items
        } else {
            Rc::new(vec![self.push(Thunk::Done(Head::String("out".into())))])
        };
        let mut fields = BTreeMap::new();
        for (name, id) in attrs.iter() {
            self.charge_insert(name, fields.len())?;
            fields.insert(name.clone(), *id);
        }
        // Reserve output thunks before linking them into one shared set
        // of attributes. Only a demanded output needs its own field copy.
        let mut outputs = Vec::new();
        for &id in names.iter() {
            let Head::String(name) = self.force(id, depth)? else {
                return Err(Error::Type("string derivation output name"));
            };
            self.charge_insert(&name, fields.len())?;
            let output = self.internal_field(Thunk::Busy)?;
            fields.insert(Cow::Owned(name.to_string()), output);
            outputs.push(output);
        }
        let first = *outputs
            .first()
            .ok_or(Error::Type("non-empty derivation outputs"))?;
        let outputs = Rc::new(outputs);
        let all = self.internal_field(Thunk::Done(Head::List(outputs.clone())))?;
        let kind = self.internal_field(Thunk::Done(Head::String("derivation".into())))?;
        let path = self.internal_field(Thunk::Unsupported("computed derivation path"))?;
        let args = self.internal_field(Thunk::Alias(self.identity(arg)))?;
        for (name, id) in [
            ("all", all),
            ("type", kind),
            ("drvAttrs", args),
            ("outputName", names[0]),
            ("drvPath", path),
            ("outPath", path),
        ] {
            self.charge_insert(name, fields.len())?;
            fields.insert(Cow::Borrowed(name), id);
        }
        let fields = Rc::new(fields.into_iter().collect::<Fields>());
        for (&id, &name) in outputs.iter().zip(names.iter()) {
            self.charge(128)?;
            let name = self.internal_field(Thunk::Alias(self.identity(name)))?;
            self.heap[id] = Thunk::Output {
                fields: fields.clone(),
                name,
            };
        }
        self.force(first, depth)
    }

    pub(super) fn output_metadata(&mut self, fields: &Fields<'a>, name: Id) -> Result<Head<'a>> {
        let mut result = Fields::new();
        for (key, id) in fields {
            self.charge(64 + key.len())?;
            result.push((key.clone(), if key == "outputName" { name } else { *id }));
        }
        Ok(Head::Set(Rc::new(result)))
    }
}
