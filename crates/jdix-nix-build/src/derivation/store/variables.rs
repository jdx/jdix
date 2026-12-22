//! The variables and files a derivation gives its builder.

use super::{STORE, nix32, placeholder};
use crate::BuildError;
use crate::derivation::{Derivation, structured};
use BuildError::Unsupported;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The placeholder of each output of one derivation, with the output's path.
/// The placeholder of any other name is plain text.
pub(in crate::derivation) struct Placeholders(Vec<(String, String)>);

impl Placeholders {
    /// `outputs` maps every output name to its store base name.
    pub(in crate::derivation) fn new(outputs: &BTreeMap<String, String>) -> Self {
        let resolved = outputs
            .iter()
            .map(|(name, path)| (placeholder(name), format!("{STORE}{path}")))
            .collect();
        Self(resolved)
    }

    /// Replace every occurrence, whatever text surrounds it. An output path
    /// never completes another placeholder, so the order does not matter.
    pub(in crate::derivation) fn resolve(&self, text: &str) -> String {
        self.0
            .iter()
            .fold(text.to_owned(), |text, (placeholder, path)| {
                text.replace(placeholder, path)
            })
    }

    fn found_in(&self, text: &str) -> bool {
        self.0
            .iter()
            .any(|(placeholder, _)| text.contains(placeholder))
    }
}

/// The two files of structured attributes, by name in the build directory.
/// `graphs` are the values of their reference graphs.
pub(in crate::derivation) fn attribute_files(
    attrs: &Map<String, Value>,
    outputs: &BTreeMap<String, String>,
    graphs: Map<String, Value>,
) -> Vec<(String, String)> {
    let (json, sh) = structured::files(attrs, outputs, graphs);
    vec![
        (structured::JSON_FILE.into(), json),
        (structured::SH_FILE.into(), sh),
    ]
}

/// Where the value of a variable comes from, by the attribute's name.
enum Source<'a> {
    Value(&'a str),
    /// The path of the file that holds the value.
    File(&'a str),
}

/// The name of every variable the derivation sets, as its builder gets it.
/// Refuses names that jdix cannot pass on. `built` is false for the root of a
/// development shell. This needs no inputs, so planners can call
/// [check_names] before they realize any.
fn names<'a>(
    drv: &'a Derivation,
    placeholders: &Placeholders,
    built: bool,
) -> Result<BTreeMap<String, Source<'a>>, BuildError> {
    // Only Linux builds follow an output path in a variable's name. macOS
    // and development shells move the output but rewrite values alone.
    if (!built || cfg!(target_os = "macos"))
        && let Some(name) = drv.env.keys().find(|name| placeholders.found_in(name))
    {
        return Err(Unsupported(format!(
            "output placeholder in the variable name {name:?}"
        )));
    }
    let listed = drv.pass_as_file();
    // By name as written. `<name>Path` sorts after `<name>`, so a variable the
    // derivation sets itself replaces the path of a file.
    let mut written = BTreeMap::new();
    for name in drv.env.keys() {
        if listed.contains(name.as_str()) {
            written.insert(format!("{name}Path"), Source::File(name));
        } else {
            written.insert(name.clone(), Source::Value(name));
        }
    }
    let mut names = BTreeMap::new();
    for (name, source) in written {
        let resolved = placeholders.resolve(&name);
        // An output name may hold `=`, which would end the variable's name.
        if resolved.contains('=') {
            return Err(Unsupported(format!(
                "variable name {name:?} with an output path that holds \"=\""
            )));
        }
        // Nix passes both variables, which a map cannot hold.
        if names.insert(resolved, source).is_some() {
            return Err(Unsupported(format!(
                "variable {name:?} has the same name as another one"
            )));
        }
    }
    Ok(names)
}

/// Refuse a derivation whose variable names [Variables::new] would refuse.
pub(in crate::derivation) fn check_names(drv: &Derivation, built: bool) -> Result<(), BuildError> {
    if drv.structured_attrs.is_some() {
        return Ok(());
    }
    let outputs = drv
        .outputs
        .iter()
        .map(|(name, output)| (name.clone(), output.path.clone()))
        .collect();
    names(drv, &Placeholders::new(&outputs), built).map(|_| ())
}

/// The name in `/build` of the file that holds a variable's value.
fn file_name(variable: &str) -> String {
    let hash = nix32(&Sha256::digest(variable).into());
    format!(".attr-{}", &hash["sha256:".len()..])
}

/// What the derivation adds to the builder's default variables.
#[derive(Default)]
pub(super) struct Variables {
    pub(super) env: BTreeMap<String, String>,
    /// File names and contents, relative to `/build`.
    pub(super) files: Vec<(String, String)>,
    /// The variables in `env` that name one of `files`.
    pub(super) build_paths: BTreeSet<String>,
}

impl Variables {
    /// `outputs` maps every output name to its store base name. `built` is
    /// false for the root of a development shell.
    pub(super) fn new(
        drv: &Derivation,
        outputs: &BTreeMap<String, String>,
        placeholders: &Placeholders,
        built: bool,
    ) -> Result<Self, BuildError> {
        let mut found = Self::default();
        if let Some(attrs) = &drv.structured_attrs {
            // The builder sees the attributes only through the two files.
            found.files = attribute_files(attrs, outputs, Map::new());
            for (name, file) in [
                ("NIX_ATTRS_JSON_FILE", structured::JSON_FILE),
                ("NIX_ATTRS_SH_FILE", structured::SH_FILE),
            ] {
                found.env.insert(name.into(), format!("/build/{file}"));
                found.build_paths.insert(name.into());
            }
            return Ok(found);
        }
        // A listed variable has its file even if its path is replaced.
        for name in drv.pass_as_file() {
            if let Some(value) = drv.env.get(name) {
                let value = placeholders.resolve(value);
                found.files.push((file_name(name), value));
            }
        }
        for (name, source) in names(drv, placeholders, built)? {
            let value = match source {
                Source::Value(attribute) => placeholders.resolve(&drv.env[attribute]),
                Source::File(attribute) => {
                    found.build_paths.insert(name.clone());
                    format!("/build/{}", file_name(attribute))
                }
            };
            found.env.insert(name, value);
        }
        Ok(found)
    }
}
