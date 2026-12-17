use super::{Env, Eval, FieldName, Head, Id, Scope};
use crate::parse::LexicalSlot;
use crate::{Error, Result};
use std::cell::Cell;
use std::cmp::Ordering;

fn frames<'s, 'a>(env: &'s Env<'a>) -> impl Iterator<Item = &'s Scope<'a>> {
    std::iter::successors(Some(env.as_ref()), |scope| scope.parent.as_deref())
}

impl<'a> Eval<'a> {
    pub(super) fn lookup(
        &mut self,
        fields: &[(FieldName<'_>, Id)],
        name: &str,
    ) -> Result<Option<Id>> {
        let (index, found) = self.field_index(fields, name)?;
        Ok(found.then(|| fields[index].1))
    }

    // Charge before each comparison, including repeated long common prefixes.
    // Return the insertion index and whether the key exists.
    pub(super) fn field_index(
        &mut self,
        fields: &[(FieldName<'_>, Id)],
        name: &str,
    ) -> Result<(usize, bool)> {
        let mut start = 0;
        let mut end = fields.len();
        while start < end {
            let mid = start.midpoint(end);
            let key = &fields[mid].0;
            self.charge(1 + key.len().min(name.len()))?;
            match name.cmp(key) {
                Ordering::Equal => return Ok((mid, true)),
                Ordering::Less => end = mid,
                Ordering::Greater => start = mid + 1,
            }
        }
        Ok((start, false))
    }

    // Every call of a lambda binds the same sorted parameter names, including
    // defaults and aliases. Only static bindings enter recursive scopes.
    // The field at a given lexical address can hold a different thunk each
    // time, so always read the current frame, even for a cached address.
    pub(super) fn variable(
        &mut self,
        name: &str,
        env: &Env<'a>,
        cache: &Cell<Option<LexicalSlot>>,
    ) -> Result<Option<Id>> {
        if let Some(slot) = cache.get() {
            self.charge(1 + slot.parents as usize)?;
            let (_, id) = frames(env)
                .nth(slot.parents as usize)
                .and_then(|scope| scope.fields.get(slot.index as usize))
                .ok_or_else(|| Error::Undefined(name.to_owned()))?;
            return Ok(Some(*id));
        }
        let result = self.lexical(name, env)?;
        // Keep the standalone evaluator's comparison budget unchanged.
        // Only cache a lexical hit. A dynamic with scope can expose different
        // keys on the next call.
        #[cfg(feature = "verified-sources")]
        if self.archive_mode() {
            cache.set(result.map(|(slot, _)| slot));
        }
        Ok(result.map(|(_, id)| id))
    }

    pub(super) fn lexical(
        &mut self,
        name: &str,
        env: &Env<'a>,
    ) -> Result<Option<(LexicalSlot, Id)>> {
        for (parents, frame) in frames(env).enumerate() {
            if let (index, true) = self.field_index(&frame.fields, name)? {
                return Ok(Some((
                    LexicalSlot {
                        parents: parents.try_into().map_err(|_| Error::Limit)?,
                        index: index.try_into().map_err(|_| Error::Limit)?,
                    },
                    frame.fields[index].1,
                )));
            }
        }
        Ok(None)
    }

    pub(super) fn resolve_with(
        &mut self,
        name: &str,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        // Only consult the nearest dynamic scopes after all lexical bindings
        // have been checked, and only demand a scope as far as a set.
        for source in frames(env).filter_map(|scope| scope.with_source) {
            let set = self.force(source, depth)?;
            match set {
                Head::Set(fields) => {
                    if let Some(id) = self.lookup(&fields, name)? {
                        return self.force(id, depth);
                    }
                }
                Head::FlakeSelf(flake) => {
                    self.charge(1 + name.len())?;
                    if let Some(id) = self.flake_field(&flake, name)? {
                        return self.force(id, depth);
                    }
                }
                Head::Builtins => {
                    if let Some(value) = self.try_select(&set, name, depth)? {
                        return Ok(value);
                    }
                }
                Head::Recipe(_) => {
                    return Err(Error::Unsupported("derivation attribute selection"));
                }
                _ => return Err(Error::Type("attribute set in with")),
            }
        }
        Err(Error::Undefined(name.into()))
    }
}
