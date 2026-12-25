//! The `inputs` declarations of a `flake.nix`, read by evaluating only the
//! `inputs` attribute with the in-memory evaluator. The outputs function is
//! never called.

use super::graph::PathBudget;
use super::reference::{self, Attrs};
use super::{indirect, own};
use crate::BuildError;
use crate::sources::fetch::evaluation_text;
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
    /// The reference is a URL beside a `type`, which is locked as it is written.
    pub typed: bool,
    /// The parameters in the URL of a download that the lock leaves out, as a
    /// message names them.
    pub ignored: Vec<String>,
    /// An input path relative to the declaring flake. Empty for the flake
    /// itself.
    pub follows: Option<Vec<String>>,
    pub flake: Option<bool>,
    /// Only the arguments of `outputs` name the input.
    pub argument: bool,
    /// `inputs.NAME.inputs.CHILD…` overrides.
    pub inputs: BTreeMap<String, Declaration>,
}

/// For a [PathBudget] that is used up.
pub(super) fn too_long() -> BuildError {
    invalid("the names of its inputs and of the overrides below them are too long")
}

fn invalid(reason: impl std::fmt::Display) -> BuildError {
    BuildError::Invalid(format!("flake.nix: {reason}"))
}

impl Declaration {
    /// Whether this or an override below it has a relative path.
    pub(super) fn names_relative(&self) -> bool {
        self.reference.as_ref().is_some_and(own::is_relative)
            || self.inputs.values().any(Self::names_relative)
    }
}

/// Evaluate `inputs` of a flake in `dir` of its source. As in Nix 2.36.0, each other
/// argument of `outputs` is an input without a source, also one with a default.
pub(super) fn inputs(
    flake_nix: &str,
    dir: &str,
) -> Result<BTreeMap<String, Declaration>, BuildError> {
    let mut out = BTreeMap::new();
    for (name, value) in evaluate(flake_nix, dir)? {
        // `inputs.self` sets options of the flake itself.
        if name == "self" {
            continue;
        }
        out.insert(name.clone(), declaration(&name, &value, 0)?);
    }
    let arguments = jdix_nix_eval::flake_output_arguments(flake_nix).map_err(invalid)?;
    for name in arguments.into_iter().filter(|name| name != "self") {
        out.entry(name).or_insert_with(|| Declaration {
            argument: true,
            ..Declaration::default()
        });
    }
    Ok(out)
}

/// The references that a flake names, by input path from that flake: for its
/// inputs and as overrides below them. The flake is in `dir` of its source. One
/// that this module cannot read is left out, so a caller must not take its absence
/// for an answer.
pub(super) fn references(
    flake_nix: &str,
    dir: &str,
) -> Result<Vec<(Vec<String>, Attrs)>, BuildError> {
    let mut out = Vec::new();
    let mut budget = PathBudget::new();
    for (name, value) in evaluate(flake_nix, dir)? {
        if name != "self" {
            collect_references(vec![name], value, &mut budget, &mut out)?;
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
    let mut budget = PathBudget::new();
    for (name, value) in evaluate(flake_nix, dir)? {
        if name != "self" {
            collect_overrides(vec![name], value, &mut budget, &mut out)?;
        }
    }
    Ok(out)
}

fn collect_overrides(
    path: Vec<String>,
    value: Value,
    budget: &mut PathBudget,
    out: &mut Vec<NamedOverride>,
) -> Result<(), BuildError> {
    // The first name is an input of the flake itself.
    let is_override = path.len() > 1;
    let Value::Attrs(mut fields) = value else {
        if is_override {
            out.push((path, Err("it is not an attribute set".to_owned())));
        }
        return Ok(());
    };
    if path.len() - 1 > MAX_DEPTH {
        out.push((
            path,
            Err("input overrides are nested too deeply".to_owned()),
        ));
        return Ok(());
    }
    match fields.remove("inputs") {
        Some(Value::Attrs(children)) => {
            for (name, value) in children {
                budget
                    .take(path.iter().chain([&name]))
                    .ok_or_else(too_long)?;
                collect_overrides([path.as_slice(), &[name]].concat(), value, budget, out)?;
            }
        }
        Some(_) if is_override => {
            out.push((path, Err("its 'inputs' is not an attribute set".to_owned())));
            return Ok(());
        }
        _ => {}
    }
    if is_override {
        let declaration =
            declaration(&path.join("/"), &Value::Attrs(fields), 0).map_err(|err| err.to_string());
        out.push((path, declaration));
    }
    Ok(())
}

// Evaluate `inputs`. A path literal as a URL stops that. Put the relative path in its
// place that Nix locks for it: in normal form, from the directory of the flake.
fn evaluate(flake_nix: &str, dir: &str) -> Result<BTreeMap<String, Value>, BuildError> {
    let value = jdix_nix_eval::evaluate_flake_inputs(flake_nix)
        .map_err(|err| invalid(format!("error: {}", evaluation_text(&err))))
        .or_else(|err| {
            let question = format!("let {MARK_LITERALS} in mark (flake.inputs or {{ }})");
            let mut inputs = evaluate_in(flake_nix, dir, &question).ok_or(err)?;
            read_literals(&mut inputs, dir);
            Ok::<_, BuildError>(inputs)
        })?;
    let Value::Attrs(inputs) = value else {
        return Err(invalid("'inputs' is not an attribute set"));
    };
    Ok(inputs)
}

const MARK_LITERALS: &str = "
  mark = inputs: if !builtins.isAttrs inputs then inputs else
    builtins.mapAttrs (name: input: if !builtins.isAttrs input then input else input
      // (if builtins.isPath (input.url or null)
          then { url = { path = toString input.url; root = toString ./.; }; } else { })
      // (if input ? inputs then { inputs = mark input.inputs; } else { })) inputs;";

// One that leads out of the source stays as MARK_LITERALS made it.
fn read_literals(inputs: &mut Value, dir: &str) {
    let Value::Attrs(inputs) = inputs else {
        return;
    };
    for input in inputs.values_mut() {
        let Value::Attrs(fields) = input else {
            continue;
        };
        if let Some(Value::Attrs(literal)) = fields.get("url")
            && let (Some(Value::String(path)), Some(Value::String(root))) =
                (literal.get("path"), literal.get("root"))
        {
            let below = path
                .strip_prefix(root.as_str())
                .filter(|path| path.is_empty() || path.starts_with('/'));
            if let Some(path) = below {
                let url = format!("path:{}", path_from(dir, path));
                fields.insert("url".into(), Value::String(url));
            }
        }
        if let Some(nested) = fields.get_mut("inputs") {
            read_literals(nested, dir);
        }
    }
}

// The way from one directory of a source to another place in it.
fn path_from(dir: &str, target: &str) -> String {
    let split = |path: &str| -> Vec<String> {
        let parts = path.split('/').filter(|part| !part.is_empty());
        parts.map(str::to_owned).collect()
    };
    let (from, to) = (split(dir), split(target));
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut path = vec!["..".to_owned(); from.len() - shared];
    path.extend_from_slice(&to[shared..]);
    if path.is_empty() {
        return ".".into();
    }
    path.join("/")
}

// A Nix string.
fn string(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{text}\"")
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
            &format!(
                "let flake = import (./. + {}); in {expression}",
                string(&format!("/{file}"))
            ),
            &source,
        )
        .ok()
}

fn collect_references(
    path: Vec<String>,
    value: Value,
    budget: &mut PathBudget,
    out: &mut Vec<(Vec<String>, Attrs)>,
) -> Result<(), BuildError> {
    let Value::Attrs(mut fields) = value else {
        return Ok(());
    };
    if path.len() - 1 > MAX_DEPTH {
        return Ok(());
    }
    if let Some(Value::Attrs(children)) = fields.remove("inputs") {
        for (name, value) in children {
            budget
                .take(path.iter().chain([&name]))
                .ok_or_else(too_long)?;
            collect_references([path.as_slice(), &[name]].concat(), value, budget, out)?;
        }
    }
    let Ok(declared) = declaration(&path.join("/"), &Value::Attrs(fields), 0) else {
        return Ok(());
    };
    // An input without a reference has its name looked up in a registry.
    let named = || match path.as_slice() {
        [name] if declared.follows.is_none() => Some(indirect(name)),
        _ => None,
    };
    if let Some(reference) = declared.reference.clone().or_else(named) {
        out.push((path, reference));
    }
    Ok(())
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
pub(super) fn self_request(flake_nix: &str, dir: &str) -> Result<Option<&'static str>, BuildError> {
    let Some(Value::Attrs(mut options)) = evaluate(flake_nix, dir)?.remove("self") else {
        return Ok(None);
    };
    Ok(["submodules", "lfs"].into_iter().find(|name| {
        options
            .remove(*name)
            .is_some_and(|value| value != Value::Bool(false))
    }))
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
            ("url", Value::Attrs(literal)) if literal.contains_key("root") => {
                return Err(invalid(format!(
                    "input '{name}': the path in 'url' leads out of the source of the flake"
                )));
            }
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
    if let Some(relative) = url.and_then(relative_url) {
        if let Some(key) = attrs.keys().min() {
            return Err(invalid(format!(
                "input '{name}': '{key}' beside a relative path"
            )));
        }
        declaration.reference = Some(relative);
    } else if let Some(url) = url {
        let named_by = match attrs.get("type") {
            Some(kind) => reference::NamedBy::TypedInput {
                download: kind == "tarball" || kind == "file",
            },
            None => reference::NamedBy::Input,
        };
        let mut parsed = reference::parse_named(url, named_by)
            .map_err(|err| super::in_input(&[name.to_owned()], err))?;
        declaration.unread_options = !reference::plain_git_options(url);
        declaration.typed = matches!(named_by, reference::NamedBy::TypedInput { .. });
        let kind = parsed.get("type").and_then(|kind| kind.as_str());
        if named_by == reference::NamedBy::Input && matches!(kind, Some("tarball" | "file")) {
            declaration.ignored = reference::ignored_parameters(url);
        }
        reference::check_null_device(name, url, &parsed, &attrs)?;
        // Attributes beside a URL refine it, as in `{ url = …; dir = …; }`.
        for (key, value) in attrs {
            // Nix refuses each attribute there. Of two different ones, neither may
            // be dropped.
            if key != "type"
                && parsed.get(&key).is_some_and(|given| {
                    *given != value
                        && !(key == "narHash"
                            && given
                                .as_str()
                                .zip(value.as_str())
                                .is_some_and(|(given, value)| super::same_nar_hash(given, value)))
                })
            {
                return Err(invalid(format!(
                    "input '{name}': '{key}' differs from the one in 'url'"
                )));
            }
            parsed.insert(key, value);
        }
        reference::drop_empty_dir(&mut parsed);
        reference::check_attrs(name, &parsed)?;
        declaration.reference = Some(parsed);
    } else if !attrs.is_empty() {
        reference::drop_empty_dir(&mut attrs);
        reference::check_attrs(name, &attrs)?;
        declaration.reference = Some(attrs);
    }
    if let Some(reference) = &declaration.reference {
        check_relative(name, reference)?;
    }
    if declaration.reference.is_some() && declaration.follows.is_some() {
        return Err(invalid(format!(
            "input '{name}' has both a reference and 'follows'"
        )));
    }
    Ok(declaration)
}

/// Evaluation reads no other relative path from a lock.
pub(super) fn check_relative(name: &str, reference: &Attrs) -> Result<(), BuildError> {
    if !own::is_relative(reference) {
        return Ok(());
    }
    let plain = reference["path"].as_str().is_some_and(|path| {
        !path.is_empty()
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._/".contains(&b))
    });
    if reference.len() != 2 || !plain {
        return Err(BuildError::Unsupported(format!(
            "input '{name}': a relative path with options or with characters other than \
             letters, digits and '+-._/'"
        )));
    }
    Ok(())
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
    fn a_literal_becomes_the_path_that_nix_locks() {
        let path = ["a", "b"].map(str::to_owned);
        for (dir, literal, relative) in [
            ("", "./b", Some("b")),
            ("", "./.", Some(".")),
            ("", "./b/../c/.", Some("c")),
            ("a", "../b", Some("../b")),
            ("a", "../a/b", Some("b")),
            ("a", "../.", Some("..")),
            ("a/c", "../../b", Some("../../b")),
            // Any directory name.
            ("a b", "../b", Some("../b")),
            ("\u{fc}", "../b", Some("../b")),
            ("a\"", "../b", Some("../b")),
            ("a${x}", "../b", Some("../b")),
            // Not a literal path.
            ("a", "\"path:../b\"", Some("../b")),
            // Out of the source, also to come back.
            ("", "../b", None),
            ("a", "../../b", None),
            ("a", "../../a/b", None),
        ] {
            let flake = format!("{{ inputs.a.inputs.b.url = {literal}; outputs = _: {{ }}; }}");
            let named = references(&flake, dir).unwrap_or_default();
            let named = named
                .iter()
                .find(|(input, _)| *input == path)
                .map(|(_, attrs)| attrs["path"].as_str().unwrap())
                .filter(|named| own::join(dir, named).is_some());
            assert_eq!(named, relative, "{dir:?} {literal}");
        }
    }
}
