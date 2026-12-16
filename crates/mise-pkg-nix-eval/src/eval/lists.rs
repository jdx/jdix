use super::{Env, Eval, Head, Id, Thunk};
use crate::parse::Expr;
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    // Both ++ and concatLists preserve the identities of the element thunks.
    // Charge for every copy, including repeated references to the same list.
    fn append_list(&mut self, ids: &mut Vec<Id>, items: &[Id]) -> Result<()> {
        self.charge(size_of_val(items))?;
        ids.extend_from_slice(items);
        Ok(())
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

    pub(super) fn map(&mut self, function: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to map"));
        };
        // An empty list does not demand the function. Otherwise check it now,
        // but defer each application until the corresponding result is forced.
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        match self.force(function, depth)? {
            Head::Closure(..) | Head::Primitive(_) => {}
            Head::Set(fields) if self.lookup(&fields, "__functor")?.is_some() => {
                return Err(Error::Unsupported("callable attribute sets"));
            }
            _ => return Err(Error::Type("function argument to map")),
        }
        self.charge(128 * items.len())?;
        let mapped = items
            .iter()
            .map(|&argument| self.push(Thunk::Mapped { function, argument }))
            .collect();
        Ok(Head::List(Rc::new(mapped)))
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
