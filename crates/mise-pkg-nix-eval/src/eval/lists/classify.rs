use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::rc::Rc;

impl<'a> Eval<'a> {
    // All four builtins check the callback before looking at the list,
    // including for empty lists. Only application demands a __functor hook.
    fn classifier(
        &mut self,
        function: Id,
        list: Id,
        depth: usize,
    ) -> Result<(Head<'a>, Rc<Vec<Id>>)> {
        let func = self.list_function(function, depth, "function argument to list operation")?;
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to list operation"));
        };
        Ok((func, items))
    }

    fn test_item(&mut self, predicate: &Head<'a>, item: Id, depth: usize) -> Result<bool> {
        self.charge(128)?;
        let Head::Bool(result) = self.apply(predicate.clone(), item, depth + 1)? else {
            return Err(Error::Type("boolean list predicate result"));
        };
        Ok(result)
    }

    pub(in crate::eval) fn quantify(
        &mut self,
        predicate: Id,
        list: Id,
        all: bool,
        depth: usize,
    ) -> Result<Head<'a>> {
        let (func, items) = self.classifier(predicate, list, depth)?;
        for &item in items.iter() {
            let result = self.test_item(&func, item, depth)?;
            if result != all {
                return Ok(Head::Bool(result));
            }
        }
        Ok(Head::Bool(all))
    }

    pub(in crate::eval) fn partition(
        &mut self,
        predicate: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let (func, items) = self.classifier(predicate, list, depth)?;
        let mut right = Vec::new();
        let mut wrong = Vec::new();
        for &item in items.iter() {
            // Even an ignoring predicate sees a previously forced item.
            self.force(item, depth)?;
            if self.test_item(&func, item, depth)? {
                right.push(item);
            } else {
                wrong.push(item);
            }
        }
        self.charge(2 * 128)?;
        let right = self.push(Thunk::Done(Head::List(Rc::new(right))));
        let wrong = self.push(Thunk::Done(Head::List(Rc::new(wrong))));
        Ok(Head::Set(Rc::new(vec![
            ("right".into(), right),
            ("wrong".into(), wrong),
        ])))
    }

    pub(in crate::eval) fn group_by(
        &mut self,
        key: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let (func, items) = self.classifier(key, list, depth)?;
        let mut groups = BTreeMap::new();
        for &item in items.iter() {
            self.charge(128)?;
            let Head::String(name) = self.apply(func.clone(), item, depth + 1)? else {
                return Err(Error::Type("string key from groupBy"));
            };
            self.charge_insert(&name, groups.len())?;
            groups.entry(name.text).or_insert_with(Vec::new).push(item);
        }
        let mut fields = Vec::new();
        for (name, values) in groups {
            self.charge(128 + name.len())?;
            let list = self.push(Thunk::Done(Head::List(Rc::new(values))));
            fields.push((name.to_string().into(), list));
        }
        Ok(Head::Set(Rc::new(fields)))
    }
}
