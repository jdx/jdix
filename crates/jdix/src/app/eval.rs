//! `jdix eval`.
use super::args::Eval;
use super::flakeref::{self, Installable};

use super::{Context, Error, Result};
use mise_pkg_nix_eval::verified::{Attribute, AttributeRequest};
use mise_pkg_nix_eval::{CompatibilityTarget, Expression, Output, Printed};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;

pub fn eval(ctx: &Context, cmd: Eval) -> Result<()> {
    if cmd.raw && cmd.json {
        return Err(Error::Usage(
            "'--raw' and '--json' are mutually exclusive".into(),
        ));
    }
    let environment = ctx.globals.impure.then(|| environment(std::env::vars_os()));
    let value = if cmd.expr.is_some() || cmd.file.is_some() {
        expression(&cmd, environment.as_ref())?
    } else {
        attribute(ctx, &cmd, environment.as_ref())?
    };
    print(&value, cmd.raw, cmd.json)
}

/// What `builtins.getEnv` reads with `--impure`. Nix strings here are
/// UTF-8, so a variable whose name or value is not reads as unset, and the
/// other variables still work.
fn environment(vars: impl Iterator<Item = (OsString, OsString)>) -> BTreeMap<String, String> {
    vars.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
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
    expression.output = output(cmd);
    match CompatibilityTarget::Nix2_36.evaluate_printed(&expression) {
        // The evaluator gets the file's text, not its directory.
        Err(err)
            if cmd.file.is_some()
                && matches!(err.root(), mise_pkg_nix_eval::Error::InvalidSourcePath) =>
        {
            Err(Error::Unsupported(
                "paths relative to an 'eval --file' file yet: jdix reads only the file itself"
                    .into(),
            ))
        }
        printed => Ok(printed?),
    }
}

fn attribute(
    ctx: &Context,
    cmd: &Eval,
    environment: Option<&BTreeMap<String, String>>,
) -> Result<Printed> {
    let text = cmd.installable.as_deref().unwrap_or(".");
    let Installable::Flake { flake, attr, .. } =
        flakeref::parse_installable(text, super::flake::home().as_deref())?
    else {
        return Err(Error::Unsupported(
            "store paths as 'eval' installables".into(),
        ));
    };
    let session = ctx.session()?;
    let (flake, inputs) = session.open(&flake)?;
    let fetches = session.fetches();
    let mut request = AttributeRequest::new(Attribute::Fragment(&attr));
    request.apply = cmd.apply.as_deref();
    request.environment = environment;
    request.output = output(cmd);
    let evaluated = flake
        .snapshot
        .evaluate_attribute(&inputs, &session.system(), request, Some(&fetches))
        .map_err(|err| session.flake_error(&flake, err))?;
    Ok(evaluated.value)
}

/// `--json` and `--raw` force only what their output needs.
fn output(cmd: &Eval) -> Output {
    if cmd.json {
        Output::Json
    } else if cmd.raw {
        Output::Raw
    } else {
        Output::Display
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn variables_that_are_not_utf8_read_as_unset() {
        let bad = || OsString::from_vec(b"\xff".to_vec());
        let vars = [
            (OsString::from("HOME"), OsString::from("/home/u")),
            (OsString::from("BAD_VALUE"), bad()),
            (bad(), OsString::from("x")),
        ];
        let env = environment(vars.into_iter());
        assert_eq!(
            env.into_iter().collect::<Vec<_>>(),
            [("HOME".to_owned(), "/home/u".to_owned())]
        );
    }
}
