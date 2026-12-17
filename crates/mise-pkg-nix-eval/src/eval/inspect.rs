use super::{Eval, Head, Id, MAX_EVAL_DEPTH};
use crate::{Error, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Bool,
    // isFloat is meaningful even though float literals are unsupported.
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
    fn inspect(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let value = self.force(arg, depth)?;
        if let Head::Recipe(mut attrs) = value {
            // Recipes defer their arguments. A nested derivation is itself
            // a set, but only after its own argument and output selection
            // succeed. A cached recipe can refer back to itself.
            let mut seen = Vec::new();
            loop {
                if depth + seen.len() >= MAX_EVAL_DEPTH {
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
                        if self.lookup(&fields, "outputs")?.is_some() {
                            return Err(Error::Unsupported("explicit derivation outputs"));
                        }
                        break;
                    }
                    _ => return Err(Error::Type("derivation attribute set")),
                }
            }
        }
        Ok(value)
    }

    // Inspect only the outer value. In particular, path literals need no
    // lookup, and an attribute set's __functor does not change its type.
    pub(super) fn kind(&mut self, arg: Id, depth: usize) -> Result<Kind> {
        Ok(match self.inspect(arg, depth)? {
            Head::Null => Kind::Null,
            Head::Bool(_) => Kind::Bool,
            Head::Int(_) => Kind::Int,
            Head::String(_) => Kind::String,
            Head::Path(_) => Kind::Path,
            Head::List(_) => Kind::List,
            Head::Closure(..) | Head::Primitive(_) => Kind::Lambda,
            Head::Set(_) | Head::Builtins | Head::Recipe(_) => Kind::Set,
        })
    }
}
