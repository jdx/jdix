use super::{Eval, Head, Id};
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

impl Eval<'_> {
    // Inspect only the outer value. In particular, path literals need no
    // lookup, and an attribute set's __functor does not change its type.
    pub(super) fn kind(&mut self, arg: Id, depth: usize) -> Result<Kind> {
        Ok(match self.force(arg, depth)? {
            Head::Null => Kind::Null,
            Head::Bool(_) => Kind::Bool,
            Head::Int(_) => Kind::Int,
            Head::String(_) => Kind::String,
            Head::Path(_) => Kind::Path,
            Head::List(_) => Kind::List,
            Head::Closure(..) | Head::Primitive(_) => Kind::Lambda,
            Head::Set(_) | Head::Builtins => Kind::Set,
            Head::Recipe(attrs) => {
                // A recipe defers even its argument. Nix needs the set and
                // its output selection to expose a derivation as a set.
                let Head::Set(fields) = self.force(attrs, depth)? else {
                    return Err(Error::Type("derivation attribute set"));
                };
                if self.lookup(&fields, "outputs")?.is_some() {
                    return Err(Error::Unsupported("explicit derivation outputs"));
                }
                Kind::Set
            }
        })
    }
}
