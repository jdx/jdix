use super::{Eval, Fields, Head, Id, Kind, MAX_EVAL_DEPTH, Thunk};
use crate::{Error, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Copy)]
pub(super) enum Primitive {
    FunctionArgs,
    IntersectAttrs(Option<Id>),
    TypeOf,
    Is(Kind),
    Length,
    ElemAt(Option<Id>),
    Map(Option<Id>),
    ToString,
    Derivation,
    Import,
    Throw,
    Filter(Option<Id>),
    ConcatLists,
    ConcatStringsSep(Option<Id>),
    AttrNames,
    HasAttr(Option<Id>),
    GetAttr(Option<Id>),
    ListToAttrs,
}

#[derive(Clone, Copy, PartialEq)]
enum Coercion {
    Explicit,
    StringOnly,
}

impl<'a> Eval<'a> {
    pub(super) fn apply_primitive(
        &mut self,
        op: Primitive,
        arg: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        match op {
            Primitive::FunctionArgs => self.function_args(arg, depth),
            Primitive::IntersectAttrs(None) => {
                Ok(Head::Primitive(Primitive::IntersectAttrs(Some(arg))))
            }
            Primitive::IntersectAttrs(Some(keys)) => self.intersect_attrs(keys, arg, depth),
            Primitive::TypeOf => Ok(Head::String(self.kind(arg, depth)?.name().into())),
            Primitive::Is(expected) => Ok(Head::Bool(self.kind(arg, depth)? == expected)),
            Primitive::Import => self.import(arg, depth),
            Primitive::Derivation => Ok(Head::Recipe(arg)),
            Primitive::Map(None) => Ok(Head::Primitive(Primitive::Map(Some(arg)))),
            Primitive::Map(Some(function)) => self.map(function, arg, depth),
            Primitive::Filter(None) => Ok(Head::Primitive(Primitive::Filter(Some(arg)))),
            Primitive::Filter(Some(predicate)) => self.filter(predicate, arg, depth),
            Primitive::ConcatLists => self.concat_lists(arg, depth),
            Primitive::ConcatStringsSep(None) => {
                Ok(Head::Primitive(Primitive::ConcatStringsSep(Some(arg))))
            }
            Primitive::ConcatStringsSep(Some(sep)) => self.join(sep, arg, depth),
            Primitive::HasAttr(None) => Ok(Head::Primitive(Primitive::HasAttr(Some(arg)))),
            Primitive::GetAttr(None) => Ok(Head::Primitive(Primitive::GetAttr(Some(arg)))),
            Primitive::HasAttr(Some(key)) | Primitive::GetAttr(Some(key)) => {
                let Head::String(key) = self.force(key, depth)? else {
                    return Err(Error::Type("string attribute name"));
                };
                let set = self.force(arg, depth)?;
                if matches!(op, Primitive::GetAttr(_)) {
                    return self.select(set, &key, depth);
                }
                if !matches!(set, Head::Set(_) | Head::Builtins | Head::Recipe(_)) {
                    return Err(Error::Type("attribute set"));
                }
                Ok(Head::Bool(self.has_field(&set, &key, depth)?))
            }
            Primitive::AttrNames => self.attr_names(arg, depth),
            Primitive::ListToAttrs => self.list_to_attrs(arg, depth),
            Primitive::ToString => {
                let value = self.force(arg, depth)?;
                let mut output = String::new();
                self.stringify(
                    value,
                    &mut output,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::Explicit,
                )?;
                Ok(Head::String(output.into()))
            }
            Primitive::Length => {
                let Head::List(items) = self.force(arg, depth)? else {
                    return Err(Error::Type("list argument to length"));
                };
                Ok(Head::Int(items.len() as i64))
            }
            Primitive::ElemAt(None) => Ok(Head::Primitive(Primitive::ElemAt(Some(arg)))),
            Primitive::ElemAt(Some(list)) => {
                let Head::List(items) = self.force(list, depth)? else {
                    return Err(Error::Type("list argument to elemAt"));
                };
                let Head::Int(index) = self.force(arg, depth)? else {
                    return Err(Error::Type("integer list index"));
                };
                let id = usize::try_from(index)
                    .ok()
                    .and_then(|i| items.get(i))
                    .ok_or(Error::Index(index))?;
                self.force(*id, depth)
            }
            Primitive::Throw => match self.force(arg, depth)? {
                Head::String(message) => Err(Error::Throw(message.to_string())),
                _ => Err(Error::Type("string argument to throw")),
            },
        }
    }

    fn join(&mut self, separator: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(sep) = self.force(separator, depth)? else {
            return Err(Error::Type("string separator"));
        };
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to concatStringsSep"));
        };
        let mut output = String::new();
        let mut ancestors = Vec::new();
        for (index, &id) in items.iter().enumerate() {
            if index > 0 {
                self.charge(sep.len())?;
                output.push_str(&sep);
            }
            let item = self.force(id, depth)?;
            self.stringify(
                item,
                &mut output,
                &mut ancestors,
                depth + 1,
                Coercion::StringOnly,
            )?;
        }
        Ok(Head::String(output.into()))
    }

    fn ordinary_fields(&mut self, arg: Id, depth: usize) -> Result<Rc<Fields<'a>>> {
        match self.force(arg, depth)? {
            Head::Set(fields) => Ok(fields),
            Head::Recipe(_) | Head::Builtins => {
                Err(Error::Unsupported("enumerating derivations or builtins"))
            }
            _ => Err(Error::Type("attribute set")),
        }
    }

    fn intersect_attrs(&mut self, keys: Id, values: Id, depth: usize) -> Result<Head<'a>> {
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
        let mut result = Fields::new();
        for (name, id) in small.iter() {
            self.charge(32)?;
            if let Some(other) = self.lookup(large, name)? {
                self.charge(64 + name.len())?;
                result.push((name.clone(), if scan_left { other } else { *id }));
            }
        }
        Ok(Head::Set(Rc::new(result)))
    }

    fn attr_names(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(arg, depth)?;
        let mut names = Vec::new();
        for (name, _) in fields.iter() {
            self.charge(128 + name.len())?;
            names.push(self.push(Thunk::Done(Head::String(name.as_ref().into()))));
        }
        Ok(Head::List(Rc::new(names)))
    }

    fn list_to_attrs(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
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
            result.entry(Cow::Owned(name.to_string())).or_insert(fields);
        }
        // Nix demands all names before checking that each winning record
        // contains a value. A later duplicate need not even provide one.
        let mut fields = Fields::new();
        for (name, record) in result {
            let value = self
                .lookup(&record, "value")?
                .ok_or_else(|| Error::Missing("value".into()))?;
            fields.push((name, value));
        }
        Ok(Head::Set(Rc::new(fields)))
    }

    // Explicit toString permits more conversions than string interpolation.
    // Append directly into one bounded buffer, even for deeply nested lists.
    fn stringify(
        &mut self,
        value: Head<'a>,
        output: &mut String,
        ancestors: &mut Vec<Head<'a>>,
        depth: usize,
        mode: Coercion,
    ) -> Result<()> {
        if depth >= MAX_EVAL_DEPTH {
            return Err(Error::Limit);
        }
        // Covers a scalar (including any decimal i64), separators and new thunks.
        self.charge(128)?;
        match value {
            Head::Null | Head::Bool(_) | Head::Int(_) | Head::List(_)
                if mode == Coercion::StringOnly =>
            {
                return Err(Error::Type("string element in concatStringsSep"));
            }
            Head::Null | Head::Bool(false) => {}
            Head::Bool(true) => output.push('1'),
            Head::Int(n) => output.push_str(&n.to_string()),
            Head::String(text) => {
                self.charge(text.len())?;
                output.push_str(&text);
            }
            Head::List(items) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::List(xs) if Rc::ptr_eq(xs, &items)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::List(items.clone()));
                for (i, id) in items.iter().enumerate() {
                    let item = self.force(*id, depth)?;
                    // Nix skips the separator after a literal empty list, but
                    // retains it after other values that render as empty strings.
                    let empty = matches!(&item, Head::List(xs) if xs.is_empty());
                    self.stringify(item, output, ancestors, depth + 1, mode)?;
                    if !empty && i + 1 < items.len() {
                        output.push(' ');
                    }
                }
                ancestors.pop();
            }
            Head::Set(fields) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::Set(xs) if Rc::ptr_eq(xs, &fields)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::Set(fields.clone()));
                let result = if let Some(id) = self.lookup(&fields, "__toString")? {
                    let function = self.force(id, depth)?;
                    let this = self.push(Thunk::Done(Head::Set(fields)));
                    self.apply(function, this, depth + 1)?
                } else if let Some(id) = self.lookup(&fields, "outPath")? {
                    self.force(id, depth)?
                } else {
                    return Err(Error::Type("set with __toString or outPath"));
                };
                self.stringify(result, output, ancestors, depth + 1, mode)?;
                ancestors.pop();
            }
            Head::Path(_) => return Err(Error::Unsupported("path string coercion")),
            Head::Recipe(_) => return Err(Error::Unsupported("derivation string coercion")),
            Head::Builtins => return Err(Error::Unsupported("builtins attribute set")),
            _ => return Err(Error::Type("string-coercible value")),
        }
        Ok(())
    }
}
