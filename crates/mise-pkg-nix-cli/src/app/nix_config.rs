//! A flake's `nixConfig`, applied only after an explicit trust decision.
//! The evaluator has already checked that every value is a literal.
use super::source::Flake;
use super::{Context, Result};
use mise_pkg_nix_eval::{CompatibilityTarget, Expression, Printed};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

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

/// Only change an interactive prompt, so upstream applies them unasked.
const PROMPTS: [&str; 3] = ["bash-prompt", "bash-prompt-prefix", "bash-prompt-suffix"];

/// Bash expands parameters, commands and arithmetic in PS1 only after a
/// `$` or a backquote. Without either, a prompt value runs nothing. The
/// prompt escapes `\$` and `\\` are allowed: bash quotes what they produce.
fn inert_prompt(name: &str, value: &str) -> bool {
    if !PROMPTS.contains(&name) {
        return false;
    }
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some('$' | '\\') = chars.clone().next() {
                    chars.next();
                }
            }
            '$' | '`' => return false,
            _ => {}
        }
    }
    true
}
const CACHES: [&str; 4] = [
    "substituters",
    "extra-substituters",
    "trusted-public-keys",
    "extra-trusted-public-keys",
];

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

fn trust_file() -> Result<PathBuf> {
    Ok(super::dirs::data()?.join("trusted-settings.json"))
}

type Trusted = BTreeMap<String, BTreeMap<String, bool>>;

fn load_trusted() -> Trusted {
    trust_file()
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store_trusted(name: &str, value: &str) -> Result<()> {
    let mut trusted = load_trusted();
    trusted
        .entry(name.to_owned())
        .or_default()
        .insert(value.to_owned(), true);
    let path = trust_file()?;
    let dir = path.parent().expect("file in a directory");
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut temp, &trusted)?;
    temp.write_all(b"\n")?;
    temp.persist(&path)
        .map_err(|e| super::Error::from(e.error))?;
    Ok(())
}

/// Ask on a terminal. `always` is remembered for this setting and value.
fn ask(name: &str, value: &str) -> Result<bool> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Ok(false);
    }
    eprint!("allow flake setting '{name}' = '{value}'? [y/N/always] ");
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    match answer.trim() {
        "y" | "Y" | "yes" => Ok(true),
        "always" => {
            store_trusted(name, value)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn trusted(ctx: &Context, name: &str, value: &str) -> Result<bool> {
    if ctx.config.refuse_flake_config {
        return Ok(false);
    }
    if ctx.config.accept_flake_config {
        return Ok(true);
    }
    if load_trusted()
        .get(name)
        .and_then(|values| values.get(value))
        .copied()
        .unwrap_or(false)
    {
        return Ok(true);
    }
    ask(name, value)
}

/// Decide each setting, warning about the ones not applied.
pub fn decide(ctx: &Context, settings: &BTreeMap<String, String>) -> Result<Applied> {
    let mut applied = Applied::default();
    let list =
        |value: &str| -> Vec<String> { value.split_whitespace().map(str::to_owned).collect() };
    for (name, value) in settings {
        if !PROMPTS.contains(&name.as_str()) && !CACHES.contains(&name.as_str()) {
            ctx.warn(&format!(
                "jdix ignores the flake configuration setting '{name}'"
            ));
            continue;
        }
        if !inert_prompt(name, value) && !trusted(ctx, name, value)? {
            ctx.warn(&format!(
                "ignoring untrusted flake configuration setting '{name}'.\nPass '--accept-flake-config' to trust it"
            ));
            continue;
        }
        match name.as_str() {
            "substituters" => applied.substituters = Some(list(value)),
            "extra-substituters" => applied.extra_substituters = list(value),
            "trusted-public-keys" => applied.trusted_public_keys = Some(list(value)),
            "extra-trusted-public-keys" => applied.extra_trusted_public_keys = list(value),
            "bash-prompt" => applied.bash_prompt = Some(value.clone()),
            "bash-prompt-prefix" => applied.bash_prompt_prefix = Some(value.clone()),
            "bash-prompt-suffix" => applied.bash_prompt_suffix = Some(value.clone()),
            _ => unreachable!("filtered above"),
        }
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_that_expand_need_trust() {
        assert!(inert_prompt(
            "bash-prompt",
            "\\[\\e[1;32m\\][dev]\\$ \\[\\e[0m\\]"
        ));
        assert!(!inert_prompt("bash-prompt", "$(touch /tmp/x)> "));
        assert!(!inert_prompt("bash-prompt-suffix", "`id`"));
        assert!(!inert_prompt("bash-prompt", "${PWD}"));
        assert!(!inert_prompt("bash-prompt", "\\\\$(id)"));
        assert!(!inert_prompt("bash-prompt", "\\`id`"));
        assert!(!inert_prompt("extra-substituters", "https://x"));
    }
}
