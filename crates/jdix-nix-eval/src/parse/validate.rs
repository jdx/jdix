use crate::parse::{Binding, Expr, Name, Param};
use crate::{Error, Result};
use std::collections::BTreeSet;

// Check lexical scope before evaluation. Even a dead branch must bind its names.
pub(crate) fn validate<'a>(expr: &'a Expr, scopes: &mut Vec<BTreeSet<&'a str>>) -> Result<()> {
    visit(expr, scopes, &mut |s| Err(Error::Undefined(s.into())))
}

#[cfg(feature = "verified-sources")]
pub(super) fn free_names(expr: &Expr) -> Result<Vec<String>> {
    let mut free = Vec::new();
    visit(expr, &mut Vec::new(), &mut |s| {
        free.push(s.into());
        Ok(())
    })?;
    Ok(free)
}

fn visit<'a>(
    expr: &'a Expr,
    scopes: &mut Vec<BTreeSet<&'a str>>,
    free: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<()> {
    match expr {
        #[cfg(feature = "verified-sources")]
        Expr::Compact(part) => {
            for name in part.free() {
                if !scopes.iter().rev().any(|s| s.contains(name.as_str())) {
                    free(name)?;
                }
            }
        }
        Expr::Var(name, _) => {
            if !scopes.iter().rev().any(|s| s.contains(name.as_str())) {
                free(name)?;
            }
        }
        // Any free variable in the body may resolve dynamically. The source
        // itself is checked in the enclosing environment.
        Expr::With(source, _) => visit(source, scopes, free)?,
        Expr::Not(value) => visit(value, scopes, free)?,
        Expr::Assert(left, right) | Expr::Compare { left, right, .. } => {
            visit(left, scopes, free)?;
            visit(right, scopes, free)?;
        }
        Expr::Let(fields, body) => {
            visit_bindings(fields.iter(), &fields.sources, true, scopes, free)?;
            visit(body, scopes, free)?;
            scopes.pop();
        }
        Expr::Set { fields, recursive } => {
            visit_bindings(
                fields.named.iter(),
                &fields.sources,
                *recursive,
                scopes,
                free,
            )?;
            for (key, value, _) in &fields.dynamic {
                visit(key, scopes, free)?;
                visit(value, scopes, free)?;
            }
            if *recursive {
                scopes.pop();
            }
        }
        Expr::Lambda(lambda) => {
            let super::Lambda { param, body, .. } = lambda.as_ref();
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
                    visit(default, scopes, free)?;
                }
            }
            visit(body, scopes, free)?;
            scopes.pop();
        }
        Expr::HasAttr(set, paths) => {
            visit(set, scopes, free)?;
            for name in paths.iter().flatten() {
                if let Name::Dynamic(key) = name {
                    visit(key, scopes, free)?;
                }
            }
        }
        Expr::Select {
            set,
            path,
            fallback,
        } => {
            visit(set, scopes, free)?;
            for name in path {
                if let Name::Dynamic(key) = name {
                    visit(key, scopes, free)?;
                }
            }
            if let Some(default) = fallback {
                visit(default, scopes, free)?;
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
                visit(func, scopes, free)?;
            }
            for term in terms {
                visit(term, scopes, free)?;
            }
        }
        Expr::Arithmetic(first, rest) => {
            visit(first, scopes, free)?;
            for (_, term) in rest {
                visit(term, scopes, free)?;
            }
        }
        Expr::If(test, yes, no) => {
            visit(test, scopes, free)?;
            visit(yes, scopes, free)?;
            visit(no, scopes, free)?;
        }
        Expr::CurrentPosition(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Path(_)
        | Expr::FilesystemRoot
        | Expr::BlockedPath
        | Expr::FetchUrlPath
        | Expr::LookupPath(_) => {}
        #[cfg(feature = "verified-sources")]
        Expr::AbsolutePath(_) => {}
    }
    Ok(())
}

// Plain inherit resolves outside the recursive scope. Leave that scope
// open for the let body or the dynamic fields of a recursive set.
fn visit_bindings<'a>(
    named: impl Iterator<Item = (&'a String, &'a super::Definition)> + Clone,
    sources: &'a [Expr],
    recursive: bool,
    scopes: &mut Vec<BTreeSet<&'a str>>,
    free: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<()> {
    for (_, (field, _)) in named.clone() {
        if let Binding::Outer(var) = field {
            visit(var, scopes, free)?;
        }
    }
    if recursive {
        scopes.push(named.clone().map(|(name, _)| name.as_str()).collect());
    }
    for source in sources {
        visit(source, scopes, free)?;
    }
    for (_, (field, _)) in named {
        if let Binding::Value(value) = field {
            visit(value, scopes, free)?;
        }
    }
    Ok(())
}
