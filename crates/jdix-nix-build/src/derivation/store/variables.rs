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

    pub(super) fn found_in(&self, text: &str) -> bool {
        self.0
            .iter()
            .any(|(placeholder, _)| text.contains(placeholder))
    }
}

/// The two files of structured attributes, by name in the build directory.
pub(in crate::derivation) fn attribute_files(
    attrs: &Map<String, Value>,
    outputs: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let (json, sh) = structured::files(attrs, outputs);
    vec![
        (structured::JSON_FILE.into(), json),
        (structured::SH_FILE.into(), sh),
    ]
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
    /// `outputs` maps every output name to its store base name.
    pub(super) fn new(
        drv: &Derivation,
        outputs: &BTreeMap<String, String>,
        placeholders: &Placeholders,
    ) -> Result<Self, BuildError> {
        let mut found = Self::default();
        if let Some(attrs) = &drv.structured_attrs {
            // The builder sees the attributes only through the two files.
            found.files = attribute_files(attrs, outputs);
            for (name, file) in [
                ("NIX_ATTRS_JSON_FILE", structured::JSON_FILE),
                ("NIX_ATTRS_SH_FILE", structured::SH_FILE),
            ] {
                found.env.insert(name.into(), format!("/build/{file}"));
                found.build_paths.insert(name.into());
            }
            return Ok(found);
        }
        let listed = drv.pass_as_file();
        // By name as written, with whether the value is a path set here.
        let mut written = BTreeMap::new();
        for (name, value) in &drv.env {
            let value = placeholders.resolve(value);
            if listed.contains(name.as_str()) {
                let hash = nix32(&Sha256::digest(name).into());
                let file = format!(".attr-{}", &hash["sha256:".len()..]);
                written.insert(format!("{name}Path"), (format!("/build/{file}"), true));
                found.files.push((file, value));
            } else {
                // `<name>Path` sorts after `<name>`, so a variable the
                // derivation sets itself replaces the path of a file.
                written.insert(name.clone(), (value, false));
            }
        }
        for (name, (value, is_file)) in written {
            let resolved = placeholders.resolve(&name);
            // An output name may hold `=`, which would end the variable's name.
            if resolved.contains('=') {
                return Err(Unsupported(format!(
                    "variable name {name:?} with an output path that holds \"=\""
                )));
            }
            if is_file {
                found.build_paths.insert(resolved.clone());
            }
            // Nix passes both variables, which a map cannot hold.
            if found.env.insert(resolved, value).is_some() {
                return Err(Unsupported(format!(
                    "variable {name:?} has the same name as another one"
                )));
            }
        }
        Ok(found)
    }
}
