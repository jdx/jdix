mod classify;

use super::{Env, Eval, Head, Id, Thunk};
use crate::parse::Expr;
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(super) fn split_version(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(text) = self.force(arg, depth)? else {
            return Err(Error::Type("string argument to splitVersion"));
        };
        self.charge(text.len())?;
        let mut ids = Vec::new();
        for mut part in text.split(['.', '-']) {
            while let Some(first) = part.as_bytes().first() {
                // ASCII digit transitions are always UTF-8 character boundaries.
                let end = part
                    .bytes()
                    .position(|b| b.is_ascii_digit() != first.is_ascii_digit())
                    .unwrap_or(part.len());
                self.charge(128 + end)?;
                let (item, rest) = part.split_at(end);
                ids.push(self.push(Thunk::Done(Head::String(item.into()))));
                part = rest;
            }
        }
        Ok(Head::List(Rc::new(ids)))
    }

    // All concatenation operations preserve the identities of the element thunks.
    // Charge for every copy, including repeated references to the same list.
    fn append_list(&mut self, ids: &mut Vec<Id>, items: &[Id]) -> Result<()> {
        self.charge(size_of_val(items))?;
        ids.extend_from_slice(items);
        Ok(())
    }

    pub(super) fn tail(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(arg, depth)? else {
            return Err(Error::Type("list argument to tail"));
        };
        let (_, rest) = items
            .split_first()
            .ok_or(Error::Type("non-empty list for tail"))?;
        let mut ids = Vec::new();
        self.append_list(&mut ids, rest)?;
        Ok(Head::List(Rc::new(ids)))
    }

    pub(super) fn concat(
        &mut self,
        terms: &'a [Expr],
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        let mut ids = Vec::new();
        for term in terms {
            let Head::List(items) = self.evaluate(term, env, depth + 1)? else {
                return Err(Error::Type("list operands for ++"));
            };
            self.append_list(&mut ids, &items)?;
        }
        Ok(Head::List(Rc::new(ids)))
    }

    pub(super) fn concat_lists(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(lists) = self.force(arg, depth)? else {
            return Err(Error::Type("list argument to concatLists"));
        };
        let mut ids = Vec::new();
        for &list in lists.iter() {
            // Even an empty inner list takes work to visit.
            self.charge(32)?;
            let Head::List(items) = self.force(list, depth)? else {
                return Err(Error::Type("list element in concatLists"));
            };
            self.append_list(&mut ids, &items)?;
        }
        Ok(Head::List(Rc::new(ids)))
    }

    pub(super) fn list_function(
        &mut self,
        function: Id,
        depth: usize,
        expected: &'static str,
    ) -> Result<Head<'a>> {
        match self.force(function, depth)? {
            func @ (Head::Closure(..) | Head::Primitive(_)) => Ok(func),
            // Presence suffices. Only application demands the hook.
            Head::Set(fields) if self.lookup(&fields, "__functor")?.is_some() => {
                Ok(Head::Set(fields))
            }
            _ => Err(Error::Type(expected)),
        }
    }

    pub(super) fn gen_list(&mut self, function: Id, length: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Int(count) = self.force(length, depth)? else {
            return Err(Error::Type("integer length for genList"));
        };
        if count < 0 {
            return Err(Error::Type("non-negative length for genList"));
        }
        // Even a zero length demands a function, but no application.
        self.list_function(function, depth, "function argument to genList")?;
        // The caller controls the length. Pay for both thunks per item
        // before reserving any space, including on narrower hosts.
        let len = usize::try_from(count).map_err(|_| Error::Limit)?;
        self.charge(len.checked_mul(2 * 128).ok_or(Error::Limit)?)?;
        let mut items = Vec::with_capacity(len);
        for i in 0..count {
            let argument = self.push(Thunk::Done(Head::Int(i)));
            items.push(self.push(Thunk::Mapped { function, argument }));
        }
        Ok(Head::List(Rc::new(items)))
    }

    pub(super) fn concat_map(&mut self, function: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        // concatMap checks the callback first, even for an empty input.
        let func = self.list_function(function, depth, "function argument to concatMap")?;
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to concatMap"));
        };
        let mut ids = Vec::new();
        for &arg in items.iter() {
            self.charge(128)?;
            let Head::List(part) = self.apply(func.clone(), arg, depth + 1)? else {
                return Err(Error::Type("list result from concatMap callback"));
            };
            self.append_list(&mut ids, &part)?;
        }
        Ok(Head::List(Rc::new(ids)))
    }

    pub(super) fn map(&mut self, function: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to map"));
        };
        // An empty list does not demand the function. Otherwise check it now,
        // but defer each application until the corresponding result is forced.
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        self.list_function(function, depth, "function argument to map")?;
        self.charge(128 * items.len())?;
        let mapped = items
            .iter()
            .map(|&argument| self.push(Thunk::Mapped { function, argument }))
            .collect();
        Ok(Head::List(Rc::new(mapped)))
    }

    pub(super) fn fold_left(
        &mut self,
        function: Id,
        mut accumulator: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let func = self.list_function(function, depth, "function argument to foldl'")?;
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to foldl'"));
        };
        // Only step results are strict. Pass the initial value and each
        // element as thunks, and keep fields of returned sets lazy.
        for &item in items.iter() {
            self.charge(128)?;
            let step = self.apply(func.clone(), accumulator, depth + 1)?;
            let result = self.apply(step, item, depth + 1)?;
            accumulator = self.push(Thunk::Done(result));
        }
        self.force(accumulator, depth)
    }

    pub(super) fn filter(&mut self, predicate: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to filter"));
        };
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        let func = self.force(predicate, depth)?;
        let mut kept = Vec::new();
        for &id in items.iter() {
            self.charge(128)?;
            let Head::Bool(keep) = self.apply(func.clone(), id, depth + 1)? else {
                return Err(Error::Type("boolean filter predicate result"));
            };
            if keep {
                kept.push(id);
            }
        }
        Ok(Head::List(Rc::new(kept)))
    }
}
