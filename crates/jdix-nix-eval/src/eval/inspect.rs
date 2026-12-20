use super::{Eval, Head, Id, Primitive, Thunk};
use crate::parse::Param;
use crate::{Error, Result};
use std::collections::HashSet;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Bool,
    Float,
    Int,
    Lambda,
    List,
    Null,
    Path,
    Set,
    String,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Float => "float",
            Self::Int => "int",
            Self::Lambda => "lambda",
            Self::List => "list",
            Self::Null => "null",
            Self::Path => "path",
            Self::Set => "set",
            Self::String => "string",
        }
    }
}

impl<'a> Eval<'a> {
    pub(super) fn inspect(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let value = self.force(arg, depth)?;
        if let Head::Recipe(mut attrs) = value {
            // Recipes defer their arguments. A nested derivation is itself
            // a set, but only after its own argument and output selection
            // succeed. A cached recipe can refer back to itself.
            let mut seen = Vec::new();
            loop {
                // Bound this iterative walk separately. force checks the
                // call depth if it actually needs to evaluate a thunk.
                if seen.len() >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.charge(32 + seen.len())?;
                if seen.contains(&attrs) {
                    return Err(Error::Recursion);
                }
                seen.push(attrs);
                match self.force(attrs, depth + seen.len())? {
                    Head::Builtins => break,
                    Head::Recipe(inner) => attrs = inner,
                    Head::Set(fields) => {
                        if let Some(outputs) = self.lookup(&fields, "outputs")? {
                            let shadows_outputs =
                                self.inspect_outputs(outputs, depth + seen.len())?;
                            // Each outer derivation consumes the previous result.
                            // A named output replaces the original list with a set.
                            if seen.len() > 1 && shadows_outputs {
                                return Err(Error::Type("derivation outputs list"));
                            }
                        }
                        break;
                    }
                    _ => return Err(Error::Type("derivation attribute set")),
                }
            }
        }
        Ok(value)
    }

    // Inspecting the outer set only needs the output names. Materializing
    // a package plan still requires the planner's supported output shape.
    fn inspect_outputs(&mut self, outputs: Id, depth: usize) -> Result<bool> {
        let Head::List(names) = self.force(outputs, depth)? else {
            return Err(Error::Type("derivation outputs list"));
        };
        if names.is_empty() {
            return Err(Error::Unsupported("empty derivation outputs"));
        }
        let mut shadows_outputs = false;
        for &name in names.iter() {
            self.charge(32)?;
            let name = self
                .force(name, depth)?
                .plain_string("string derivation output name")?;
            shadows_outputs |= &*name == "outputs";
        }
        Ok(shadows_outputs)
    }

    // A recursive container may already have a head even when one of
    // its fields refers back to it. Strict cycles still fail in force.
    pub(super) fn force_deep(
        &mut self,
        id: Id,
        depth: usize,
        seen: &mut HashSet<Id>,
    ) -> Result<()> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(64)?;
        let value = self.force(id, depth)?;
        if !seen.insert(self.identity(id)) {
            return Ok(());
        }
        match value {
            Head::List(items) => {
                for &item in items.iter() {
                    self.force_deep(item, depth + 1, seen)?;
                }
            }
            Head::Set(fields) => {
                for (_, field) in self.identifier_order(&fields)? {
                    self.force_deep(field, depth + 1, seen)?;
                }
            }
            Head::Recipe(_) | Head::FlakeSelf(_) | Head::Raw(..) => {
                return Err(Error::Unsupported("deepSeq on a partial attribute set"));
            }
            // Primitives, functions and the builtin namespace contain
            // no user-supplied fields to traverse.
            _ => {}
        }
        Ok(())
    }

    // Inspect only the outer value. In particular, path literals need no
    // lookup, and an attribute set's __functor does not change its type.
    pub(super) fn kind(&mut self, arg: Id, depth: usize) -> Result<Kind> {
        Ok(match self.inspect(arg, depth)? {
            Head::Null => Kind::Null,
            Head::Bool(_) => Kind::Bool,
            Head::Int(_) => Kind::Int,
            Head::Float(_) => Kind::Float,
            Head::String(_)
            | Head::ContextString(..)
            | Head::ByteString(..)
            | Head::RawPath(..) => Kind::String,
            Head::Path(_) => Kind::Path,
            #[cfg(feature = "verified-sources")]
            Head::LexicalPath(..) => Kind::Path,
            Head::List(_) => Kind::List,
            Head::Closure(..) | Head::Primitive(_) => Kind::Lambda,
            Head::Set(_)
            | Head::FlakeSelf(_)
            | Head::Raw(..)
            | Head::Builtins
            | Head::Recipe(_) => Kind::Set,
        })
    }

    pub(super) fn function_args(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let mut fields = Vec::new();
        match self.inspect(arg, depth)? {
            Head::Closure(lambda, _) => {
                let Param::Fields { names, .. } = &lambda.param else {
                    return Ok(Head::Set(Rc::new(fields.into())));
                };
                // Formal names are already sorted. Neither the alias nor
                // the ellipsis introduces a keyword. Defaults stay unevaluated.
                for (name, (default, pos)) in names {
                    self.note_position(pos)?;
                    self.charge(128 + name.len())?;
                    let id = self.push(Thunk::Done(Head::Bool(default.is_some())));
                    fields.push((name.as_str().into(), id));
                }
            }
            #[cfg(feature = "verified-sources")]
            Head::Primitive(Primitive::FetchUrl) => {
                for name in super::fetch_url::PARAMETERS {
                    self.charge(128 + name.len())?;
                    let id = self.internal_field(Thunk::Done(Head::Bool(name != "url")))?;
                    fields.push((name.into(), id));
                }
            }
            // Nix exposes derivation as a pattern function. Reflecting this
            // default does not enable explicit outputs in package plans.
            Head::Primitive(Primitive::Derivation) => {
                self.charge(128)?;
                fields.push((
                    "outputs".into(),
                    self.internal_field(Thunk::Done(Head::Bool(true)))?,
                ));
            }
            Head::Primitive(_) => {}
            _ => return Err(Error::Type("function argument to functionArgs")),
        }
        Ok(Head::Set(Rc::new(fields.into())))
    }
}
