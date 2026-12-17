use super::{Env, Eval, Fields, Head, Id, Thunk};
use crate::parse::{Binding, Bindings, Expr, Param};
use crate::{Error, Result};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(super) fn bind(
        &mut self,
        fields: &'a Bindings,
        env: &Env<'a>,
        recursive: bool,
        depth: usize,
    ) -> Result<Rc<Fields<'a>>> {
        let mut ids = Fields::new();
        for (name, id) in fields.named.keys().zip(self.heap.len()..) {
            self.charge(128 + name.len())?;
            ids.push((name.as_str().into(), id));
        }
        // Only static names introduce lexical bindings, even in a recursive set.
        let ids = Rc::new(ids);
        let scope = if recursive {
            env.extend(ids.clone())
        } else {
            env.clone()
        };
        self.charge(128 * fields.sources.len())?;
        let source_base = self.heap.len() + ids.len();
        for (name, (binding, pos)) in &fields.named {
            self.note_position(pos)?;
            self.push(match binding {
                Binding::Value(expr) => Thunk::Pending(expr, scope.clone()),
                Binding::Outer(var) => Thunk::Pending(var, env.clone()),
                Binding::From(index) => Thunk::Inherited(source_base + index, name),
            });
        }
        for source in &fields.sources {
            self.push(Thunk::Pending(source, scope.clone()));
        }
        if fields.dynamic.is_empty() {
            return Ok(ids);
        }
        let mut all: BTreeMap<_, _> = ids.iter().cloned().collect();
        for (key, value, pos) in &fields.dynamic {
            let name = match self.evaluate(key, &scope, depth + 1)? {
                Head::Null => continue,
                Head::String(name) => name,
                _ => return Err(Error::Type("string or null attribute name")),
            };
            self.charge_insert(&name, all.len())?;
            self.note_position(pos)?;
            let id = self.push(Thunk::Pending(value, scope.clone()));
            if all.insert(Cow::Owned(name.to_string()), id).is_some() {
                return Err(Error::Duplicate(name.to_string()));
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
        // Nix evaluates the right operand first. Merge a pair directly
        // from sorted fields, preserving the winning thunk on collisions.
        if let [left, right] = terms {
            let right = self.update_operand(right, env, depth)?;
            let left = self.update_operand(left, env, depth)?;
            if left.is_empty() {
                return Ok(Head::Set(right));
            }
            if right.is_empty() {
                return Ok(Head::Set(left));
            }
            return self.merge_fields(&left, &right);
        }

        // Keep flat chains in one map to avoid quadratic intermediate copies.
        let mut merged = BTreeMap::new();
        for term in terms.iter().rev() {
            let fields = self.update_operand(term, env, depth)?;
            for (name, id) in fields.iter() {
                self.charge_insert(name, merged.len())?;
                merged.entry(name.clone()).or_insert(*id);
            }
        }
        Ok(Head::Set(Rc::new(merged.into_iter().collect())))
    }

    fn update_operand(
        &mut self,
        term: &'a Expr,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Rc<Fields<'a>>> {
        match self.evaluate(term, env, depth + 1)? {
            Head::Set(fields) => Ok(fields),
            Head::Builtins | Head::Recipe(_) => {
                Err(Error::Unsupported("updating builtins or derivations"))
            }
            _ => Err(Error::Type("attribute set operands for //")),
        }
    }

    fn merge_fields(
        &mut self,
        mut left: &[(Cow<'a, str>, Id)],
        mut right: &[(Cow<'a, str>, Id)],
    ) -> Result<Head<'a>> {
        // Reserve once, accounting for both slices even when keys overlap.
        self.charge(size_of_val(left) + size_of_val(right))?;
        let mut result = Fields::with_capacity(left.len() + right.len());
        while let (Some((a, xs)), Some((b, ys))) = (left.split_first(), right.split_first()) {
            self.charge(1 + a.0.len().min(b.0.len()))?;
            let order = a.0.cmp(&b.0);
            if order != Ordering::Greater {
                left = xs;
            }
            let field = if order == Ordering::Less {
                a
            } else {
                right = ys;
                b
            };
            self.charge(field.0.len())?;
            result.push(field.clone());
        }
        for field in left.iter().chain(right) {
            self.charge(field.0.len())?;
            result.push(field.clone());
        }
        Ok(Head::Set(Rc::new(result)))
    }

    pub(super) fn apply(&mut self, func: Head<'a>, arg: Id, depth: usize) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        match func {
            Head::Closure(param, body, env) => {
                let scope = self.bind_argument(param, arg, &env, depth)?;
                self.evaluate(body, &scope, depth + 1)
            }
            Head::Primitive(op) => self.apply_primitive(op, arg, depth),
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
            Param::Name(name) => [(name.as_str().into(), arg)].into(),
            Param::Fields { names, open, alias } => {
                let fields = match self.force(arg, depth)? {
                    Head::Set(fields) => fields,
                    Head::FlakeSelf(flake) if *open => {
                        // An open pattern needs only the requested keys. Keep the
                        // original thunk IDs and leave the alias bound to arg.
                        let mut requested = Fields::new();
                        for name in names.keys() {
                            self.charge(64 + name.len())?;
                            if let Some(id) = self.flake_field(&flake, name)? {
                                requested.push((name.as_str().into(), id));
                            }
                        }
                        Rc::new(requested)
                    }
                    Head::FlakeSelf(_) => return Err(Error::Unsupported("closed flake pattern")),
                    _ => return Err(Error::Type("attribute set argument")),
                };
                let mut bindings = Fields::new();
                for (name, (default, _)) in names {
                    self.charge(64 + name.len())?;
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
                    bindings.push((name.as_str().into(), id));
                }
                if !open && fields.len() != names.len() - defaults.len() {
                    for (name, _) in fields.iter() {
                        if self.lookup(&bindings, name)?.is_none() {
                            return Err(Error::Unexpected(name.to_string()));
                        }
                    }
                }
                // The alias names the raw argument. It is not an accepted
                // keyword and does not acquire any absent default fields.
                if let Some(name) = alias {
                    self.charge_insert(name, bindings.len())?;
                    let position =
                        bindings.partition_point(|(key, _)| key.as_ref() < name.as_str());
                    bindings.insert(position, (name.as_str().into(), arg));
                }
                bindings
            }
        };
        // Install all parameters before capturing the scope for defaults.
        // A missing field can refer to any sibling, including a later default.
        let scope = env.extend(Rc::new(bindings));
        self.heap.extend(
            defaults
                .into_iter()
                .map(|expr| Thunk::Pending(expr, scope.clone())),
        );
        Ok(scope)
    }
}
