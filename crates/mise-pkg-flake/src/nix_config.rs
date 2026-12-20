//! A flake's `nixConfig`: its literal settings, and what a caller's
//! [crate::TrustPolicy] chose to apply.
use crate::source::Flake;
use mise_pkg_nix_eval::{CompatibilityTarget, Expression, Printed};
use std::collections::BTreeMap;

/// Settings applied for this command.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    pub substituters: Option<Vec<String>>,
    pub extra_substituters: Vec<String>,
    pub trusted_public_keys: Option<Vec<String>>,
    pub extra_trusted_public_keys: Vec<String>,
    pub bash_prompt: Option<String>,
    pub bash_prompt_prefix: Option<String>,
    pub bash_prompt_suffix: Option<String>,
}

/// The root `nixConfig` of a flake, as setting text.
pub fn read(flake: &Flake) -> BTreeMap<String, String> {
    let path = if flake.flake_dir.is_empty() {
        "flake.nix".to_owned()
    } else {
        format!("{}/flake.nix", flake.flake_dir)
    };
    let Ok(source) = flake.snapshot.source() else {
        return BTreeMap::new();
    };
    let Some(text) = source
        .file(&path)
        .ok()
        .and_then(|bytes| std::str::from_utf8(bytes).ok().map(str::to_owned))
    else {
        return BTreeMap::new();
    };
    let mut expression = Expression::new(&text);
    expression.file = "flake.nix";
    expression.attribute = "nixConfig";
    let Ok(Printed::Attrs(settings)) = CompatibilityTarget::Nix2_36.evaluate_printed(&expression)
    else {
        return BTreeMap::new();
    };
    settings
        .into_iter()
        .filter_map(|(name, value)| {
            let text = match value {
                Printed::String(text) => text,
                Printed::Bool(b) => b.to_string(),
                Printed::Int(n) => n.to_string(),
                Printed::List(items) => items
                    .into_iter()
                    .filter_map(|item| match item {
                        Printed::String(text) => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => return None,
            };
            Some((name, text))
        })
        .collect()
}
