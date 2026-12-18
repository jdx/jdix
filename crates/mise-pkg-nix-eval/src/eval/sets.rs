mod closure;
mod collect;

use super::{Eval, FieldName, Fields, Head, Id, Thunk};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

impl<'a> Eval<'a> {
    fn ordinary_fields(&mut self, arg: Id, depth: usize) -> Result<Rc<Fields<'a>>> {
        match self.force(arg, depth)? {
            Head::Set(fields) => Ok(fields),
            #[cfg(feature = "verified-sources")]
            Head::Builtins if self.identities.records.is_some() => self.builtin_fields(),
            Head::FlakeSelf(_) => Err(Error::Unsupported("enumerating flake self")),
            Head::Recipe(_) | Head::Builtins => {
                Err(Error::Unsupported("enumerating derivations or builtins"))
            }
            _ => Err(Error::Type("attribute set")),
        }
    }

    pub(super) fn map_attrs(&mut self, function: Id, set: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(set, depth)?;
        self.charge(32 * fields.len())?;
        let mut mapped = Vec::with_capacity(fields.len());
        for (name, value) in fields.iter() {
            // mapAttrs defers even the callback type check until selection.
            self.charge(name.len())?;
            let result = self.mapped_field(function, name, *value)?;
            mapped.push((name.clone(), result));
        }
        Ok(Head::Set(Rc::new(mapped.into())))
    }

    // Both mapAttrs and zipAttrsWith delay the two callback applications
    // until this field is selected. Share the original argument thunk.
    fn mapped_field(&mut self, function: Id, name: &FieldName<'a>, value: Id) -> Result<Id> {
        // Share the field name until the callback needs its string argument.
        // The caller already charged for the result vector.
        self.charge(128)?;
        Ok(self.push(Thunk::MappedField {
            function: u32::try_from(function).map_err(|_| Error::Limit)?,
            key: name.clone(),
            argument: u32::try_from(value).map_err(|_| Error::Limit)?,
        }))
    }

    pub(super) fn remove_attrs(&mut self, set: Id, names: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(set, depth)?;
        let Head::List(items) = self.force(names, depth)? else {
            return Err(Error::Type("list argument to removeAttrs"));
        };
        // Validate every name in order, even for an empty set. Charge each
        // lookup, including names already seen, before comparing strings.
        let mut removed = BTreeSet::new();
        for &id in items.iter() {
            let Head::String(name) = self.force(id, depth)? else {
                return Err(Error::Type("string name in removeAttrs"));
            };
            self.charge_insert(&name, removed.len())?;
            removed.insert(name.text);
        }
        if removed.is_empty() {
            return Ok(Head::Set(fields));
        }
        let mut kept = Vec::new();
        for (name, value) in fields.iter() {
            self.charge_insert(name, removed.len())?;
            if !removed.contains(name.as_ref()) {
                kept.push((name.clone(), *value));
            }
        }
        Ok(Head::Set(Rc::new(kept.into())))
    }

    pub(super) fn intersect_attrs(
        &mut self,
        keys: Id,
        values: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let left = self.ordinary_fields(keys, depth)?;
        let right = self.ordinary_fields(values, depth)?;
        // Scan the smaller set in key order. In either direction retain
        // exactly the right-hand thunks without forcing either set's fields.
        let scan_left = left.len() <= right.len();
        let (small, large) = if scan_left {
            (&left, &right)
        } else {
            (&right, &left)
        };
        let mut result = Vec::new();
        for (name, id) in small.iter() {
            self.charge(32)?;
            if let Some(other) = self.lookup(large, name)? {
                self.charge(64 + name.len())?;
                result.push((name.clone(), if scan_left { other } else { *id }));
            }
        }
        Ok(Head::Set(Rc::new(result.into())))
    }

    pub(super) fn attr_names(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(arg, depth)?;
        let mut names = Vec::new();
        for (name, _) in fields.iter() {
            self.charge(128 + name.len())?;
            names.push(self.push(Thunk::Done(Head::String(name.as_ref().into()))));
        }
        Ok(self.list(names))
    }

    pub(super) fn list_to_attrs(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(arg, depth)? else {
            return Err(Error::Type("list argument to listToAttrs"));
        };
        let mut result = BTreeMap::new();
        for &id in items.iter() {
            let fields = self.ordinary_fields(id, depth)?;
            let name_id = self
                .lookup(&fields, "name")?
                .ok_or_else(|| Error::Missing("name".into()))?;
            let Head::String(name) = self.force(name_id, depth)? else {
                return Err(Error::Type("string name in listToAttrs"));
            };
            self.charge_insert(&name, result.len())?;
            result
                .entry(FieldName::from(name.to_string()))
                .or_insert(fields);
        }
        // Nix demands all names before checking that each winning record
        // contains a value. A later duplicate need not even provide one.
        let mut fields = Vec::new();
        for (name, record) in result {
            let value = self
                .lookup(&record, "value")?
                .ok_or_else(|| Error::Missing("value".into()))?;
            fields.push((name, value));
        }
        Ok(Head::Set(Rc::new(fields.into())))
    }
}

#[cfg(target_pointer_width = "64")]
#[test]
fn mapped_indices_round_trip_without_truncation() {
    let (expr, order) = crate::parse::parse("1").unwrap();
    let (mut eval, _) = Eval::new(&expr, &order, false, None).unwrap();
    let key = FieldName::from("key");
    let max = u32::MAX as usize;
    let id = eval.mapped_field(max, &key, max - 1).unwrap();
    let Thunk::MappedField {
        function, argument, ..
    } = &eval.heap[id]
    else {
        panic!("expected a deferred mapping");
    };
    assert_eq!((*function as usize, *argument as usize), (max, max - 1));
    let count = eval.heap.len();
    for (function, value) in [(max + 1, 0), (0, max + 1)] {
        assert_eq!(eval.mapped_field(function, &key, value), Err(Error::Limit));
    }
    assert_eq!(eval.heap.len(), count);
}
