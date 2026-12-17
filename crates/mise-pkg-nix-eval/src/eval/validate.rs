use crate::parse::{Binding, Expr, Name, Param};
use crate::{Error, Result};
use std::collections::BTreeSet;

// Check lexical scope before evaluation. Even a dead branch must bind its names.
pub(super) fn validate<'a>(expr: &'a Expr, scopes: &mut Vec<BTreeSet<&'a str>>) -> Result<()> {
    match expr {
        Expr::Var(name, _) => {
            if !scopes.iter().rev().any(|s| s.contains(name.as_str())) {
                return Err(Error::Undefined(name.clone()));
            }
        }
        // Any free variable in the body may resolve dynamically. The source
        // itself is checked in the enclosing environment.
        Expr::With(source, _) => validate(source, scopes)?,
        Expr::Not(value) => validate(value, scopes)?,
        Expr::Assert(left, right) | Expr::Compare { left, right, .. } => {
            validate(left, scopes)?;
            validate(right, scopes)?;
        }
        Expr::Let(fields, _) | Expr::Set { fields, .. } => {
            for (field, _) in fields.named.values() {
                if let Binding::Outer(var) = field {
                    validate(var, scopes)?;
                }
            }
            let recursive = !matches!(
                expr,
                Expr::Set {
                    recursive: false,
                    ..
                }
            );
            if recursive {
                scopes.push(fields.named.keys().map(String::as_str).collect());
            }
            for source in &fields.sources {
                validate(source, scopes)?;
            }
            for (field, _) in fields.named.values() {
                if let Binding::Value(value) = field {
                    validate(value, scopes)?;
                }
            }
            for (key, value, _) in &fields.dynamic {
                validate(key, scopes)?;
                validate(value, scopes)?;
            }
            if let Expr::Let(_, body) = expr {
                validate(body, scopes)?;
            }
            if recursive {
                scopes.pop();
            }
        }
        Expr::Lambda(param, body) => {
            scopes.push(match param {
                Param::Name(name) => [name.as_str()].into(),
                Param::Fields { names, alias, .. } => names
                    .keys()
                    .chain(alias.iter())
                    .map(String::as_str)
                    .collect(),
            });
            if let Param::Fields { names, .. } = param {
                for default in names.values().filter_map(|(expr, _)| expr.as_ref()) {
                    validate(default, scopes)?;
                }
            }
            validate(body, scopes)?;
            scopes.pop();
        }
        Expr::HasAttr(set, paths) => {
            validate(set, scopes)?;
            for name in paths.iter().flatten() {
                if let Name::Dynamic(key) = name {
                    validate(key, scopes)?;
                }
            }
        }
        Expr::Select {
            set,
            path,
            fallback,
        } => {
            validate(set, scopes)?;
            for name in path {
                if let Name::Dynamic(key) = name {
                    validate(key, scopes)?;
                }
            }
            if let Some(default) = fallback {
                validate(default, scopes)?;
            }
        }
        Expr::Call(_, terms)
        | Expr::And(terms)
        | Expr::Or(terms)
        | Expr::Imply(terms)
        | Expr::Update(terms)
        | Expr::List(terms)
        | Expr::Concat(terms)
        | Expr::InterpolatedPath(terms)
        | Expr::Interpolate(terms) => {
            if let Expr::Call(func, _) = expr {
                validate(func, scopes)?;
            }
            for term in terms {
                validate(term, scopes)?;
            }
        }
        Expr::Arithmetic(first, rest) => {
            validate(first, scopes)?;
            for (_, term) in rest {
                validate(term, scopes)?;
            }
        }
        Expr::If(test, yes, no) => {
            validate(test, scopes)?;
            validate(yes, scopes)?;
            validate(no, scopes)?;
        }
        Expr::CurrentPosition(_)
        | Expr::Int(_)
        | Expr::String(_)
        | Expr::Path(_)
        | Expr::BlockedPath
        | Expr::FetchUrlPath
        | Expr::LookupPath(_) => {}
    }
    Ok(())
}
