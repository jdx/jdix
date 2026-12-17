use super::{Eval, Head, Id};
use crate::{Error, Result};
use std::collections::VecDeque;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn generic_closure(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let start = self.closure_field(arg, "startSet", depth)?;
        let Head::List(items) = self.force(start, depth)? else {
            return Err(Error::Type("genericClosure startSet list"));
        };
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        let op = self.closure_field(arg, "operator", depth)?;
        let operator = self.list_function(op, depth, "genericClosure operator")?;

        self.charge(size_of_val(items.as_slice()))?;
        let mut pending = VecDeque::from_iter(items.iter().copied());
        let mut keys = Vec::new();
        let mut result = Vec::new();
        while let Some(item) = pending.pop_front() {
            self.charge(64)?;
            let key = self.closure_field(item, "key", depth)?;
            if !self.insert_closure_key(&mut keys, key, depth)? {
                continue;
            }
            result.push(item);
            let Head::List(children) = self.apply(operator.clone(), item, depth + 1)? else {
                return Err(Error::Type("genericClosure operator result list"));
            };
            // Nix forces each generated head immediately, but demands its
            // key only when the item reaches the front of the queue.
            for &child in children.iter() {
                self.charge(32)?;
                self.inspect(child, depth)?;
                pending.push_back(child);
            }
        }
        Ok(Head::List(Rc::new(result)))
    }

    fn closure_field(&mut self, set: Id, name: &str, depth: usize) -> Result<Id> {
        let fields = self.ordinary_fields(set, depth)?;
        self.lookup(&fields, name)?
            .ok_or_else(|| Error::Missing(name.into()))
    }

    // Key equivalence is defined by ordering, not ordinary equality.
    // A sorted index of thunk IDs permits fallible, metered comparisons
    // without eagerly materializing list keys or requiring Rust Ord.
    fn insert_closure_key(&mut self, keys: &mut Vec<Id>, id: Id, depth: usize) -> Result<bool> {
        let key = self.inspect(id, depth)?;
        let (mut low, mut high) = (0, keys.len());
        while low < high {
            self.charge(32)?;
            let mid = low + (high - low) / 2;
            let other = self.force(keys[mid], depth)?;
            if self.less(key.clone(), other.clone(), depth + 1)? {
                high = mid;
            } else if self.less(other, key.clone(), depth + 1)? {
                low = mid + 1;
            } else {
                return Ok(false);
            }
        }
        self.charge(size_of_val(&keys[low..]))?;
        keys.insert(low, id);
        Ok(true)
    }
}
