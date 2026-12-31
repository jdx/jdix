use super::{Env, Eval, Fields, Frame, Head, Id, Scope};
use crate::parse::LexicalSlot;
use crate::{Error, Result};
use std::cell::Cell;
use std::cmp::Ordering;

pub(super) fn frames<'s, 'a>(env: &'s Env<'a>) -> impl Iterator<Item = &'s Scope<'a>> {
    std::iter::successors(Some(env.as_ref()), |scope| scope.parent.as_deref())
}

impl<'a> Eval<'a> {
    /// Find a field by name. This tells the caller whether it exists, so a
    /// field that Nix might omit is refused.
    pub(super) fn lookup(
        &mut self,
        fields: &Fields<'a>,
        name: impl AsRef<[u8]>,
    ) -> Result<Option<Id>> {
        let name = name.as_ref();
        self.observe_name(fields, name)?;
        let found = self.find(fields, name)?;
        if let Some(id) = found {
            self.certain(id)?;
        }
        Ok(found)
    }

    /// Like `lookup`, but also finds a field that Nix might omit. The
    /// caller must not let its result depend on whether the field exists.
    pub(super) fn find(
        &mut self,
        fields: &Fields<'a>,
        name: impl AsRef<[u8]>,
    ) -> Result<Option<Id>> {
        let name = name.as_ref();
        match fields {
            Fields::Flat(v) => {
                let (index, found) = self.field_index(v, name)?;
                Ok(found.then(|| v[index].1))
            }
            _ => {
                let (index, found) = fields.index_from(self, 0, name)?;
                Ok(found.then(|| fields[index].1))
            }
        }
    }

    // Charge before each comparison, including repeated long common prefixes.
    // Return the insertion index and whether the key exists.
    pub(super) fn field_index<T>(
        &mut self,
        fields: &[(impl AsRef<[u8]>, T)],
        name: impl AsRef<[u8]>,
    ) -> Result<(usize, bool)> {
        self.key_index(0, fields.len(), name.as_ref(), |i| fields[i].0.as_ref())
    }

    #[inline]
    pub(super) fn key_index<'s>(
        &mut self,
        mut start: usize,
        mut end: usize,
        name: &[u8],
        at: impl Fn(usize) -> &'s [u8],
    ) -> Result<(usize, bool)> {
        while start < end {
            let mid = start.midpoint(end);
            let key = at(mid);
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
            let scope = frames(env)
                .nth(slot.parents as usize)
                .ok_or_else(|| Error::Undefined(name.to_owned()))?;
            // An ordinary import of the same file cached a global here. This
            // scopedImport can shadow it, so search again.
            if !matches!(scope.frame, Frame::Import(_)) {
                let id = scope
                    .binding(slot.index as usize)
                    .ok_or_else(|| Error::Undefined(name.to_owned()))?;
                return Ok(Some(id));
            }
        }
        let result = self.lexical(name, env)?;
        // Keep the standalone evaluator's comparison budget unchanged.
        // Only cache a lexical hit. A dynamic with scope can expose different
        // keys on the next call. All imports of a file share its syntax, so
        // never cache an address in or beyond the scope of a scopedImport.
        #[cfg(feature = "verified-sources")]
        if self.archive_mode()
            && let Some((slot, ..)) = result
            && !frames(env)
                .take(slot.parents as usize + 1)
                .any(|scope| matches!(scope.frame, Frame::Import(_)))
        {
            cache.set(Some(slot));
        }
        Ok(result.map(|(_, id, _)| id))
    }

    /// The innermost lexical binding of a name, with its scope. Every scope
    /// passed on the way costs work, even one that cannot bind the name.
    pub(super) fn lexical<'s>(
        &mut self,
        name: &str,
        env: &'s Env<'a>,
    ) -> Result<Option<(LexicalSlot, Id, &'s Scope<'a>)>> {
        for (parents, scope) in frames(env).enumerate() {
            self.charge(1)?;
            let (index, id) = match &scope.frame {
                Frame::With(_) => continue,
                Frame::Argument(key, id) => {
                    // Charge the same comparison as a one-entry set.
                    self.charge(1 + key.len().min(name.len()))?;
                    if *key != name {
                        continue;
                    }
                    (0, *id)
                }
                Frame::Let(fields, base) => {
                    let (index, true) = self.field_index(&fields.named, name)? else {
                        continue;
                    };
                    (index, base + index)
                }
                Frame::Pattern(bindings) => {
                    let (index, true) = self.field_index(bindings, name)? else {
                        continue;
                    };
                    (index, bindings[index].1)
                }
                Frame::Shared(fields) | Frame::Import(fields) => {
                    let (index, true) = fields.index_from(self, 0, name)? else {
                        continue;
                    };
                    (index, fields[index].1)
                }
            };
            return Ok(Some((
                LexicalSlot {
                    parents: parents.try_into().map_err(|_| Error::Limit)?,
                    index: index.try_into().map_err(|_| Error::Limit)?,
                },
                id,
                scope,
            )));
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
        for scope in frames(env) {
            let Frame::With(source) = scope.frame else {
                continue;
            };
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
        #[cfg(feature = "verified-sources")]
        {
            self.locate_use(crate::parse::uses::variable(name));
            self.miss = Some(super::similar::Miss::Variable(env.clone()));
        }
        Err(Error::Undefined(name.into()))
    }
}

#[test]
fn an_argument_costs_the_same_to_search_as_one_shared_field() {
    use std::rc::Rc;

    let (expr, order) = crate::parse::parse("1").unwrap();
    let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
    let single = env.extend(Frame::Argument("param", 0));
    let shared = env.extend(Frame::Shared(Rc::new(vec![("param".into(), 0)].into())));
    for name in ["param", "par", "parameter", "builtins"] {
        let before = eval.budget;
        let arg = eval.lexical(name, &single).unwrap();
        let between = eval.budget;
        let field = eval.lexical(name, &shared).unwrap();
        assert_eq!(before - between, between - eval.budget);
        let address = |(slot, id, _): (LexicalSlot, Id, &Scope)| (slot.parents, slot.index, id);
        assert_eq!(arg.map(address), field.map(address));
    }
}

#[test]
fn pattern_bindings_preserve_lexical_addresses_and_charges() {
    use std::rc::Rc;

    let names = ["a".to_owned(), "alias".to_owned(), "longer".to_owned()];
    let (expr, order) = crate::parse::parse("1").unwrap();
    let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
    let pattern = env.extend(Frame::Pattern(Box::new([
        (&names[0], 3),
        (&names[1], 0),
        (&names[2], 15),
    ])));
    let shared = env.extend(Frame::Shared(Rc::new(
        vec![("a".into(), 3), ("alias".into(), 0), ("longer".into(), 15)].into(),
    )));
    for name in ["a", "alias", "longer", "b", "missing", "builtins"] {
        let before = eval.budget;
        let binding = eval.lexical(name, &pattern).unwrap();
        let between = eval.budget;
        let field = eval.lexical(name, &shared).unwrap();
        assert_eq!(before - between, between - eval.budget);
        let address = |(slot, id, _): (LexicalSlot, Id, &Scope)| (slot.parents, slot.index, id);
        assert_eq!(binding.map(address), field.map(address));
        if let Some((0, index, id)) = binding.map(address) {
            assert_eq!(pattern.binding(index as usize), Some(id));
        }
    }
}

#[test]
fn looking_for_a_replaced_operator_charges_every_scope() {
    // The binding makes the evaluator look for replacements at all.
    let (expr, order) = crate::parse::parse("let __sub = 1; in 1").unwrap();
    let (mut eval, globals) = Eval::new(&expr, &order, false, None).unwrap();
    let bound = globals.extend(Frame::Argument("__sub", 7));
    for (outer, found) in [(&globals, None), (&bound, Some(7))] {
        for frame in [|| Frame::With(0), || Frame::Pattern(Box::new([]))] {
            let mut cost = |scopes: usize| {
                let env = (0..scopes).fold(outer.clone(), |env, _| env.extend(frame()));
                let before = eval.budget;
                assert_eq!(eval.redefined("__sub", &env), Ok(found));
                before - eval.budget
            };
            assert_eq!(cost(1000) - cost(0), 1000);
        }
    }
}
