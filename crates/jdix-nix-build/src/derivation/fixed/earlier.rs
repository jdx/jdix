//! Dependency fetches of earlier releases. Up to 1.4, jdix fetched these outputs
//! itself, where now their own builders run. A receipt from then still lists
//! them as fetched, so a replay has to know them and what they were made from.

use super::deps::Attributes;
use super::{Json, Method, SourceInput, check_name, source_directory, source_input, stdenv_script};
use crate::Input;
use crate::derivation::STORE;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// What `fetchNpmDeps`, `fetchPnpmDeps`, `fetchYarnBerryDeps` or a Composer
/// repository or vendor directory was made from, or `None` for anything else.
/// These are the inputs that an earlier plan had, no more and no less: it is
/// compared with its receipt.
pub(super) fn sources(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Vec<SourceInput>> {
    if method != Method::Nar {
        return None;
    }
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    let tools = attrs.get("nativeBuildInputs").ok()?;
    let has_tool = |known: fn(&str) -> bool| {
        tools
            .split_ascii_whitespace()
            .filter_map(|path| path.strip_prefix(STORE))
            .filter(|name| check_name(name).is_ok())
            .filter_map(|name| Some(name.split_once('-')?.1))
            .any(known)
    };
    let phase = |key: &str| attrs.get(key).unwrap_or_default();
    // Outer `None`: it is set, but not among the inputs.
    let input = |key: &str| {
        let path = attrs.get(key).ok()?;
        let path = match key {
            "src" => source_directory(&path),
            _ => &path,
        };
        match path {
            "" => Some(None),
            path => source_input(path, inputs, input_outputs).map(Some),
        }
    };

    let build = phase("buildPhase");
    let npm = |tool: &str| {
        tool.strip_prefix("prefetch-npm-deps")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    };
    if build.contains("prefetch-npm-deps") && has_tool(npm) {
        return Some(vec![input("src")??]);
    }
    let install = phase("installPhase");
    let pnpm = |tool: &str| {
        tool.strip_prefix("pnpm-")
            .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    };
    if install.contains("pnpm install")
        && install.contains("pnpm config set store-dir")
        && has_tool(pnpm)
    {
        return Some(vec![input("src")??]);
    }
    if build.contains("yarn-berry-fetcher")
        && has_tool(|tool| tool.starts_with("yarn-berry-4-fetcher"))
    {
        let lock = match input("yarnLock")? {
            Some(lock) => lock,
            None => input("src")??,
        };
        return Some([lock].into_iter().chain(input("missingHashes")?).collect());
    }
    let composer = |tool: &str| {
        tool.ends_with("composer-repository-hook.sh") || tool.ends_with("composer-vendor-hook.sh")
    };
    if has_tool(composer) {
        let src = input("src")??;
        return Some([src].into_iter().chain(input("composerLock")?).collect());
    }
    None
}
