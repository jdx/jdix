use super::{Eval, Head, Id};
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn sort(
        &mut self,
        compare: Id,
        list: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to sort"));
        };
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        let func = self.list_function(compare, depth, "function argument to sort")?;
        let bytes = size_of_val(items.as_slice());
        self.charge(bytes)?;
        // Demand the outer values in input order, even for a singleton or
        // a comparator that ignores one of its arguments.
        for &item in items.iter() {
            self.force(item, depth)?;
        }
        if items.len() == 1 {
            return Ok(Head::List(items));
        }

        // Merge sorted runs of doubling width. A user comparator can fail or
        // contradict itself, so don't rely on a total order or a Rust sort
        // callback that cannot return an error. Keep the original thunk IDs.
        self.charge(2 * bytes)?;
        let mut sorted = items.as_ref().clone();
        let mut merged = Vec::with_capacity(items.len());
        let mut width = 1;
        while width < sorted.len() {
            self.charge(bytes)?;
            merged.clear();
            for pair in sorted.chunks(width * 2) {
                let (mut left, mut right) = pair.split_at(width.min(pair.len()));
                while let ([a, rest_a @ ..], [b, rest_b @ ..]) = (left, right) {
                    // Only take from the right if it sorts strictly before
                    // the left. Equal keys retain their original order.
                    self.charge(128)?;
                    let partial = self.apply(func.clone(), *b, depth + 1)?;
                    let Head::Bool(before) = self.apply(partial, *a, depth + 1)? else {
                        return Err(Error::Type("boolean sort comparator result"));
                    };
                    if before {
                        merged.push(*b);
                        right = rest_b;
                    } else {
                        merged.push(*a);
                        left = rest_a;
                    }
                }
                merged.extend_from_slice(left);
                merged.extend_from_slice(right);
            }
            std::mem::swap(&mut sorted, &mut merged);
            width *= 2;
        }
        Ok(Head::List(Rc::new(sorted)))
    }
}
