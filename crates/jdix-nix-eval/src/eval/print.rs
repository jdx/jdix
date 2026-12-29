//! Force a value for display as `nix eval` does: deeply, except into
//! derivations, numbering shared sets and lists so a second use is marked.
//! `--json` and `--raw` force only what their result needs.
use super::{Eval, Head, Thunk};
use crate::parse::Expr;
use crate::print::{Output, Printed};
use crate::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// How deeply a printed value can be nested. The caller renders and drops it
/// recursively, on a stack that isn't ours, so more depth for the evaluation
/// must not mean more here.
pub(crate) const MAX_NESTING: usize = 8192;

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
        output: Output,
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
        self.printed(value, &mut Seen::default(), 0, output)
    }

    pub(super) fn printed(
        &mut self,
        value: Head<'a>,
        seen: &mut Seen<'a>,
        depth: usize,
        output: Output,
    ) -> Result<Printed> {
        if depth >= self.depth_limit.min(MAX_NESTING) {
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
            Head::ByteString(..) => return Err(Error::Unsupported("non-UTF-8 string")),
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
            Head::List(items) if output == Output::Raw => {
                return self.unforced(Head::List(items), seen, depth);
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
                    list.push(self.printed_member(id, seen, depth + 1, output)?);
                }
                Printed::List(list)
            }
            Head::Set(fields) => {
                if output != Output::Display {
                    if let Some(coerced) = self.coerced(&fields, seen, depth, output)? {
                        return Ok(coerced);
                    }
                    if output == Output::Raw {
                        return self.unforced(Head::Set(fields), seen, depth);
                    }
                }
                let mut type_error = None;
                if let Some(derivation) =
                    self.printed_derivation(&fields, depth, output, &mut type_error)?
                {
                    return Ok(derivation);
                }
                if !fields.is_empty() {
                    let address = Rc::as_ptr(&fields).cast::<u8>() as usize;
                    if let Some(number) = seen.visit(address, &Head::Set(fields.clone())) {
                        return Ok(Printed::Repeated(number));
                    }
                }
                self.all_certain(&fields)?;
                let mut attrs = BTreeMap::new();
                for (name, id) in fields.iter() {
                    self.charge(128 + name.len())?;
                    let name = name.try_str()?;
                    let value = if name == "type"
                        && let Some(message) = type_error.take()
                    {
                        Printed::Error(message)
                    } else {
                        self.printed_member(*id, seen, depth + 1, output)?
                    };
                    attrs.insert(name.to_owned(), value);
                }
                Printed::Attrs(attrs)
            }
            Head::Closure(lambda, _) => {
                let position = lambda
                    .pos
                    .as_ref()
                    .map(|pos| format!("{}:{}:{}", pos.file.name, pos.line, pos.column));
                let name = lambda.name.as_deref();
                self.charge(name.map_or(0, str::len) + position.as_ref().map_or(0, String::len))?;
                Printed::Lambda {
                    name: name.map(str::to_owned),
                    position,
                }
            }
            Head::Primitive(_) => Printed::PrimOp,
            Head::Builtins => return Err(Error::Unsupported("printing the builtins set")),
            Head::Recipe(_) => return Err(Error::Unsupported("printing a planned derivation")),
            _ => return Err(Error::Unsupported("printing a source input")),
        })
    }

    // For JSON and raw output a set with `__toString` is the string that
    // function returns, and otherwise one with `outPath` is that value.
    // Neither forces the set's other fields.
    fn coerced(
        &mut self,
        fields: &Rc<super::Fields<'a>>,
        seen: &mut Seen<'a>,
        depth: usize,
        output: Output,
    ) -> Result<Option<Printed>> {
        if let Some(hook) = self.lookup(fields, "__toString")? {
            let function = self.force(hook, depth)?;
            let this = self.push(Thunk::Done(Head::Set(fields.clone())));
            let result = self.apply(function, this, depth)?;
            return match self.printed(result, seen, depth + 1, Output::Raw)? {
                text @ Printed::String(_) => Ok(Some(text)),
                _ => Err(Error::Type("a string from __toString")),
            };
        }
        let Some(path) = self.lookup(fields, "outPath")? else {
            return Ok(None);
        };
        let value = self.force(path, depth)?;
        self.printed(value, seen, depth + 1, output).map(Some)
    }

    // Describe a value that raw output cannot coerce, for the error, without
    // forcing anything more: a value not computed yet is `«thunk»`, except a
    // literal number or string, which cannot fail.
    fn unforced(&mut self, value: Head<'a>, seen: &mut Seen<'a>, depth: usize) -> Result<Printed> {
        if depth >= self.depth_limit.min(MAX_NESTING) {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        Ok(match value {
            Head::List(items) => {
                if !items.is_empty() {
                    let address = Rc::as_ptr(&items).cast::<u8>() as usize;
                    if let Some(number) = seen.visit(address, &Head::List(items.clone())) {
                        return Ok(Printed::Repeated(number));
                    }
                }
                let mut list = Vec::with_capacity(items.len());
                for &id in items.iter() {
                    list.push(self.unforced_item(id, seen, depth + 1)?);
                }
                Printed::List(list)
            }
            Head::Set(fields) => {
                if !fields.is_empty() {
                    let address = Rc::as_ptr(&fields).cast::<u8>() as usize;
                    if let Some(number) = seen.visit(address, &Head::Set(fields.clone())) {
                        return Ok(Printed::Repeated(number));
                    }
                }
                self.all_certain(&fields)?;
                let mut attrs = BTreeMap::new();
                for (name, id) in fields.iter() {
                    self.charge(128 + name.len())?;
                    let name = name.try_str()?;
                    let item = self.unforced_item(*id, seen, depth + 1)?;
                    attrs.insert(name.to_owned(), item);
                }
                Printed::Attrs(attrs)
            }
            other => self.printed(other, seen, depth, Output::Raw)?,
        })
    }

    fn unforced_item(
        &mut self,
        id: super::Id,
        seen: &mut Seen<'a>,
        depth: usize,
    ) -> Result<Printed> {
        let id = self.identity(id);
        let value = match &self.heap[id] {
            Thunk::Done(value) => value.clone(),
            Thunk::Pending(Expr::Int(_) | Expr::Float(_) | Expr::String(_), _) => {
                self.force(id, depth)?
            }
            _ => return Ok(Printed::Thunk),
        };
        self.unforced(value, seen, depth)
    }

    fn printed_member(
        &mut self,
        id: super::Id,
        seen: &mut Seen<'a>,
        depth: usize,
        output: Output,
    ) -> Result<Printed> {
        let located = self.error_at.clone();
        let result = self
            .force(id, depth.saturating_sub(1))
            .and_then(|item| self.printed(item, seen, depth, output));
        match result {
            Err(err) if output == Output::Display => match inline_error(&err) {
                Some(message) => {
                    self.error_at = located;
                    Ok(Printed::Error(message))
                }
                None => Err(err),
            },
            other => other,
        }
    }

    // A set whose type is "derivation" prints its paths and nothing else.
    fn printed_derivation(
        &mut self,
        fields: &super::Fields<'a>,
        depth: usize,
        output: Output,
        type_error: &mut Option<String>,
    ) -> Result<Option<Printed>> {
        let Some(kind) = self.lookup(fields, "type")? else {
            return Ok(None);
        };
        let located = self.error_at.clone();
        let kind = match self.force(kind, depth) {
            Ok(kind) => kind,
            Err(err) if output == Output::Display => match inline_error(&err) {
                Some(message) => {
                    self.error_at = located;
                    *type_error = Some(message);
                    return Ok(None);
                }
                None => return Err(err),
            },
            Err(err) => return Err(err),
        };
        if !matches!(
            kind.without_context(),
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
                Head::ByteString(..) => Err(Error::Unsupported("non-UTF-8 string")),
                _ => Err(Error::Type("derivation path string")),
            }
        };
        let drv_path = path(self, "drvPath")?;
        let out_path = path(self, "outPath")?;
        Ok(Some(Printed::Derivation { drv_path, out_path }))
    }
}

/// Errors that `nix eval` prints inline as `«error: ...»` inside attribute
/// sets and lists in display mode. `abort`, evaluator limits, unsupported
/// features, and verification/fetch failures still fail closed.
fn inline_error(err: &Error) -> Option<String> {
    match err.root() {
        // A part of the value that is printed, so the text stays as it is.
        Error::Throw(message) => Some(message.clone()),
        Error::AssertionFailed
        | Error::Missing(_)
        | Error::Undefined(_)
        | Error::Unexpected(_)
        | Error::Type(_)
        | Error::Index(_)
        | Error::Overflow
        | Error::DivisionByZero
        | Error::Recursion
        | Error::LookupPath(_) => Some(err.root().to_string()),
        _ => None,
    }
}
