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

/// How a flake names an input.
pub(super) enum Named {
    Reference(Attrs),
    /// By a path literal, whose text is not known. See [names_literal].
    Literal,
}

/// The references that a flake names, by input path from that flake: for its
/// inputs and as overrides below them. One that this module cannot read is left
/// out, so a caller must not take its absence for an answer.
pub(super) fn references(flake_nix: &str) -> Result<Vec<(Vec<String>, Named)>, BuildError> {
    let inputs = match evaluate(flake_nix) {
        Ok(inputs) => inputs,
        // A path literal as a URL stops the evaluation. Put `true` in its place,
        // which is no valid URL. The flake is an expression of its own here.
        Err(err) => evaluate(&format!(
            "{{ inputs = let flake = (\n{flake_nix}\n); {MARK_LITERALS} in mark (flake.inputs or {{ }}); }}"
        ))
        .map_err(|_| err)?,
    };
    let mut out = Vec::new();
    for (name, value) in inputs {
        if name != "self" {
            collect_references(vec![name], value, &mut out);
        }
    }
    Ok(out)
}

const MARK_LITERALS: &str = "
  mark = inputs: if !builtins.isAttrs inputs then inputs else
    builtins.mapAttrs (name: input: if !builtins.isAttrs input then input else input
      // (if builtins.isPath (input.url or null) then { url = true; } else { })
      // (if input ? inputs then { inputs = mark input.inputs; } else { })) inputs;";

/// Whether the URL that a flake has for the input at `path` is a path literal
/// for `relative`, a path from the flake's own directory. A literal that starts
/// above that directory is not compared.
pub(super) fn names_literal(flake_nix: &str, path: &[String], relative: &str) -> bool {
    let plain = |text: &str, more: &[u8]| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || more.contains(&byte))
    };
    if !path.iter().all(|name| plain(name, b"_-")) || !plain(relative, b"+-._/") {
        return false;
    }
    let select: String = path
        .iter()
        .map(|name| format!(".inputs.\"{name}\""))
        .collect();
    let question = format!("{{ inputs.same = (\n{flake_nix}\n){select}.url == ./{relative}; }}");
    evaluate(&question).is_ok_and(|answer| answer.get("same") == Some(&Value::Bool(true)))
}

fn collect_references(path: Vec<String>, value: Value, out: &mut Vec<(Vec<String>, Named)>) {
    let Value::Attrs(mut fields) = value else {
        return;
    };
    if path.len() > MAX_DEPTH {
        return;
    }
    if let Some(Value::Attrs(children)) = fields.remove("inputs") {
        for (name, value) in children {
            collect_references([path.as_slice(), &[name]].concat(), value, out);
        }
    }
    let reference = match fields.get("url") {
        Some(Value::Bool(true)) => {
            out.push((path, Named::Literal));
            return;
        }
        Some(Value::String(url)) if fields.keys().all(|key| key == "url" || key == "flake") => {
            relative_url(url)
        }
        _ => None,
    };
    let reference = reference.or_else(|| {
        declaration(&path.join("/"), &Value::Attrs(fields), 0)
            .ok()?
            .reference
    });
    out.extend(reference.map(|reference| (path, Named::Reference(reference))));
}

// A relative path as a URL, as Nix locks it. Any other first component without a
// scheme is a registry name. Nix locks a run of slashes as one.
fn relative_url(url: &str) -> Option<Attrs> {
    let bare = matches!(url.split('/').next(), Some("." | ".."));
    let mut path = url
        .strip_prefix("path:")
        .or(bare.then_some(url))?
        .to_owned();
    while path.contains("//") {
        path = path.replace("//", "/");
    }
    if path.is_empty() || path.starts_with('/') || path.contains(['?', '#', '%']) {
        return None;
    }
    let mut attrs = Attrs::new();
    attrs.insert("type".into(), "path".into());
    attrs.insert("path".into(), path.into());
    Some(attrs)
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
    let value = jdix_nix_eval::evaluate_flake_inputs(flake_nix).map_err(invalid)?;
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
