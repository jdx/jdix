//! Structured attributes (`__structuredAttrs = true`), as Nix 2.36 hands them
//! to a builder.
//!
//! Nix's manual describes the interface: the attributes go to the builder as
//! JSON in `.attrs.json`, with `outputs` mapped to the output paths, and as
//! Bash declarations in `.attrs.sh`. `NIX_ATTRS_JSON_FILE` and
//! `NIX_ATTRS_SH_FILE` name the two files, and no attribute becomes an
//! environment variable. The exact rendering below was matched against the
//! official 2.36 binary with probe derivations.

use super::{STORE, check_name, darwin_host_dep};
use crate::BuildError;
use crate::derivation::store::{Placeholders, StoreOutput};
use BuildError::{Invalid, Unsupported};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Inside the sandbox's build directory.
pub(super) const JSON_FILE: &str = ".attrs.json";
pub(super) const SH_FILE: &str = ".attrs.sh";

/// Attributes that change how Nix builds or checks an output. Building
/// without their effect would produce something Nix would not, so they must
/// be unset, `null`, `false` or empty. `passAsFile` is not one of them: with
/// structured attributes Nix 2.36 writes no `.attr-*` file and sets no
/// `<name>Path`, and keeps it as an ordinary attribute in `.attrs.json`.
const UNSUPPORTED: [&str; 7] = [
    "exportReferencesGraph",
    "impureEnvVars",
    "outputHash",
    "outputHashAlgo",
    "outputHashMode",
    "requiredSystemFeatures",
    "unsafeDiscardReferences",
];

fn empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// Check a structured derivation before anything runs. `outputs` maps each
/// output name to its store base name. `check_outputs` is false for a
/// development shell's root, whose outputs are never built.
pub(super) fn validate(
    attrs: &Map<String, Value>,
    env: &BTreeMap<String, String>,
    fields: [(&str, &str); 3],
    outputs: &BTreeMap<&str, &str>,
    check_outputs: bool,
) -> Result<(), BuildError> {
    // Nix keeps only the output paths in the environment of such a
    // derivation and passes none of it to the builder.
    if env.len() != outputs.len()
        || !outputs
            .iter()
            .all(|(name, path)| env.get(*name).and_then(|p| p.strip_prefix(STORE)) == Some(path))
    {
        return Err(Invalid(
            "environment does not match the output paths".into(),
        ));
    }
    // Without an `outputs` attribute, Nix declares only `out`.
    let declared = match attrs.get("outputs") {
        None => vec!["out"],
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| name.as_str().ok_or_else(|| Invalid("outputs".into())))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(Invalid("outputs".into())),
    };
    let unique: BTreeSet<&str> = declared.iter().copied().collect();
    if unique.len() != declared.len() || !unique.iter().eq(outputs.keys()) {
        return Err(Invalid(
            "outputs does not match the declared outputs".into(),
        ));
    }
    for (key, value) in attrs {
        match key.as_str() {
            "builder" | "name" | "system" => {
                let (_, expected) = fields.iter().find(|(k, _)| k == key).unwrap();
                if value.as_str() != Some(expected) {
                    return Err(Invalid(format!("structured attribute {key}")));
                }
            }
            "outputs" => (),
            "outputChecks" => {
                if check_outputs {
                    OutputChecks::parse(attrs, outputs)?;
                }
            }
            // Darwin stdenv lists an empty profile, which adds no rules.
            "__sandboxProfile" | "__propagatedSandboxProfile"
                if value
                    .as_array()
                    .is_some_and(|parts| parts.iter().all(|p| p.as_str() == Some(""))) => {}
            // As in the environment of an ordinary derivation.
            "__impureHostDeps"
                if fields
                    .iter()
                    .any(|(k, v)| *k == "system" && v.ends_with("-darwin"))
                    && value.as_array().is_some_and(|paths| {
                        paths
                            .iter()
                            .all(|p| p.as_str().is_some_and(darwin_host_dep))
                    }) => {}
            key if (UNSUPPORTED.contains(&key) || key.starts_with("__")) && !empty(value) => {
                return Err(Unsupported(key.to_owned()));
            }
            _ => (),
        }
    }
    Ok(())
}

/// Every string in the attributes, keys included, for the reference check.
pub(super) fn strings(attrs: &Map<String, Value>) -> Vec<&str> {
    let mut found = Vec::new();
    let mut pending = Vec::new();
    for (key, value) in attrs {
        found.push(key.as_str());
        pending.push(value);
    }
    while let Some(value) = pending.pop() {
        match value {
            Value::String(s) => found.push(s.as_str()),
            Value::Array(items) => pending.extend(items),
            Value::Object(map) => {
                for (key, value) in map {
                    found.push(key.as_str());
                    pending.push(value);
                }
            }
            _ => (),
        }
    }
    found
}

/// The two files for the build directory: the attributes with `outputs`
/// mapped to the full output paths, as JSON and as Bash declarations.
/// Placeholders are resolved in the finished text. Like Nix, that keeps the
/// order of the names as written, and both of two keys that become equal. No
/// character of a placeholder or a store path is ever escaped.
pub(super) fn files(
    attrs: &Map<String, Value>,
    outputs: &BTreeMap<String, String>,
) -> (String, String) {
    let placeholders = Placeholders::new(outputs);
    let mut attrs = attrs.clone();
    let outputs = outputs
        .iter()
        .map(|(name, path)| (name.clone(), Value::String(format!("{STORE}{path}"))))
        .collect();
    attrs.insert("outputs".into(), Value::Object(outputs));
    let mut json = String::new();
    write_json(&mut json, &Value::Object(attrs.clone()));
    (
        placeholders.resolve(&json),
        placeholders.resolve(&shell(&attrs)),
    )
}

/// Compact JSON with sorted keys, as Nix writes it: non-ASCII text stays
/// literal, and floats use the C++ JSON library's layout (`1e+20`, `2.0`).
fn write_json(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => write_number(out, n),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push('{');
            for (i, (key, item)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_json(out, item);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_number(out: &mut String, n: &Number) {
    match (n.as_i64(), n.as_u64(), n.as_f64()) {
        (Some(i), _, _) => {
            let _ = write!(out, "{i}");
        }
        (_, Some(u), _) => {
            let _ = write!(out, "{u}");
        }
        (_, _, Some(f)) => write_float(out, f),
        _ => out.push_str("null"),
    }
}

/// The shortest round-trip digits, laid out like the C++ JSON library Nix
/// uses: plain notation for decimal exponents from -4 to 15, otherwise
/// `d.ddde±XX`. Integral values keep a `.0`.
fn write_float(out: &mut String, f: f64) {
    if !f.is_finite() {
        out.push_str("null");
        return;
    }
    if f.is_sign_negative() {
        out.push('-');
    }
    let f = f.abs();
    if f == 0.0 {
        out.push_str("0.0");
        return;
    }
    // `{:e}` gives the shortest digits as `d.ddde<exp>`.
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    // The value is 0.<digits> * 10^n.
    let n = exp.parse::<i32>().unwrap() + 1;
    if k <= n && n <= 15 {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', (n - k) as usize));
        out.push_str(".0");
    } else if 0 < n && n <= 15 {
        let (int, frac) = digits.split_at(n as usize);
        let _ = write!(out, "{int}.{frac}");
    } else if -4 < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-n) as usize));
        out.push_str(&digits);
    } else {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            let _ = write!(out, ".{rest}");
        }
        let e = n - 1;
        let _ = write!(out, "e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn bash_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

/// A Bash word for a value that is not a list or set, if Nix writes one.
/// Integers become 32-bit integers, wrapping. A float is written only if
/// it is integral in single precision. It is then truncated to a 32-bit
/// integer, and out-of-range values become the minimum, as on x86-64.
fn scalar(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => "''".into(),
        Value::Bool(true) => "1".into(),
        Value::Bool(false) => String::new(),
        Value::String(s) => quote(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i as i32).to_string()
            } else if let Some(u) = n.as_u64() {
                (u as i32).to_string()
            } else {
                let f = n.as_f64()?;
                let single = f as f32;
                if single.ceil() != single {
                    return None;
                }
                if (-2_147_483_648.0..2_147_483_648.0).contains(&f) {
                    (f as i32).to_string()
                } else {
                    i32::MIN.to_string()
                }
            }
        }
        Value::Array(_) | Value::Object(_) => return None,
    })
}

/// `declare` statements for every attribute Bash can hold: a scalar, a list
/// of scalars or a set of scalars, under a valid Bash name. Nix skips the
/// rest without a warning.
fn shell(attrs: &Map<String, Value>) -> String {
    let mut entries: Vec<_> = attrs.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out = String::new();
    for (key, value) in entries {
        if !bash_name(key) {
            continue;
        }
        let line = match value {
            Value::Array(items) => items
                .iter()
                .map(|item| scalar(item).map(|s| s + " "))
                .collect::<Option<String>>()
                .map(|items| format!("declare -a {key}=({items})")),
            Value::Object(map) => {
                let mut items: Vec<_> = map.iter().collect();
                items.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                items
                    .into_iter()
                    .map(|(k, v)| scalar(v).map(|s| format!("[{}]={s} ", quote(k))))
                    .collect::<Option<String>>()
                    .map(|items| format!("declare -A {key}=({items})"))
            }
            scalar_value => scalar(scalar_value).map(|s| format!("declare {key}={s}")),
        };
        if let Some(line) = line {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Checks for a derivation output. For `outputChecks.<output>`, Nix 2.36 ignores
/// checks for outputs a derivation does not have, unknown keys and
/// `ignoreSelfRefs`, and treats the output itself as one of its requisites.
/// An output name in a list stands for that output's path, any output of the
/// derivation. The top-level `allowedReferences` and similar attributes have
/// no effect with structured attributes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutputChecks {
    allowed_references: Option<BTreeSet<String>>,
    allowed_requisites: Option<BTreeSet<String>>,
    disallowed_references: BTreeSet<String>,
    disallowed_requisites: BTreeSet<String>,
    max_size: Option<u64>,
}

impl OutputChecks {
    /// The checks by output name. `outputs` maps every output of the
    /// derivation to its store base name.
    pub(super) fn parse(
        attrs: &Map<String, Value>,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        let checks = match attrs.get("outputChecks") {
            None => return Ok(BTreeMap::new()),
            Some(Value::Object(checks)) => checks,
            Some(_) => return Err(Invalid("outputChecks".into())),
        };
        // Nix checks the types in every entry, even for outputs the
        // derivation does not have, whose checks are then ignored.
        for (name, entry) in checks {
            let bad = |what: &str| Invalid(format!("outputChecks.{name}{what}"));
            let entry = entry.as_object().ok_or_else(|| bad(""))?;
            for (key, value) in entry {
                let ok = match key.as_str() {
                    "allowedReferences"
                    | "allowedRequisites"
                    | "disallowedReferences"
                    | "disallowedRequisites" => value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string)),
                    "maxSize" | "maxClosureSize" => value.is_number(),
                    _ => true,
                };
                if !ok {
                    return Err(bad(&format!(".{key}")));
                }
            }
        }
        let mut parsed = BTreeMap::new();
        for (name, entry) in checks {
            if let Some(entry) = entry.as_object()
                && outputs.contains_key(name.as_str())
            {
                parsed.insert(name.clone(), Self::parse_one(name, entry, outputs)?);
            }
        }
        Ok(parsed)
    }

    fn parse_one(
        output: &str,
        checks: &Map<String, Value>,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<Self, BuildError> {
        let invalid = |what: &str| Invalid(format!("outputChecks.{output}.{what}"));
        let paths = |key: &str| -> Result<Option<BTreeSet<String>>, BuildError> {
            let Some(value) = checks.get(key) else {
                return Ok(None);
            };
            let items = value.as_array().ok_or_else(|| invalid(key))?;
            let mut paths = BTreeSet::new();
            for item in items {
                let item = item.as_str().ok_or_else(|| invalid(key))?;
                let path = checked_reference(item, outputs).ok_or_else(|| {
                    Invalid(format!(
                        "outputChecks.{output}.{key} names output {item:?}, \
                         which this derivation does not have"
                    ))
                })?;
                paths.insert(path);
            }
            Ok(Some(paths))
        };
        if checks.contains_key("maxClosureSize") {
            return Err(Unsupported(format!(
                "outputChecks.{output}.maxClosureSize: the closure sizes of cached inputs are unknown"
            )));
        }
        let max_size = match checks.get("maxSize") {
            None => None,
            // Nix reads a Nix float such as `1000000.0` as the same limit.
            // Reject the fractional and negative values it would truncate
            // or wrap.
            Some(value) => Some(
                value
                    .as_u64()
                    .or_else(|| {
                        value
                            .as_f64()
                            .filter(|f| {
                                f.fract() == 0.0 && (0.0..18446744073709551616.0).contains(f)
                            })
                            .map(|f| f as u64)
                    })
                    .ok_or_else(|| invalid("maxSize"))?,
            ),
        };
        Ok(Self {
            allowed_references: paths("allowedReferences")?,
            allowed_requisites: paths("allowedRequisites")?,
            disallowed_references: paths("disallowedReferences")?.unwrap_or_default(),
            disallowed_requisites: paths("disallowedRequisites")?.unwrap_or_default(),
            max_size,
        })
    }

    /// The checks of a derivation without structured attributes, whose four
    /// reference lists are whitespace-separated variables. A denylist that is
    /// empty has no effect, but an allowlist that is present and empty, as
    /// Nix writes `[ ]`, `null` and `false`, permits nothing.
    pub(super) fn parse_legacy(
        env: &BTreeMap<String, String>,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        let paths = |key: &str| -> Result<Option<BTreeSet<String>>, BuildError> {
            env.get(key)
                .map(|value| {
                    value
                        .split([' ', '\t', '\n', '\r'])
                        .filter(|path| !path.is_empty())
                        .map(|path| {
                            checked_reference(path, outputs).ok_or_else(|| {
                                Invalid(format!("invalid {key} path or output {path:?}"))
                            })
                        })
                        .collect()
                })
                .transpose()
        };
        let every = Self {
            allowed_references: paths("allowedReferences")?,
            allowed_requisites: paths("allowedRequisites")?,
            disallowed_references: paths("disallowedReferences")?.unwrap_or_default(),
            disallowed_requisites: paths("disallowedRequisites")?.unwrap_or_default(),
            max_size: None,
        };
        if every == Self::default() {
            return Ok(BTreeMap::new());
        }
        // Like Nix, apply the same lists to every output. Its legacy
        // recursive checks ignore the output itself, but not its siblings.
        // A direct self-reference is checked like any other.
        Ok(outputs
            .iter()
            .map(|(name, path)| {
                let own = format!("{STORE}{path}");
                let mut checks = every.clone();
                checks.disallowed_requisites.remove(&own);
                if let Some(allowed) = &mut checks.allowed_requisites {
                    allowed.insert(own);
                }
                ((*name).to_owned(), checks)
            })
            .collect())
    }

    /// Check a built output: its NAR size, its references and its runtime
    /// closure, which includes the output itself.
    pub(crate) fn check(&self, output: &StoreOutput, nar_size: u64) -> Result<(), BuildError> {
        let requisites: BTreeSet<_> = output
            .runtime_closure
            .iter()
            .map(|o| o.store_path.clone())
            .collect();
        self.check_paths(
            &output.object.store_path,
            nar_size,
            &output.object.references,
            &requisites,
        )
    }

    /// Like [Self::check], with the references and requisites as store
    /// paths. Checking part of the closure never rejects a valid output.
    pub(crate) fn check_paths(
        &self,
        store_path: &str,
        nar_size: u64,
        references: &BTreeSet<String>,
        requisites: &BTreeSet<String>,
    ) -> Result<(), BuildError> {
        if let Some(limit) = self.max_size.filter(|limit| nar_size > *limit) {
            return Err(BuildError::TooLarge {
                output: store_path.to_owned(),
                size: nar_size,
                limit,
            });
        }
        let outside = |found: &BTreeSet<String>, allowed: &Option<BTreeSet<String>>| {
            allowed
                .as_ref()
                .map(|allowed| found.difference(allowed).cloned().collect::<BTreeSet<_>>())
        };
        let inside = |found: &BTreeSet<String>, banned: &BTreeSet<String>| {
            Some(found.intersection(banned).cloned().collect::<BTreeSet<_>>())
        };
        for bad in [
            outside(references, &self.allowed_references),
            outside(requisites, &self.allowed_requisites),
            inside(references, &self.disallowed_references),
            inside(requisites, &self.disallowed_requisites),
        ]
        .into_iter()
        .flatten()
        {
            if !bad.is_empty() {
                return Err(BuildError::Disallowed {
                    output: store_path.to_owned(),
                    paths: bad.into_iter().collect(),
                });
            }
        }
        Ok(())
    }
}

fn checked_reference(value: &str, outputs: &BTreeMap<&str, &str>) -> Option<String> {
    match value.strip_prefix(STORE) {
        Some(name) if check_name(name).is_ok() => Some(value.to_owned()),
        _ => outputs.get(value).map(|name| format!("{STORE}{name}")),
    }
}

#[cfg(test)]
mod tests;
