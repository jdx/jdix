//! The constraints a derivation places on its outputs: allowed and disallowed
//! references and closure members, and size limits.
//!
//! Ordinary derivations declare four lists that apply to every output, and
//! structured ones an `outputChecks` entry per output. The rules, including
//! those the manual leaves out, were matched against the official 2.36 binary.

use super::store::StoreOutput;
use super::{STORE, check_name};
use crate::BuildError;
use BuildError::{Invalid, Unsupported};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The lists in the order Nix applies them.
const LISTS: [&str; 4] = [
    "allowedReferences",
    "allowedRequisites",
    "disallowedReferences",
    "disallowedRequisites",
];

/// The checks one output of a derivation must pass. Output names are already
/// resolved to full store paths, so an output can be checked on its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutputChecks {
    max_size: Option<u64>,
    // An empty allowlist permits nothing, unlike an absent one.
    allowed_references: Option<BTreeSet<String>>,
    allowed_requisites: Option<BTreeSet<String>>,
    disallowed_references: BTreeSet<String>,
    disallowed_requisites: BTreeSet<String>,
}

/// A list item. Paths sort before names, and names in byte order, so
/// resolving a set reports the same unknown name as Nix.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Item {
    Path(String),
    Output(String),
}

/// Well-formed checks whose output names are not resolved yet.
#[derive(Default)]
struct Declared {
    max_size: Option<u64>,
    max_closure_size: Option<u64>,
    /// In the order of [LISTS].
    lists: [Option<BTreeSet<Item>>; 4],
}

impl OutputChecks {
    /// The checks of a derivation with structured attributes, by output name.
    /// `outputs` maps every output of the derivation to its store base name.
    pub(super) fn parse(
        attrs: &Map<String, Value>,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        let Some(value) = attrs.get("outputChecks") else {
            return Ok(BTreeMap::new());
        };
        // Sorted, so the order of the attributes does not pick the error.
        let entries: BTreeMap<&String, &Value> = object(value, "outputChecks")?.iter().collect();
        // Like Nix, refuse a malformed entry even for an output that does
        // not exist, but never apply it.
        let mut declared = Vec::new();
        for (name, entry) in entries {
            let entry = Declared::parse(entry, &format!("outputChecks.{name}"))?;
            if outputs.contains_key(name.as_str()) {
                declared.push((name, entry));
            }
        }
        let mut checks = BTreeMap::new();
        let mut closure_limit = None;
        for (name, entry) in declared {
            let attribute = format!("outputChecks.{name}");
            if entry.max_closure_size.is_some() {
                closure_limit.get_or_insert_with(|| format!("{attribute}.maxClosureSize"));
            }
            let resolved = entry.resolve(outputs, &format!("{attribute}."))?;
            checks.insert(name.clone(), resolved);
        }
        // The sizes of cached objects are unknown, so neither is a closure's.
        // Fail now instead of after a build that cannot be accepted.
        match closure_limit {
            Some(attribute) => Err(Unsupported(attribute)),
            None => Ok(checks),
        }
    }

    /// The checks of an ordinary derivation, by output name. `env` holds its
    /// attributes as environment variables.
    pub(super) fn parse_legacy(
        env: &BTreeMap<String, String>,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        let mut declared = Declared::default();
        for (attribute, list) in LISTS.iter().zip(&mut declared.lists) {
            if let Some(value) = env.get(*attribute) {
                let items = value
                    .split([' ', '\t', '\n', '\r'])
                    .filter(|text| !text.is_empty())
                    .map(|text| item(text, attribute))
                    .collect::<Result<_, _>>()?;
                *list = Some(items);
            }
        }
        if declared.lists.iter().all(Option::is_none) {
            return Ok(BTreeMap::new());
        }
        let shared = declared.resolve(outputs, "")?;
        Ok(outputs
            .iter()
            .map(|(name, path)| {
                // Only here, an output is not its own requisite. Always
                // allowing it and never forbidding it has the same effect.
                let own = format!("{STORE}{path}");
                let mut checks = shared.clone();
                checks.disallowed_requisites.remove(&own);
                if let Some(allowed) = &mut checks.allowed_requisites {
                    allowed.insert(own);
                }
                ((*name).to_owned(), checks)
            })
            .collect())
    }

    /// Check a built output, given the size of its NAR.
    pub(crate) fn check(&self, output: &StoreOutput, nar_size: u64) -> Result<(), BuildError> {
        let requisites = output
            .runtime_closure
            .iter()
            .map(|object| object.store_path.clone())
            .collect();
        let object = &output.object;
        self.check_paths(
            &object.store_path,
            nar_size,
            &object.references,
            &requisites,
        )
    }

    /// Like [Self::check], for an object known only by its store path, its
    /// direct references and its closure, which includes the object itself.
    pub(crate) fn check_paths(
        &self,
        store_path: &str,
        nar_size: u64,
        references: &BTreeSet<String>,
        requisites: &BTreeSet<String>,
    ) -> Result<(), BuildError> {
        if let Some(limit) = self.max_size
            && nar_size > limit
        {
            return Err(BuildError::TooLarge {
                output: store_path.to_owned(),
                size: nar_size,
                limit,
            });
        }
        let outside = |found: &BTreeSet<String>, allowed: &Option<BTreeSet<String>>| match allowed {
            Some(allowed) => found.difference(allowed).cloned().collect(),
            None => Vec::new(),
        };
        let within = |found: &BTreeSet<String>, disallowed: &BTreeSet<String>| {
            found.intersection(disallowed).cloned().collect()
        };
        // Nix's order. Only the first list that fails is reported.
        for paths in [
            outside(references, &self.allowed_references),
            outside(requisites, &self.allowed_requisites),
            within(references, &self.disallowed_references),
            within(requisites, &self.disallowed_requisites),
        ] {
            if !paths.is_empty() {
                return Err(BuildError::Disallowed {
                    output: store_path.to_owned(),
                    paths,
                });
            }
        }
        Ok(())
    }
}

impl Declared {
    /// Parse one entry of `outputChecks`. Like Nix, ignore unknown keys and
    /// `ignoreSelfRefs`, which has no effect in 2.36.
    fn parse(entry: &Value, attribute: &str) -> Result<Self, BuildError> {
        let entry = object(entry, attribute)?;
        let limit = |key: &str| match entry.get(key) {
            Some(value) => size_limit(value, &format!("{attribute}.{key}")),
            None => Ok(None),
        };
        let mut declared = Self {
            max_size: limit("maxSize")?,
            max_closure_size: limit("maxClosureSize")?,
            ..Self::default()
        };
        for (key, list) in LISTS.iter().zip(&mut declared.lists) {
            if let Some(value) = entry.get(*key) {
                *list = Some(items(value, &format!("{attribute}.{key}"))?);
            }
        }
        Ok(declared)
    }

    /// Replace output names by paths. `prefix` precedes a list's name in
    /// errors.
    fn resolve(
        self,
        outputs: &BTreeMap<&str, &str>,
        prefix: &str,
    ) -> Result<OutputChecks, BuildError> {
        let mut lists = [None, None, None, None];
        for ((key, items), list) in LISTS.iter().zip(self.lists).zip(&mut lists) {
            let Some(items) = items else { continue };
            let paths = items
                .into_iter()
                .map(|item| match item {
                    Item::Path(path) => Ok(path),
                    Item::Output(name) => match outputs.get(name.as_str()) {
                        Some(path) => Ok(format!("{STORE}{path}")),
                        None => Err(Invalid(format!(
                            "{prefix}{key}: {name:?} is neither a store path nor an output of this derivation"
                        ))),
                    },
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            *list = Some(paths);
        }
        let [
            allowed_references,
            allowed_requisites,
            disallowed_references,
            disallowed_requisites,
        ] = lists;
        Ok(OutputChecks {
            max_size: self.max_size,
            allowed_references,
            allowed_requisites,
            disallowed_references: disallowed_references.unwrap_or_default(),
            disallowed_requisites: disallowed_requisites.unwrap_or_default(),
        })
    }
}

fn object<'a>(value: &'a Value, attribute: &str) -> Result<&'a Map<String, Value>, BuildError> {
    value
        .as_object()
        .ok_or_else(|| Invalid(format!("{attribute}: expected a set")))
}

fn items(value: &Value, attribute: &str) -> Result<BTreeSet<Item>, BuildError> {
    let malformed = || Invalid(format!("{attribute}: expected a list of strings"));
    value
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .map(|value| item(value.as_str().ok_or_else(malformed)?, attribute))
        .collect()
}

/// A size limit, or `None` for a number that limits nothing.
fn size_limit(value: &Value, attribute: &str) -> Result<Option<u64>, BuildError> {
    let Value::Number(number) = value else {
        return Err(Invalid(format!("{attribute}: expected a number")));
    };
    if let Some(limit) = number.as_u64() {
        return Ok(Some(limit));
    }
    let limit = number
        .as_f64()
        .ok_or_else(|| Invalid(format!("{attribute}: number out of range")))?;
    // Nix drops the fraction. A negative result limits nothing, and one that
    // needs more than 64 bits becomes zero, which no output can meet.
    Ok(if limit <= -1.0 {
        None
    } else if limit >= 2f64.powi(64) {
        Some(0)
    } else {
        Some(limit as u64)
    })
}

/// Whether `name` is the base name of a store path. Stricter than
/// [check_name], as Nix also limits the length and the first part.
fn is_base_name(name: &str) -> bool {
    check_name(name).is_ok()
        && name.len() <= 33 + 211
        && !matches!(name[33..].split('-').next(), Some("." | ".."))
}

/// Classify an item. Anything that is not exactly a store path counts as an
/// output name, even a path inside a store object.
fn item(text: &str, attribute: &str) -> Result<Item, BuildError> {
    let mut parts = Vec::new();
    if text.starts_with('/') {
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => parts.push(part),
            }
        }
    }
    if !matches!(parts[..], ["nix", "store", name] if is_base_name(name)) {
        return Ok(Item::Output(text.to_owned()));
    }
    // Nix decides by the normalized path, but then reads the name from the
    // text as written: `/nix/store/E/../D` stands for E, and
    // `/nix/store//D` for nothing.
    text.strip_prefix(STORE)
        .and_then(|rest| rest.split('/').next())
        .filter(|name| is_base_name(name))
        .map(|name| Item::Path(format!("{STORE}{name}")))
        .ok_or_else(|| Invalid(format!("{attribute}: badly spelled store path {text:?}")))
}

#[cfg(test)]
mod tests;
