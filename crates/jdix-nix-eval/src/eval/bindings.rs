use super::{Env, Eval, FieldName, Fields, Frame, Head, Id, Thunk};
use crate::parse::{Binding, Bindings, Definition, Expr, Let, Param};
use crate::{Error, Result};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(super) fn bind_let(&mut self, fields: &'a Let, env: &Env<'a>) -> Result<Env<'a>> {
        self.charge(128 * fields.named.len())?;
        for (name, _) in &fields.named {
            self.charge(name.len())?;
        }
        let scope = env.extend(Frame::Let(fields, self.heap.len()));
        self.bind_static(fields.iter(), &fields.sources, env, &scope)?;
        Ok(scope)
    }

    // Keep the names in lookup order. Both the let frame and the set
    // bindings have already reserved these exact indices for their thunks.
    fn bind_static(
        &mut self,
        named: impl ExactSizeIterator<Item = (&'a String, &'a Definition)>,
        sources: &'a [Expr],
        env: &Env<'a>,
        scope: &Env<'a>,
    ) -> Result<()> {
        self.charge(128 * sources.len())?;
        let source_base = self.heap.len() + named.len();
        for (name, (binding, pos)) in named {
            self.note_position(pos)?;
            self.push(match binding {
                Binding::Value(expr) => Thunk::Pending(expr, scope.clone()),
                Binding::Outer(var) => Thunk::Pending(var, env.clone()),
                Binding::From(index) => Thunk::Inherited(source_base + index, name),
            });
        }
        for source in sources {
            self.push(Thunk::Pending(source, scope.clone()));
        }
        Ok(())
    }

    pub(super) fn bind(
        &mut self,
        fields: &'a Bindings,
        env: &Env<'a>,
        recursive: bool,
        depth: usize,
    ) -> Result<Rc<Fields<'a>>> {
        self.charge(128 * fields.named.len())?;
        let mut ids = Vec::with_capacity(fields.named.len());
        for (name, id) in fields.named.keys().zip(self.heap.len()..) {
            self.charge(name.len())?;
            ids.push((self.names.parsed(name), id));
        }
        // Only static names introduce lexical bindings, even in a recursive set.
        let ids = Rc::new(Fields::Flat(ids));
        let scope = if recursive {
            env.extend(Frame::Shared(ids.clone()))
        } else {
            env.clone()
        };
        self.bind_static(fields.named.iter(), &fields.sources, env, &scope)?;
        if fields.dynamic.is_empty() {
            return Ok(ids);
        }
        // The set is still being made, from names in its own source.
        let mut all: BTreeMap<_, _> = ids.iter_unobserved().cloned().collect();
        for (key, value, pos) in &fields.dynamic {
            let name = match self.evaluate(key, &scope, depth + 1)? {
                Head::Null => continue,
                other => other.plain_key("string or null attribute name")?,
            };
            self.charge_insert(&name, all.len())?;
            self.note_position(pos)?;
            let id = self.push(Thunk::Pending(value, scope.clone()));
            if all.insert(name.clone(), id).is_some() {
                return Err(Error::Duplicate(
                    String::from_utf8_lossy(&name).into_owned(),
                ));
            }
        }
        Ok(Rc::new(all.into_iter().collect()))
    }

    pub(super) fn update(
        &mut self,
        terms: &'a [Expr],
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        self.update_fields(terms, env, depth).map(Head::Set)
    }

    fn update_fields(
        &mut self,
        terms: &'a [Expr],
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Rc<Fields<'a>>> {
        if let [term] = terms {
            return match self.evaluate(term, env, depth + 1)? {
                Head::Set(fields) => Ok(fields),
                #[cfg(feature = "verified-sources")]
                Head::Builtins if self.builtin_namespace() => self.builtin_fields(),
                Head::Builtins | Head::Recipe(_) => {
                    Err(Error::Unsupported("updating builtins or derivations"))
                }
                _ => Err(Error::Type("attribute set operands for //")),
            };
        }
        if terms.is_empty() {
            return Ok(Rc::default());
        }

        // The operands are already sorted. Merge a flat chain in balanced
        // halves so each field is copied at most once per level. Evaluate
        // the right half first, retaining the rightmost thunk on collisions.
        let (left, right) = terms.split_at(terms.len() / 2);
        let right = self.update_fields(right, env, depth)?;
        let left = self.update_fields(left, env, depth)?;
        if left.is_empty() {
            return Ok(right);
        }
        if right.is_empty() {
            return Ok(left);
        }
        self.observe_update(&left, &right)?;
        // Every path pays for what it allocates first. The binary and linear
        // paths compare the same keys as if both sets were contiguous.
        let whole = (left.len() + right.len()) * size_of::<(FieldName, Id)>();
        let large = left.len().max(right.len());
        let small = left.len().min(right.len());
        if small.saturating_mul(large.ilog2() as usize + 1) < large {
            // Keep small, frequent updates contiguous. Large nixpkgs overlays
            // commonly update a handful of keys in tens of thousands.
            if large < 4096
                && let (Fields::Flat(a), Fields::Flat(b)) = (left.as_ref(), right.as_ref())
            {
                self.charge(whole)?;
                return self.small_update(a, b);
            }
            return self.sparse_update(left, right);
        }
        self.charge(whole)?;
        if let (Fields::Flat(a), Fields::Flat(b)) = (left.as_ref(), right.as_ref()) {
            return self.merge_dense(a.iter(), b.iter(), left.len() + right.len());
        }
        // `observe_update` above has recorded what the result no longer shows.
        let (a, b) = (left.iter_unobserved(), right.iter_unobserved());
        self.merge_dense(a, b, left.len() + right.len())
    }

    pub(super) fn small_update(
        &mut self,
        left: &[(FieldName<'a>, Id)],
        right: &[(FieldName<'a>, Id)],
    ) -> Result<Rc<Fields<'a>>> {
        let small_is_right = left.len() >= right.len();
        let (mut large, small) = if small_is_right {
            (left, right)
        } else {
            (right, left)
        };
        let mut result = Vec::with_capacity(left.len() + right.len());
        for field in small {
            let (index, found) = self.field_index(large, &field.0)?;
            let (prefix, rest) = large.split_at(index);
            result.extend_from_slice(prefix);
            if !found || small_is_right {
                result.push(field.clone());
                large = &rest[usize::from(found)..];
            } else {
                large = rest;
            }
        }
        result.extend_from_slice(large);
        Ok(Rc::new(Fields::Flat(result)))
    }

    fn merge_dense<'s>(
        &mut self,
        left: impl Iterator<Item = &'s (FieldName<'a>, Id)>,
        right: impl Iterator<Item = &'s (FieldName<'a>, Id)>,
        cap: usize,
    ) -> Result<Rc<Fields<'a>>>
    where
        'a: 's,
    {
        let mut result = Vec::with_capacity(cap);
        let (mut left, mut right) = (left.peekable(), right.peekable());
        while let (Some(&a), Some(&b)) = (left.peek(), right.peek()) {
            self.charge(1 + a.0.len().min(b.0.len()))?;
            let order = a.0.cmp(&b.0);
            if order != Ordering::Greater {
                left.next();
            }
            let field = if order == Ordering::Less {
                a
            } else {
                right.next();
                b
            };
            self.charge(field.0.len())?;
            result.push(field.clone());
        }
        for field in left.chain(right) {
            self.charge(field.0.len())?;
            result.push(field.clone());
        }
        Ok(Rc::new(Fields::Flat(result)))
    }

    pub(super) fn apply(&mut self, func: Head<'a>, arg: Id, depth: usize) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        match func {
            Head::Closure(lambda, env) => {
                let scope = self.bind_argument(&lambda.param, arg, &env, depth)?;
                self.evaluate(&lambda.body, &scope, depth + 1)
            }
            Head::Primitive(op) => self.apply_primitive(op, arg, depth + self.builtin_depth),
            Head::Set(fields) => {
                let id = self
                    .lookup(&fields, "__functor")?
                    .ok_or(Error::Type("function"))?;
                // Supply the actual receiver, including any updates, while
                // preserving the field thunks and the caller's lazy argument.
                // Both the hook and its result may themselves be callable sets.
                self.charge(128)?;
                let hook = self.force(id, depth + 1)?;
                let receiver = self.push(Thunk::Done(Head::Set(fields)));
                let step = self.apply(hook, receiver, depth + 1)?;
                self.apply(step, arg, depth + 1)
            }
            _ => Err(Error::Type("function")),
        }
    }

    fn bind_argument(
        &mut self,
        param: &'a Param,
        arg: Id,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Env<'a>> {
        let mut defaults = Vec::new();
        let bindings = match param {
            Param::Name(name) => {
                self.charge(name.len())?;
                return Ok(env.extend(Frame::Argument(name, arg)));
            }
            Param::Fields { names, open, alias } => {
                let fields = match self.force(arg, depth)? {
                    Head::Set(fields) => fields,
                    Head::FlakeSelf(flake) if *open => {
                        // An open pattern needs only the requested keys. Keep the
                        // original thunk IDs and leave the alias bound to arg.
                        let mut requested = Vec::new();
                        for name in names.keys() {
                            self.charge(64 + name.len())?;
                            if let Some(id) = self.flake_field(&flake, name)? {
                                requested.push((self.names.parsed(name), id));
                            }
                        }
                        Rc::new(Fields::Flat(requested))
                    }
                    Head::FlakeSelf(_) => return Err(Error::Unsupported("closed flake pattern")),
                    _ => return Err(Error::Type("attribute set argument")),
                };
                self.charge(64 * names.len())?;
                let mut bindings = Vec::with_capacity(names.len() + usize::from(alias.is_some()));
                for (name, (default, _)) in names {
                    self.charge(name.len())?;
                    let id = match self.lookup(&fields, name)? {
                        Some(id) => id,
                        None => {
                            let expr = default
                                .as_ref()
                                .ok_or_else(|| Error::Missing(name.clone()))?;
                            self.charge(128)?;
                            let id = self.heap.len() + defaults.len();
                            defaults.push(expr);
                            id
                        }
                    };
                    bindings.push((name, id));
                }
                // A closed pattern also tests that no other field exists.
                if !open {
                    let given = self.all_certain(&fields)?;
                    if fields.len() != names.len() - defaults.len() {
                        for (name, _) in given {
                            if !self.field_index(&bindings, name)?.1 {
                                return Err(Error::Unexpected(name.to_string()));
                            }
                        }
                    }
                }
                // The alias names the raw argument. It is not an accepted
                // keyword and does not acquire any absent default fields.
                if let Some(name) = alias {
                    self.charge_insert(name, bindings.len())?;
                    let position = bindings.partition_point(|(key, _)| *key < name);
                    bindings.insert(position, (name, arg));
                }
                bindings
            }
        };
        // Install all parameters before capturing the scope for defaults.
        // A missing field can refer to any sibling, including a later default.
        let scope = env.extend(Frame::Pattern(bindings.into_boxed_slice()));
        self.heap.extend(
            defaults
                .into_iter()
                .map(|expr| Thunk::Pending(expr, scope.clone())),
        );
        Ok(scope)
    }
}
