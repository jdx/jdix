//! Native realization of `fetch-from-pypi.sh` fixed-output derivations (used by
//! `poetry2nix`, `pyproject-nix`, and `uv2nix`), without running a builder or
//! giving any sandbox network access.
//!
//! The fetcher downloads `predictedURL` first when present. If `predictedURL`
//! is empty or fails to fetch, it queries PyPI's JSON API at
//! `https://pypi.org/pypi/<pname>/<version>/json`, finds the `https://` URL
//! whose `filename` matches `file`, downloads it, and verifies the pinned flat
//! output hash.

use super::{Json, Kind, Method, Recipe, STORE, Upstream, check_name, downloadable};
use crate::{BuildError, Input};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::io::Read;

/// Maximum PyPI JSON API response size read into memory.
const MAX_PYPI_JSON: u64 = 16 << 20;

/// Unset or empty stdenv / fetch hooks and flags that could alter a PyPI
/// download if populated.
const UNSUPPORTED_NONEMPTY_ENV: &[&str] = &[
    "BASH_ENV",
    "patches",
    "preFetch",
    "postFetch",
    "preHook",
    "postHook",
    "preUnpack",
    "unpackPhase",
    "postUnpack",
    "unpackCmd",
    "prePatch",
    "patchPhase",
    "postPatch",
    "preConfigure",
    "configurePhase",
    "postConfigure",
    "preBuild",
    "buildPhase",
    "postBuild",
    "preInstall",
    "installPhase",
    "postInstall",
    "preFixup",
    "fixupPhase",
    "postFixup",
    "prePhases",
    "postPhases",
    "phases",
    "buildCommand",
    "buildCommandPath",
    "doCheck",
    "doInstallCheck",
];

/// PyPI JSON API lookup parameters for falling back when `predictedURL` is
/// absent or fails to fetch.
#[derive(Clone, Debug)]
pub(super) struct PypiLookup {
    pub(super) pname: String,
    pub(super) version: String,
    pub(super) file: String,
}

impl PypiLookup {
    pub(super) fn api_url(&self) -> String {
        format!("https://pypi.org/pypi/{}/{}/json", self.pname, self.version)
    }
}

/// Native `fetch-from-pypi.sh` download parameters.
#[derive(Clone, Debug)]
pub(super) struct PypiFetch {
    pub(super) predicted_url: Option<String>,
    pub(super) lookup: Option<PypiLookup>,
}

#[derive(Deserialize)]
struct PypiRelease {
    urls: Vec<PypiFile>,
}

#[derive(Deserialize)]
struct PypiFile {
    filename: String,
    url: String,
}

/// Match `fetch-from-pypi.sh` invoked through bash, either via stdenv's
/// 3-argument `source-stdenv.sh` wrapper or the legacy 2-argument form.
fn is_pypi_script(json: &Json, inputs: &BTreeSet<Input>) -> bool {
    if super::stdenv_script(json, "-fetch-from-pypi.sh", inputs).is_some() {
        return true;
    }
    let [flag, script] = json.args.as_slice() else {
        return false;
    };
    let Some(script) = script.strip_prefix(STORE) else {
        return false;
    };
    let Some(shell) = json
        .builder
        .strip_prefix(STORE)
        .and_then(|rest| rest.strip_suffix("/bin/bash"))
    else {
        return false;
    };
    flag == "-e"
        && script.ends_with("-fetch-from-pypi.sh")
        && check_name(shell).is_ok()
        && check_name(script).is_ok()
        && inputs.contains(&Input::Source(script.to_owned()))
}

fn valid_pypi_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn valid_pypi_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+!".contains(&b))
}

fn valid_pypi_file(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

/// Recognize `fetch-from-pypi.sh` derivations and validate their environment
/// fail-closed.
pub(super) fn recipe(
    json: &Json,
    method: Method,
    inputs: &BTreeSet<Input>,
) -> Option<Result<Recipe, String>> {
    if !is_pypi_script(json, inputs) {
        return None;
    }
    let env = &json.env;
    Some((|| {
        if method != Method::Flat {
            return Err("poetry2nix PyPI download without a flat hash".to_owned());
        }
        if env.get("outputHashMode").map(String::as_str) != Some("flat") {
            return Err("outputHashMode disagrees with the output".into());
        }
        if env.get("passAsFile").is_some_and(|names| !names.is_empty()) {
            return Err("passAsFile is unsupported".into());
        }
        if env.get("curlOpts").is_some_and(|opts| !opts.is_empty())
            || env.get("curlOptsList").is_some_and(|opts| !opts.is_empty())
        {
            return Err("curl options are unsupported".into());
        }
        if env.get("netrcPhase").is_some_and(|phase| !phase.is_empty()) {
            return Err("netrcPhase is unsupported".into());
        }
        if !matches!(
            env.get("isWheel").map(String::as_str),
            None | Some("" | "0" | "1")
        ) {
            return Err("isWheel is not a boolean".into());
        }
        for &key in UNSUPPORTED_NONEMPTY_ENV {
            if env.get(key).is_some_and(|v| !v.is_empty()) {
                return Err(format!("poetry2nix PyPI {key} is unsupported"));
            }
        }

        let predicted_url = match env.get("predictedURL").map(String::as_str) {
            None | Some("") => None,
            Some(url) if downloadable(url) => Some(url.to_owned()),
            Some(_) => return Err("poetry2nix predictedURL must be a plain HTTPS URL".into()),
        };

        let pname = env.get("pname").map_or("", String::as_str);
        if !pname.is_empty() && !valid_pypi_name(pname) {
            return Err(format!("invalid PyPI pname {pname:?}"));
        }
        let version = env.get("version").map_or("", String::as_str);
        if !version.is_empty() && !valid_pypi_version(version) {
            return Err(format!("invalid PyPI version {version:?}"));
        }
        let file = env.get("file").map_or("", String::as_str);
        if !file.is_empty() && !valid_pypi_file(file) {
            return Err(format!("invalid PyPI file {file:?}"));
        }

        let lookup = if !pname.is_empty() && !version.is_empty() && !file.is_empty() {
            Some(PypiLookup {
                pname: pname.to_owned(),
                version: version.to_owned(),
                file: file.to_owned(),
            })
        } else {
            None
        };

        if predicted_url.is_none() && lookup.is_none() {
            return Err(
                "poetry2nix PyPI download requires predictedURL or pname, version, and file".into(),
            );
        }

        // A sibling such as nixpkgs' fetchPypi for the same file can list
        // explicit URLs without consulting a live index, so prefer it.
        Ok(Recipe {
            urls: predicted_url.iter().cloned().collect(),
            mirrors: None,
            kind: Kind::Pypi(PypiFetch {
                predicted_url,
                lookup,
            }),
            fallback: true,
        })
    })())
}

/// Query PyPI's JSON API for `lookup` and return the verified `https://`
/// download URL matching `lookup.file`.
pub(super) fn resolve_url(
    drv: &str,
    lookup: &PypiLookup,
    upstream: &mut Upstream<'_>,
) -> Result<String, BuildError> {
    let api_url = lookup.api_url();
    let body = upstream.get(&api_url).map_err(|source| BuildError::Fetch {
        url: api_url.clone(),
        source,
    })?;
    let mut bytes = Vec::new();
    body.take(MAX_PYPI_JSON + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| BuildError::Fetch {
            url: api_url.clone(),
            source,
        })?;
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    if bytes.len() as u64 > MAX_PYPI_JSON {
        return Err(failed("PyPI JSON response exceeds size limit".into()));
    }
    let release: PypiRelease = serde_json::from_slice(&bytes)
        .map_err(|err| failed(format!("invalid PyPI JSON from {api_url}: {err}")))?;
    let entry = release
        .urls
        .into_iter()
        .find(|entry| entry.filename == lookup.file)
        .ok_or_else(|| {
            failed(format!(
                "file {} not found in PyPI metadata {api_url}",
                lookup.file
            ))
        })?;
    if !downloadable(&entry.url) {
        return Err(failed(format!(
            "PyPI metadata returned non-HTTPS URL for {}",
            lookup.file
        )));
    }
    Ok(entry.url)
}
