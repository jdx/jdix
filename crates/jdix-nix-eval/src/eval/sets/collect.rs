use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn attr_values(&mut self, set: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(set, depth)?;
        self.all_certain(&fields)?;
        // Fields already have the same key order as attrNames.
        self.charge(fields.len() * size_of::<(super::FieldName, super::Id)>())?;
        let mut values = Vec::with_capacity(fields.len());
        for (_, value) in fields.iter() {
            values.push(*value);
        }
        Ok(self.list(values))
    }

    pub(in crate::eval) fn cat_attrs(
        &mut self,
        name: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let name = self
            .force(name, depth)?
            .plain_key("string name in catAttrs")?;
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to catAttrs"));
        };
        let mut values = Vec::new();
        for &item in items.iter() {
            self.charge(32)?;
            let fields = self.ordinary_fields(item, depth)?;
            if let Some(value) = self.lookup(&fields, &name)? {
                values.push(value);
            }
        }
        Ok(self.list(values))
    }

    pub(in crate::eval) fn zip_attrs_with(
        &mut self,
        function: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        // Validate the callback before the list, even for zero fields.
        self.list_function(function, depth, "function argument to zipAttrsWith")?;
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to zipAttrsWith"));
        };
        let mut groups = BTreeMap::new();
        for &item in items.iter() {
            self.charge(32)?;
            let fields = self.ordinary_fields(item, depth)?;
            self.observe_names(&fields)?;
            for (name, value) in fields.iter() {
                self.charge_insert(name, groups.len())?;
                groups
                    .entry(name.clone())
                    .or_insert_with(Vec::new)
                    .push(*value);
            }
        }
        self.charge(32 * groups.len())?;
        let mut result = Vec::with_capacity(groups.len());
        for (name, values) in groups {
            self.charge(128)?;
            // Not even the number of values for this name is known.
            if let Some(&unknown) = values.iter().find(|id| self.is_optional(**id)) {
                result.push((name, unknown));
                continue;
            }
            let list = self.push(Thunk::Done(self.list(values)));
            let value = self.mapped_field(function, &name, list)?;
            result.push((name, value));
        }
        Ok(Head::Set(Rc::new(result.into())))
    }
}
