use super::{Eval, Fields, Head, Id, Thunk};
use crate::{Error, Result};

fn comparable_by_identity(value: &Head<'_>) -> bool {
    !matches!(
        value,
        Head::Path(_) | Head::FlakeSelf(_) | Head::Raw(..) | Head::RawPath(..)
    )
}

impl<'a> Eval<'a> {
    pub(super) fn elem(&mut self, key: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to elem"));
        };
        // Like nested list equality, membership observes shared thunk
        // identity. An empty list never demands the key.
        for &item in items.iter() {
            if self.equal_item(key, item, depth + 1)? {
                return Ok(Head::Bool(true));
            }
        }
        Ok(Head::Bool(false))
    }

    fn equal_item(&mut self, left: Id, right: Id, depth: usize) -> Result<bool> {
        self.charge(32)?;
        let lhs = self.inspect(left, depth)?;
        let rhs = self.inspect(right, depth)?;
        // Nix uses identity only within a container, and only after both
        // elements have been forced. A shared throw still raises its error.
        if comparable_by_identity(&lhs) && self.identity(left) == self.identity(right) {
            return Ok(true);
        }
        self.equal(lhs, rhs, depth)
    }

    // A set can share its field vector with another value even when the
    // outer thunk IDs differ. Each field then has the same ID on both
    // sides. Only skip sorting and inspection if every field has already
    // been forced and inspecting it would do nothing. In particular,
    // recipes may have deferred output checks even when cached.
    fn cached_fields_equal(&mut self, fields: &Fields<'a>) -> Result<bool> {
        for (_, id) in fields.iter() {
            self.charge(32)?;
            let Thunk::Done(value) = &self.heap[self.identity(*id)] else {
                return Ok(false);
            };
            if matches!(value, Head::Recipe(_)) || !comparable_by_identity(value) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn less(&mut self, left: Head<'a>, right: Head<'a>, depth: usize) -> Result<bool> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        match (left.without_context(), right.without_context()) {
            (Head::Int(a), Head::Int(b)) => Ok(a < b),
            (Head::Float(a), Head::Float(b)) => Ok(a < b),
            (Head::Int(a), Head::Float(b)) => Ok((a as f64) < b),
            (Head::Float(a), Head::Int(b)) => Ok(a < b as f64),
            (
                a @ (Head::String(_) | Head::ByteString(..)),
                b @ (Head::String(_) | Head::ByteString(..)),
            ) => {
                let left = match &a {
                    Head::String(s) => s.as_bytes(),
                    Head::ByteString(b, _) => b,
                    _ => unreachable!("matched above"),
                };
                let right = match &b {
                    Head::String(s) => s.as_bytes(),
                    Head::ByteString(b, _) => b,
                    _ => unreachable!("matched above"),
                };
                self.charge(left.len().min(right.len()))?;
                Ok(left < right)
            }
            (Head::List(a), Head::List(b)) => {
                // Equal prefixes need not themselves be orderable. Only
                // force elements through the first difference.
                for (&x, &y) in a.iter().zip(b.iter()) {
                    if !self.equal_item(x, y, depth + 1)? {
                        let left = self.force(x, depth + 1)?;
                        let right = self.force(y, depth + 1)?;
                        return self.less(left, right, depth + 1);
                    }
                }
                Ok(a.len() < b.len())
            }
            _ => Err(Error::Type("orderable operands of compatible types")),
        }
    }

    pub(super) fn equal(&mut self, left: Head<'a>, right: Head<'a>, depth: usize) -> Result<bool> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        match (left.without_context(), right.without_context()) {
            (Head::Null, Head::Null) | (Head::Builtins, Head::Builtins) => Ok(true),
            (Head::Bool(a), Head::Bool(b)) => Ok(a == b),
            (Head::Int(a), Head::Int(b)) => Ok(a == b),
            (Head::Float(a), Head::Float(b)) => Ok(a == b),
            // Nix promotes only mixed operands. Above 2^53 this relation
            // need not be transitive, so it must stay separate from Rust Eq.
            (Head::Float(f), Head::Int(i)) | (Head::Int(i), Head::Float(f)) => Ok(f == i as f64),
            (
                a @ (Head::String(_) | Head::ByteString(..)),
                b @ (Head::String(_) | Head::ByteString(..)),
            ) => {
                let left = match &a {
                    Head::String(s) => s.as_bytes(),
                    Head::ByteString(b, _) => b,
                    _ => unreachable!("matched above"),
                };
                let right = match &b {
                    Head::String(s) => s.as_bytes(),
                    Head::ByteString(b, _) => b,
                    _ => unreachable!("matched above"),
                };
                self.charge(left.len().min(right.len()))?;
                Ok(left == right)
            }
            (Head::List(a), Head::List(b)) => {
                if a.len() != b.len() {
                    return Ok(false);
                }
                for (&x, &y) in a.iter().zip(b.iter()) {
                    if !self.equal_item(x, y, depth + 1)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Head::Set(a), Head::Set(b)) => {
                // Ordinary sets marked as derivations can carry plain output
                // paths. A real recipe would require store identity instead.
                if self.is_derivation(&a, depth)?
                    && self.is_derivation(&b, depth)?
                    && let (Some(x), Some(y)) =
                        (self.lookup(&a, "outPath")?, self.lookup(&b, "outPath")?)
                {
                    return self.equal_item(x, y, depth + 1);
                }
                if !self.same_size(&a, &b)? {
                    return Ok(false);
                }
                if std::rc::Rc::ptr_eq(&a, &b) && self.cached_fields_equal(&a)? {
                    return Ok(true);
                }
                let left = self.identifier_order(&a)?;
                let right = self.identifier_order(&b)?;
                for ((ka, x), (kb, y)) in left.into_iter().zip(right) {
                    self.charge(1 + ka.len().min(kb.len()))?;
                    if ka != kb || !self.equal_item(x, y, depth + 1)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Head::FlakeSelf(flake), Head::Set(set)) => {
                self.compare_flake_set(&flake.fields, &set, true, depth)
            }
            (Head::Set(set), Head::FlakeSelf(flake)) => {
                self.compare_flake_set(&flake.fields, &set, false, depth)
            }
            (Head::FlakeSelf(_), _) | (_, Head::FlakeSelf(_)) => {
                Err(Error::Unsupported("flake self comparison"))
            }
            #[cfg(feature = "verified-sources")]
            (Head::LexicalPath(a, _), Head::LexicalPath(b, _)) => {
                self.charge(a.len() + b.len())?;
                Ok(a == b)
            }
            #[cfg(feature = "verified-sources")]
            (Head::LexicalPath(name, _), Head::Path(path))
            | (Head::Path(path), Head::LexicalPath(name, _)) => {
                self.charge(128 + path.target_len())?;
                let (tree, relative) = path.target();
                let root = self.source_root(tree)?;
                Ok(if relative.is_empty() {
                    name.as_ref() == root
                } else {
                    name.strip_prefix(root).and_then(|s| s.strip_prefix('/'))
                        == Some(relative.as_ref())
                })
            }
            (Head::Path(a), Head::Path(b)) => {
                self.charge(128 + a.target_len() + b.target_len())?;
                let (left_tree, left) = a.target();
                let (right_tree, right) = b.target();
                // Distinct bundle slots can represent the same Nix store path.
                if left_tree != right_tree {
                    return Err(Error::Unsupported("cross-tree path comparison"));
                }
                Ok(left == right)
            }
            (Head::Path(_), Head::String(_) | Head::ByteString(..))
            | (Head::String(_) | Head::ByteString(..), Head::Path(_)) => Ok(false),
            #[cfg(feature = "verified-sources")]
            (Head::Path(_), _) | (_, Head::Path(_)) if self.path_mode() => Ok(false),
            (Head::Path(_) | Head::Raw(..) | Head::RawPath(..), _)
            | (_, Head::Path(_) | Head::Raw(..) | Head::RawPath(..)) => {
                Err(Error::Unsupported("path comparison"))
            }
            (Head::Recipe(_), _) | (_, Head::Recipe(_)) => {
                Err(Error::Unsupported("derivation comparison"))
            }
            (Head::Builtins, Head::Set(_)) | (Head::Set(_), Head::Builtins) => {
                Err(Error::Unsupported("builtins comparison"))
            }
            // Different types and directly compared functions are unequal.
            _ => Ok(false),
        }
    }

    // A flake has every declared output key, plus its structural fields.
    // Metadata can add keys or replace their values. Only a strict lower
    // bound proves inequality without enumerating the missing metadata.
    fn compare_flake_set(
        &mut self,
        declared: &Fields<'a>,
        other: &Fields<'a>,
        flake_first: bool,
        depth: usize,
    ) -> Result<bool> {
        // As for ordinary sets, Nix tests the left type tag first, before
        // comparing sizes. Two derivations may compare by outPath alone.
        let (left, right) = if flake_first {
            (declared, other)
        } else {
            (other, declared)
        };
        if self.is_derivation(left, depth)? && self.is_derivation(right, depth)? {
            return Err(Error::Unsupported("flake derivation comparison"));
        }
        let mut minimum = declared.len() - self.optional_count(declared)?;
        for key in ["_type", "inputs", "outputs"] {
            if self.lookup(declared, key)?.is_none() {
                minimum += 1;
            }
        }
        if other.len() < minimum {
            Ok(false)
        } else {
            Err(Error::Unsupported("flake self comparison"))
        }
    }

    pub(super) fn identifier_order<'s>(
        &mut self,
        fields: &'s Fields<'a>,
    ) -> Result<Vec<(&'s [u8], Id)>> {
        let mut sorted = Vec::new();
        for (name, id) in fields.iter() {
            self.charge(64 + name.len())?;
            sorted.push((name.as_bytes(), *id));
        }
        sorted.sort_by_cached_key(|(name, _)| {
            std::str::from_utf8(name).map_or(usize::MAX, |s| self.order.rank(s))
        });
        Ok(sorted)
    }

    fn is_derivation(&mut self, fields: &Fields<'a>, depth: usize) -> Result<bool> {
        let Some(id) = self.lookup(fields, "type")? else {
            return Ok(false);
        };
        Ok(
            matches!(self.force(id, depth)?.without_context(), Head::String(tag) if &*tag == "derivation"),
        )
    }
}

#[test]
fn shared_cached_recipe_at_comparison_limit_needs_no_recursive_evaluation() {
    use super::{Expr, IdentifierOrder};
    let order = IdentifierOrder::default();
    let (mut eval, _) = Eval::new(&Expr::Int(0), &order, true, None).unwrap();
    let attrs = eval.push(Thunk::Done(Head::Set(Default::default())));
    let recipe = eval.push(Thunk::Done(Head::Recipe(attrs)));
    assert!(eval.equal_item(recipe, recipe, eval.depth_limit).unwrap());

    let pending = eval.push(Thunk::Inherited(attrs, "not_cached"));
    let recipe = eval.push(Thunk::Done(Head::Recipe(pending)));
    assert_eq!(
        eval.equal_item(recipe, recipe, eval.depth_limit),
        Err(Error::Limit)
    );
}

#[test]
fn shared_fields_still_charge_each_check_and_inspect_recipes() {
    use super::{Expr, IdentifierOrder};

    let order = IdentifierOrder::default();
    let (mut eval, _) = Eval::new(&Expr::Int(0), &order, true, None).unwrap();
    let value = eval.push(Thunk::Done(Head::Int(42)));
    let alias = eval.push(Thunk::Alias(value));
    let fields = Fields::Flat(vec![("a".into(), value), ("b".into(), alias)]);

    eval.budget = 64;
    assert!(eval.cached_fields_equal(&fields).unwrap());
    assert_eq!(eval.budget, 0);
    eval.budget = 63;
    assert_eq!(eval.cached_fields_equal(&fields), Err(Error::Limit));

    let recipe = eval.push(Thunk::Done(Head::Recipe(value)));
    let fields = Fields::Flat(vec![("a".into(), value), ("b".into(), recipe)]);
    eval.budget = 64;
    assert!(!eval.cached_fields_equal(&fields).unwrap());
}
