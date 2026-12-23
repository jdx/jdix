//! The `inputs` declarations of a `flake.nix`, read by evaluating only the
//! `inputs` attribute with the in-memory evaluator. The outputs function is
//! never called.

use super::reference::{self, Attrs};
use crate::BuildError;
use jdix_nix_eval::Value;
use std::collections::BTreeMap;

const MAX_DEPTH: usize = 16;

/// One input as a flake declares it, or one override of a nested input.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Declaration {
    pub reference: Option<Attrs>,
    /// The reference is a Git URL whose options the evaluator does not read.
    pub unread_options: bool,
    /// An input path relative to the declaring flake. Empty for the flake
    /// itself.
    pub follows: Option<Vec<String>>,
    pub flake: Option<bool>,
    /// `inputs.NAME.inputs.CHILD…` overrides.
    pub inputs: BTreeMap<String, Declaration>,
}

fn invalid(reason: impl std::fmt::Display) -> BuildError {
    BuildError::Invalid(format!("flake.nix: {reason}"))
}

/// Evaluate `inputs` of a flake. A flake without inputs has none.
pub(super) fn inputs(flake_nix: &str) -> Result<BTreeMap<String, Declaration>, BuildError> {
    let mut out = BTreeMap::new();
    for (name, value) in evaluate(flake_nix)? {
        // `inputs.self` sets options of the flake itself.
        if name == "self" {
            continue;
        }
        out.insert(name.clone(), declaration(&name, &value, 0)?);
    }
    Ok(out)
}

/// The `inputs.self` option that makes a flake's Git tree need more files than
/// its own commit has, if one is set.
pub(super) fn self_request(flake_nix: &str) -> Result<Option<&'static str>, BuildError> {
    let Some(Value::Attrs(mut options)) = evaluate(flake_nix)?.remove("self") else {
        return Ok(None);
    };
    Ok(["submodules", "lfs"].into_iter().find(|name| {
        options
            .remove(*name)
            .is_some_and(|value| value != Value::Bool(false))
    }))
}

fn evaluate(flake_nix: &str) -> Result<BTreeMap<String, Value>, BuildError> {
    // The newline keeps a trailing line comment from swallowing the paren.
    let expression = format!("let flake = (\n{flake_nix}\n); in flake.inputs or {{ }}");
    let value = jdix_nix_eval::evaluate(&expression).map_err(invalid)?;
    let Value::Attrs(inputs) = value else {
        return Err(invalid("'inputs' is not an attribute set"));
    };
    Ok(inputs)
}

fn declaration(name: &str, value: &Value, depth: usize) -> Result<Declaration, BuildError> {
    if depth > MAX_DEPTH {
        return Err(invalid("input overrides are nested too deeply"));
    }
    let Value::Attrs(fields) = value else {
        return Err(invalid(format!("input '{name}' is not an attribute set")));
    };
    let mut declaration = Declaration::default();
    let mut attrs = Attrs::new();
    let mut url = None;
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("url", Value::String(text)) => url = Some(text.as_str()),
            ("flake", Value::Bool(flag)) => declaration.flake = Some(*flag),
            ("follows", Value::String(path)) => {
                declaration.follows = Some(if path.is_empty() {
                    Vec::new()
                } else {
                    path.split('/').map(str::to_owned).collect()
                });
            }
            ("inputs", Value::Attrs(children)) => {
                for (child, value) in children {
                    declaration
                        .inputs
                        .insert(child.clone(), declaration_at(name, child, value, depth)?);
                }
            }
            ("url" | "flake" | "follows" | "inputs", _) => {
                return Err(invalid(format!(
                    "input '{name}': '{key}' has the wrong type"
                )));
            }
            (_, Value::String(text)) => {
                attrs.insert(key.clone(), text.clone().into());
            }
            (_, Value::Bool(flag)) => {
                attrs.insert(key.clone(), (*flag).into());
            }
            (_, Value::Int(number)) => {
                attrs.insert(key.clone(), (*number).into());
            }
            _ => {
                return Err(invalid(format!(
                    "input '{name}': attribute '{key}' has an unsupported type"
                )));
            }
        }
    }
    if let Some(url) = url {
        let mut parsed =
            reference::parse(url).map_err(|err| super::in_input(&[name.to_owned()], err))?;
        declaration.unread_options = !reference::plain_git_options(url);
        reference::check_null_device(name, url, &parsed, &attrs)?;
        // Attributes beside a URL refine it, as in `{ url = …; dir = …; }`.
        for (key, value) in attrs {
            parsed.insert(key, value);
        }
        reference::check_attrs(name, &parsed)?;
        declaration.reference = Some(parsed);
    } else if !attrs.is_empty() {
        reference::check_attrs(name, &attrs)?;
        declaration.reference = Some(attrs);
    }
    if declaration.reference.is_some() && declaration.follows.is_some() {
        return Err(invalid(format!(
            "input '{name}' has both a reference and 'follows'"
        )));
    }
    Ok(declaration)
}

fn declaration_at(
    parent: &str,
    child: &str,
    value: &Value,
    depth: usize,
) -> Result<Declaration, BuildError> {
    declaration(&format!("{parent}/{child}"), value, depth + 1)
}
