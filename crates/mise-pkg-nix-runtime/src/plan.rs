use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Error, ErrorKind};

/// A single top-level derivation with concrete, canonical output paths.
/// The raw v4 derivation retains the builder, environment and input references.
/// No dependency graph or store contents are materialized for the caller.
#[derive(Debug)]
pub struct DerivationPlan {
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    pub derivation: Value,
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

// Version 4 uses bare store object names, including for output paths.
fn store_path(object: &str) -> io::Result<String> {
    let (digest, name) = object
        .split_once('-')
        .ok_or_else(|| invalid("missing store name"))?;
    if digest.len() != 32
        || !digest
            .bytes()
            .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
        || name.is_empty()
        || name.len() > 211
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
    {
        return Err(invalid("invalid store object name"));
    }
    Ok(format!("/nix/store/{object}"))
}

/// A top-level derivation and every derivation in its build closure, as
/// reported by `nix derivation show --recursive`. Keys are full `.drv` store
/// paths. Each value is the raw version 4 derivation, including the root.
/// Only the root is checked as strictly as a [DerivationPlan]. The others
/// are untrusted data for inspection.
#[derive(Debug)]
pub struct DerivationClosure {
    pub root: DerivationPlan,
    pub derivations: BTreeMap<String, Value>,
}

fn document(bytes: &[u8]) -> io::Result<serde_json::Map<String, Value>> {
    let mut document: Value = serde_json::from_slice(bytes)?;
    if document["version"] != 4 {
        return Err(invalid("expected Nix derivation JSON version 4"));
    }
    match document["derivations"].take() {
        Value::Object(map) if !map.is_empty() => Ok(map),
        _ => Err(invalid("missing derivations")),
    }
}

impl DerivationClosure {
    pub(super) fn parse(bytes: &[u8], system: &str) -> io::Result<Self> {
        let entries = document(bytes)?;
        let mut derivations = BTreeMap::new();
        for (key, value) in entries {
            derivations.insert(store_path(&key)?, value);
        }
        // The root is the only derivation no other one references, as an
        // input derivation or as a plain source (a discarded output dependency).
        let bare = |path: &str| path.strip_prefix("/nix/store/").unwrap_or(path).to_owned();
        let mut referenced = BTreeSet::new();
        for drv in derivations.values() {
            if let Some(drvs) = drv["inputs"]["drvs"].as_object() {
                referenced.extend(drvs.keys().map(|d| bare(d)));
            }
            if let Some(srcs) = drv["inputs"]["srcs"].as_array() {
                referenced.extend(srcs.iter().filter_map(Value::as_str).map(bare));
            }
        }
        let mut roots = derivations
            .keys()
            .filter(|path| !referenced.contains(&bare(path)));
        let (Some(root), None) = (roots.next(), roots.next()) else {
            return Err(invalid("expected exactly one root derivation"));
        };
        let object = root.strip_prefix("/nix/store/").unwrap_or(root).to_owned();
        let value = derivations[root].clone();
        let root = DerivationPlan::from_entry(&object, value, system)?;
        Ok(Self { root, derivations })
    }
}

impl DerivationPlan {
    pub(super) fn parse(bytes: &[u8], system: &str) -> io::Result<Self> {
        let mut entries = document(bytes)?;
        if entries.len() != 1 {
            return Err(invalid("expected one top-level derivation"));
        }
        let (key, value) = entries.iter_mut().next().unwrap();
        Self::from_entry(key, value.take(), system)
    }

    fn from_entry(key: &str, mut value: Value, system: &str) -> io::Result<Self> {
        // Builtin builders (e.g. fixed-output fetchurl) run on any platform.
        let builtin = value["system"] == "builtin"
            && value["builder"]
                .as_str()
                .is_some_and(|b| b.starts_with("builtin:"));
        if !key.ends_with(".drv")
            || value["version"] != 4
            || (value["system"] != system && !builtin)
        {
            return Err(invalid("unexpected derivation, version or target system"));
        }
        if !value["builder"].is_string()
            || !value["args"].is_array()
            || !value["env"].is_object()
            || !value["inputs"]["drvs"].is_object()
            || !value["inputs"]["srcs"].is_array()
        {
            return Err(invalid("incomplete derivation JSON"));
        }
        let drv_path = store_path(key)?;
        let outputs = value["outputs"]
            .as_object()
            .filter(|map| !map.is_empty())
            .ok_or_else(|| invalid("missing derivation outputs"))?;
        let mut paths = BTreeMap::new();
        for (name, output) in outputs {
            // For fixed-output derivations v4 records the content address
            // instead of a path. Nix sets the concrete store path in env.out.
            let path =
                if name == "out" && output["hash"].is_string() && output["method"].is_string() {
                    value["env"]["out"]
                        .as_str()
                        .and_then(|p| p.strip_prefix("/nix/store/"))
                } else {
                    output["path"].as_str()
                }
                .ok_or_else(|| invalid("output path requires realization"))?;
            paths.insert(name.clone(), store_path(path)?);
        }
        Ok(Self {
            drv_path,
            outputs: paths,
            derivation: value.take(),
        })
    }
}
