use super::{Eval, Head, MAX_DATA_DEPTH, Thunk};
use crate::{Error, Result, Value};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Target {
    Data,
    Recipe,
    Arguments,
}

impl<'a> Eval<'a> {
    pub(super) fn input_set(
        &mut self,
        input: &'a BTreeMap<String, Value>,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        let mut fields = Vec::new();
        for (name, value) in input {
            self.charge(128 + name.len())?;
            let head = self.input(value, depth + 1)?;
            fields.push((name.as_str().into(), self.push(Thunk::Done(head))));
        }
        Ok(Head::Set(Rc::new(fields.into())))
    }

    fn input(&mut self, value: &'a Value, depth: usize) -> Result<Head<'a>> {
        if depth >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        Ok(match value {
            Value::Int(n) => Head::Int(*n),
            Value::Bool(b) => Head::Bool(*b),
            Value::Null => Head::Null,
            Value::String(s) => {
                self.charge(s.len())?;
                Head::String(s.as_str().into())
            }
            Value::Attrs(set) => self.input_set(set, depth)?,
            Value::List(items) => {
                let mut ids = Vec::new();
                for item in items {
                    self.charge(128)?;
                    let head = self.input(item, depth + 1)?;
                    ids.push(self.push(Thunk::Done(head)));
                }
                self.list(ids)
            }
        })
    }

    pub(super) fn materialize(
        &mut self,
        head: Head<'a>,
        ancestors: &mut Vec<Head<'a>>,
    ) -> Result<Value> {
        self.materialize_as(head, ancestors, Target::Data)
    }

    pub(super) fn materialize_as(
        &mut self,
        head: Head<'a>,
        ancestors: &mut Vec<Head<'a>>,
        target: Target,
    ) -> Result<Value> {
        let depth = ancestors.len();
        if depth >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        match head {
            Head::Null => Ok(Value::Null),
            Head::Bool(b) => Ok(Value::Bool(b)),
            Head::Int(n) => Ok(Value::Int(n)),
            Head::Float(n) if target == Target::Arguments => Ok(Value::String(self.float_text(n)?)),
            Head::Float(_) => Err(Error::Unsupported("float in plain data")),
            Head::String(super::Plain { text: s, .. }) | Head::ContextString(s, _) => {
                self.charge(s.len())?;
                self.count_text(s.len())?;
                Ok(Value::String(s.to_string()))
            }
            Head::ByteString(..) => Err(Error::Unsupported("non-UTF-8 string")),
            Head::List(items) => {
                if ancestors
                    .iter()
                    .any(|value| matches!(value, Head::List(parent) if Rc::ptr_eq(parent, &items)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::List(items.clone()));
                let mut result = Vec::new();
                for &id in items.iter() {
                    self.charge(128)?;
                    self.count_text(size_of::<Value>())?;
                    let value = self.force(id, depth)?;
                    result.push(self.materialize_as(value, ancestors, target)?);
                }
                ancestors.pop();
                Ok(Value::List(result))
            }
            Head::Set(fields) => {
                // A productive cycle can be selected through, but cannot be
                // represented by a finite Value. Sharing across siblings is fine.
                if ancestors
                    .iter()
                    .any(|value| matches!(value, Head::Set(parent) if Rc::ptr_eq(parent, &fields)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::Set(fields.clone()));
                let mut result = BTreeMap::new();
                for (name, id) in self.observed(&fields)? {
                    self.charge(128 + name.len())?;
                    let name = name.try_str()?;
                    let value = self.force(*id, depth)?;
                    // Only members of the selected derivation's args list
                    // permit numeric coercion. Keep all other fields strict.
                    let child = if target == Target::Recipe
                        && depth == 0
                        && name == "args"
                        && matches!(value, Head::List(_))
                    {
                        Target::Arguments
                    } else {
                        Target::Data
                    };
                    result.insert(
                        name.to_owned(),
                        self.materialize_as(value, ancestors, child)?,
                    );
                }
                ancestors.pop();
                Ok(Value::Attrs(result))
            }
            Head::FlakeSelf(_) => Err(Error::Unsupported("flake self in plain data")),
            #[cfg(feature = "verified-sources")]
            Head::LexicalPath(..) => Err(Error::Unsupported("path in plain data")),
            Head::Path(_) | Head::Raw(..) | Head::RawPath(..) => {
                Err(Error::Unsupported("path in plain data"))
            }
            Head::Builtins => Err(Error::Unsupported("builtins attribute set")),
            Head::Recipe(_) => Err(Error::Unsupported("nested derivation")),
            Head::Closure(..) | Head::Primitive(_) => {
                Err(Error::Type("plain data, found function"))
            }
        }
    }
}
