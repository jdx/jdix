//! Force a value for display as `nix eval` does: deeply, except into
//! derivations, numbering shared sets and lists so a second use is marked.
use super::{Eval, Head, Thunk};
use crate::print::Printed;
use crate::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

#[derive(Default)]
pub(super) struct Seen<'a> {
    // Container address to its number. Keep each value alive while printing
    // so a freed allocation cannot be mistaken for a later value.
    numbers: HashMap<usize, usize>,
    retained: Vec<Head<'a>>,
}

impl<'a> Seen<'a> {
    // The number of an already printed container, or None after numbering it.
    fn visit(&mut self, address: usize, value: &Head<'a>) -> Option<usize> {
        let next = self.numbers.len();
        match self.numbers.entry(address) {
            std::collections::hash_map::Entry::Occupied(entry) => Some(*entry.get()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(next);
                self.retained.push(value.clone());
                None
            }
        }
    }
}

impl<'a> Eval<'a> {
    /// Apply an optional function expression, then print the result.
    pub(super) fn print_value(
        &mut self,
        value: Head<'a>,
        apply: Option<&'a crate::parse::Expr>,
    ) -> Result<Printed> {
        let value = match apply {
            Some(expr) => {
                let function = self.extra_expression(expr)?;
                let function = self.force(function, 0)?;
                let arg = self.push(Thunk::Done(value));
                self.apply(function, arg, 0)?
            }
            None => value,
        };
        self.printed(value, &mut Seen::default(), 0)
    }

    pub(super) fn printed(
        &mut self,
        value: Head<'a>,
        seen: &mut Seen<'a>,
        depth: usize,
    ) -> Result<Printed> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        Ok(match value {
            Head::Null => Printed::Null,
            Head::Bool(b) => Printed::Bool(b),
            Head::Int(n) => Printed::Int(n),
            Head::Float(n) => Printed::Float(n),
            Head::String(super::Plain { text, .. }) | Head::ContextString(text, _) => {
                self.charge(text.len())?;
                Printed::String(text.to_string())
            }
            path @ (Head::Path(_) | Head::LexicalPath(..)) => {
                // Display the original path, as XML does, without a copy.
                let mut text = super::StringBuffer::default();
                self.stringify(
                    path,
                    &mut text,
                    &mut Vec::new(),
                    depth + 1,
                    super::builtins::Coercion::PathName,
                )?;
                Printed::Path(text.text)
            }
            Head::List(items) => {
                if !items.is_empty() {
                    let address = Rc::as_ptr(&items).cast::<u8>() as usize;
                    if let Some(number) = seen.visit(address, &Head::List(items.clone())) {
                        return Ok(Printed::Repeated(number));
                    }
                }
                let mut list = Vec::with_capacity(items.len());
                for &id in items.iter() {
                    let item = self.force(id, depth)?;
                    list.push(self.printed(item, seen, depth + 1)?);
                }
                Printed::List(list)
            }
            Head::Set(fields) => {
                if let Some(derivation) = self.printed_derivation(&fields, depth)? {
                    return Ok(derivation);
                }
                if !fields.is_empty() {
                    let address = Rc::as_ptr(&fields).cast::<u8>() as usize;
                    if let Some(number) = seen.visit(address, &Head::Set(fields.clone())) {
                        return Ok(Printed::Repeated(number));
                    }
                }
                let mut attrs = BTreeMap::new();
                for (name, id) in fields.iter() {
                    self.charge(128 + name.len())?;
                    let item = self.force(*id, depth)?;
                    attrs.insert(name.to_string(), self.printed(item, seen, depth + 1)?);
                }
                Printed::Attrs(attrs)
            }
            Head::Closure(lambda, _) => {
                let position = lambda
                    .pos
                    .as_ref()
                    .map(|pos| format!("{}:{}:{}", pos.file, pos.line, pos.column));
                self.charge(position.as_ref().map_or(0, String::len))?;
                Printed::Lambda {
                    name: lambda.name.as_deref().map(str::to_owned),
                    position,
                }
            }
            Head::Primitive(_) => Printed::PrimOp,
            Head::Builtins => return Err(Error::Unsupported("printing the builtins set")),
            Head::Recipe(_) => return Err(Error::Unsupported("printing a planned derivation")),
            _ => return Err(Error::Unsupported("printing a source input")),
        })
    }

    // A set whose type is "derivation" prints its paths and nothing else.
    fn printed_derivation(
        &mut self,
        fields: &super::Fields<'a>,
        depth: usize,
    ) -> Result<Option<Printed>> {
        let Some(kind) = self.lookup(fields, "type")? else {
            return Ok(None);
        };
        if !matches!(
            self.force(kind, depth)?.without_context(),
            Head::String(kind) if kind.as_ref() == "derivation"
        ) {
            return Ok(None);
        }
        let path = |eval: &mut Self, name| -> Result<Option<String>> {
            let Some(id) = eval.lookup(fields, name)? else {
                return Ok(None);
            };
            match eval.force(id, depth)?.without_context() {
                Head::String(text) => {
                    eval.charge(text.len())?;
                    Ok(Some(text.to_string()))
                }
                _ => Err(Error::Type("derivation path string")),
            }
        };
        let drv_path = path(self, "drvPath")?;
        let out_path = path(self, "outPath")?;
        Ok(Some(Printed::Derivation { drv_path, out_path }))
    }
}
