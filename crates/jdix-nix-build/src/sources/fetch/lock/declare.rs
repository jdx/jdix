//! The `inputs` declarations of a `flake.nix`, read by evaluating only the
//! `inputs` attribute with the in-memory evaluator. The outputs function is
//! never called.

use super::reference::{self, Attrs};
use super::{indirect, own};
use crate::BuildError;
use jdix_nix_eval::{CompatibilityTarget, Value};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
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
/// inputs and as overrides below them. The flake is in `dir` of its source. One
/// that this module cannot read is left out, so a caller must not take its absence
/// for an answer.
pub(super) fn references(
    flake_nix: &str,
    dir: &str,
) -> Result<Vec<(Vec<String>, Named)>, BuildError> {
    let mut out = Vec::new();
    for (name, value) in evaluate_marked(flake_nix, dir)? {
        if name != "self" {
            collect_references(vec![name], value, &mut out);
        }
    }
    Ok(out)
}

type NamedOverride = (Vec<String>, Result<Declaration, String>);

/// The overrides that a flake declares below its inputs, by input path from that
/// flake. The flake is in `dir` of its source. An override that cannot be locked
/// comes with the reason, which matters only to a caller that needs it.
pub(super) fn overrides(flake_nix: &str, dir: &str) -> Result<Vec<NamedOverride>, BuildError> {
    let mut out = Vec::new();
    for (name, value) in evaluate_marked(flake_nix, dir)? {
        if name != "self" {
            collect_overrides(vec![name], value, &mut out);
        }
    }
    Ok(out)
}

fn collect_overrides(path: Vec<String>, value: Value, out: &mut Vec<NamedOverride>) {
    // The first name is an input of the flake itself.
    let is_override = path.len() > 1;
    let Value::Attrs(mut fields) = value else {
        if is_override {
            out.push((path, Err("it is not an attribute set".to_owned())));
        }
        return;
    };
    if path.len() - 1 > MAX_DEPTH {
        out.push((
            path,
            Err("input overrides are nested too deeply".to_owned()),
        ));
        return;
    }
    match fields.remove("inputs") {
        Some(Value::Attrs(children)) => {
            for (name, value) in children {
                collect_overrides([path.as_slice(), &[name]].concat(), value, out);
            }
        }
        Some(_) if is_override => {
            out.push((path, Err("its 'inputs' is not an attribute set".to_owned())));
            return;
        }
        _ => {}
    }
    if is_override {
        let declaration = if fields.get("url") == Some(&Value::Bool(true)) {
            Err("relative path inputs".to_owned())
        } else {
            declaration(&path.join("/"), &Value::Attrs(fields), 0).map_err(|err| err.to_string())
        };
        out.push((path, declaration));
    }
}

// Evaluate `inputs`. A path literal as a URL stops that. Put `true` in its place,
// which is no valid URL.
fn evaluate_marked(flake_nix: &str, dir: &str) -> Result<BTreeMap<String, Value>, BuildError> {
    evaluate(flake_nix).or_else(|err| {
        let question = format!("let {MARK_LITERALS} in mark (flake.inputs or {{ }})");
        match evaluate_in(flake_nix, dir, &question) {
            Some(Value::Attrs(inputs)) => Ok(inputs),
            _ => Err(err),
        }
    })
}

const MARK_LITERALS: &str = "
  mark = inputs: if !builtins.isAttrs inputs then inputs else
    builtins.mapAttrs (name: input: if !builtins.isAttrs input then input else input
      // (if builtins.isPath (input.url or null) then { url = true; } else { })
      // (if input ? inputs then { inputs = mark input.inputs; } else { })) inputs;";

/// Whether the URL that a flake in `dir` of its source has for the input at `path`
/// is a path literal that leads to the same place as `relative`, a path from that
/// directory. Neither can leave the source.
pub(super) fn names_literal(flake_nix: &str, dir: &str, path: &[String], relative: &str) -> bool {
    let Some(target) = own::join(dir, relative) else {
        return false;
    };
    let select: String = path
        .iter()
        .map(|name| format!(".inputs.{}", string(name)))
        .collect();
    let question = format!("flake{select}.url == {}", source_path(&target));
    evaluate_in(flake_nix, dir, &question) == Some(Value::Bool(true))
}

// A Nix string, and the path of an entry in the source of [evaluate_in].
fn string(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{text}\"")
}

fn source_path(path: &str) -> String {
    format!("(./. + {})", string(&format!("/{path}")))
}

// Evaluate an expression that has the flake as `flake`. The flake is the only file
// of a source made for this, in the directory that it has in its own source, so
// that its path literals lead to the same places. `None` for any failure.
fn evaluate_in(flake_nix: &str, dir: &str, expression: &str) -> Option<Value> {
    let file = own::join(dir, "flake.nix")?;
    let nar = nar_from_files([(file.as_str(), flake_nix.as_bytes(), false)]).ok()?;
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).ok()?;
    CompatibilityTarget::Nix2_36
        .evaluate_archive(
            &format!("let flake = import {}; in {expression}", source_path(&file)),
            &source,
        )
        .ok()
}

fn collect_references(path: Vec<String>, value: Value, out: &mut Vec<(Vec<String>, Named)>) {
    let Value::Attrs(mut fields) = value else {
        return;
    };
    if path.len() - 1 > MAX_DEPTH {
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
        let declared = declaration(&path.join("/"), &Value::Attrs(fields), 0).ok()?;
        // An input without one has its name looked up in a registry.
        let named = || match path.as_slice() {
            [name] if declared.follows.is_none() => Some(indirect(name)),
            _ => None,
        };
        declared.reference.or_else(named)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_names_the_place_that_it_leads_to() {
        let path = ["a", "b"].map(str::to_owned);
        for (dir, literal, relative, same) in [
            ("", "./b", "b", true),
            ("", "./b", "./b", true),
            ("", "./b", "c", false),
            ("", "../b", "../b", false),
            ("a", "../b", "../b", true),
            ("a", "../b", "../x/../b", true),
            ("a", "../b", "b", false),
            ("a", "../a/b", "b", true),
            ("a", "../a/b", "../b", false),
            // Out of the source, also to come back.
            ("a", "../../b", "../../b", false),
            ("a", "../../b", "../b", false),
            ("a", "../../a/b", "b", false),
            ("a", "../b", "../../b", false),
            ("a/c", "../../b", "../../b", true),
            // Any directory name.
            ("a b", "../b", "../b", true),
            ("ü", "../b", "../b", true),
            ("a\"", "../b", "../b", true),
            ("a${x}", "../b", "../b", true),
            // Not a literal path.
            ("a", "\"path:../b\"", "../b", false),
        ] {
            let flake = format!("{{ inputs.a.inputs.b.url = {literal}; outputs = _: {{ }}; }}");
            let label = format!("{dir:?} {literal} {relative}");
            assert_eq!(names_literal(&flake, dir, &path, relative), same, "{label}");
            if same {
                let named = references(&flake, dir).unwrap();
                assert!(
                    named
                        .iter()
                        .any(|(input, named)| *input == path && matches!(named, Named::Literal)),
                    "{label}"
                );
            }
        }
    }
}
