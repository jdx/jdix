//! `jdix eval`.
use super::args::Eval;
use super::flakeref::{self, Installable};
use super::realise::Session;
use super::{Context, Error, Result};
use mise_pkg_nix_eval::verified::{Attribute, AttributeRequest};
use mise_pkg_nix_eval::{CompatibilityTarget, Expression, Printed};
use std::collections::BTreeMap;
use std::io::Write;

pub fn eval(ctx: &Context, cmd: Eval) -> Result<()> {
    if cmd.raw && cmd.json {
        return Err(Error::Usage(
            "'--raw' and '--json' are mutually exclusive".into(),
        ));
    }
    let environment: Option<BTreeMap<String, String>> =
        ctx.globals.impure.then(|| std::env::vars().collect());
    let value = if cmd.expr.is_some() || cmd.file.is_some() {
        expression(&cmd, environment.as_ref())?
    } else {
        attribute(ctx, &cmd, environment.as_ref())?
    };
    print(&value, cmd.raw, cmd.json)
}

fn expression(cmd: &Eval, environment: Option<&BTreeMap<String, String>>) -> Result<Printed> {
    if cmd.expr.is_some() && cmd.file.is_some() {
        return Err(Error::Usage(
            "'--expr' and '--file' are mutually exclusive".into(),
        ));
    }
    let (source, file) = match (&cmd.expr, &cmd.file) {
        (Some(expr), _) => (expr.clone(), "«string»".to_owned()),
        (None, Some(path)) => {
            let path = std::path::absolute(path)?;
            let text = std::fs::read_to_string(&path).map_err(|err| {
                Error::msg(format!(
                    "opening file '{}': {}",
                    path.display(),
                    super::shell::strerror(&err)
                ))
            })?;
            (text, path.display().to_string())
        }
        (None, None) => unreachable!("checked by the caller"),
    };
    let mut expression = Expression::new(&source);
    expression.file = &file;
    expression.attribute = cmd.installable.as_deref().unwrap_or("");
    expression.apply = cmd.apply.as_deref();
    expression.environment = environment;
    Ok(CompatibilityTarget::Nix2_36.evaluate_printed(&expression)?)
}

fn attribute(
    ctx: &Context,
    cmd: &Eval,
    environment: Option<&BTreeMap<String, String>>,
) -> Result<Printed> {
    let text = cmd.installable.as_deref().unwrap_or(".");
    let Installable::Flake { flake, attr, .. } = flakeref::parse_installable(text)? else {
        return Err(Error::Unsupported(
            "store paths as 'eval' installables".into(),
        ));
    };
    let session = Session::new(ctx)?;
    let (flake, inputs) = session.open(&flake)?;
    let fetches = session.fetches();
    let mut request = AttributeRequest::new(Attribute::Fragment(&attr));
    request.apply = cmd.apply.as_deref();
    request.environment = environment;
    let evaluated = flake
        .snapshot
        .evaluate_attribute(&inputs, &session.system(), request, Some(&fetches))
        .map_err(|err| session.flake_error(&flake, err))?;
    if !evaluated.ignored_nix_config.is_empty() {
        super::flake::warn_nix_config(ctx, &evaluated.ignored_nix_config)?;
    }
    Ok(evaluated.value)
}

fn print(value: &Printed, raw: bool, json: bool) -> Result<()> {
    let rendered = |r: std::result::Result<String, mise_pkg_nix_eval::RenderError>| {
        r.map_err(|err| {
            Error::msg(format!(
                "\n… while generating the eval command output\n\nerror: {err}"
            ))
        })
    };
    let mut out = std::io::stdout().lock();
    if raw {
        write!(out, "{}", rendered(value.to_raw())?)?;
    } else if json {
        let text = value.to_json().map_err(|err| Error::msg(err.to_string()))?;
        writeln!(out, "{text}")?;
    } else {
        writeln!(out, "{value}")?;
    }
    Ok(())
}
