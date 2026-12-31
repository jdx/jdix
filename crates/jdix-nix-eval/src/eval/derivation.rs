mod lower;
use super::{Eval, FieldName, Fields, Head, Id, Thunk};
use crate::{Error, Result};
pub(super) use lower::Identities;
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
            Rc::from([self.push(Thunk::Done(Head::String("out".into())))])
        };
        let mut fields = BTreeMap::new();
        for (name, id) in self.observed(&attrs)? {
            self.charge_insert(name, fields.len())?;
            fields.insert(name.clone(), *id);
        }
        // Reserve output thunks before linking them into one shared set
        // of attributes. Only a demanded output needs its own field copy.
        let mut outputs = Vec::new();
        for &id in names.iter() {
            let name = self
                .force(id, depth)?
                .plain_string("string derivation output name")?;
            self.charge_insert(name.as_bytes(), fields.len())?;
            let output = self.internal_field(Thunk::Busy)?;
            fields.insert(FieldName::from(name.to_string()), output);
            outputs.push(output);
        }
        let first = *outputs
            .first()
            .ok_or(Error::Type("non-empty derivation outputs"))?;
        let outputs: Rc<[Id]> = outputs.into();
        let all = self.internal_field(Thunk::Done(Head::List(outputs.clone())))?;
        let kind = self.internal_field(Thunk::Done(Head::String("derivation".into())))?;
        let path = self.internal_field(Thunk::StorePath {
            args: arg,
            output: None,
        })?;
        let args = self.internal_field(Thunk::Alias(self.identity(arg)))?;
        for (name, id) in [
            ("all", all),
            ("type", kind),
            ("drvAttrs", args),
            ("outputName", names[0]),
            ("drvPath", path),
            ("outPath", path), // Replaced for each named output below.
        ] {
            self.charge_insert(name, fields.len())?;
            fields.insert(FieldName::from(name), id);
        }
        let fields = Rc::new(fields.into_iter().collect::<Fields>());
        for (&id, &name) in outputs.iter().zip(names.iter()) {
            self.charge(128)?;
            let name = self.internal_field(Thunk::Alias(self.identity(name)))?;
            let path = self.internal_field(Thunk::StorePath {
                args: arg,
                output: Some(name),
            })?;
            self.heap[id] = Thunk::Output {
                path,
                fields: fields.clone(),
                name,
            };
        }
        self.force(first, depth)
    }

    pub(super) fn output_metadata(
        &mut self,
        fields: &Fields<'a>,
        name: Id,
        path: Id,
    ) -> Result<Head<'a>> {
        self.charge(64 * fields.len())?;
        let mut result = Vec::with_capacity(fields.len());
        // Recorded when `derivation_metadata` made this set.
        for (key, id) in fields.iter_unobserved() {
            self.charge(key.len())?;
            result.push((
                key.clone(),
                match key.as_str() {
                    Some("outputName") => name,
                    Some("outPath") => path,
                    _ => *id,
                },
            ));
        }
        Ok(Head::Set(Rc::new(result.into())))
    }
}
