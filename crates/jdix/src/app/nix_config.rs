//! A flake's `nixConfig`, applied only after an explicit trust decision.
//! The evaluator has already checked that every value is a literal.
use super::{Result, warn};
use mise_pkg_flake::nix_config::Applied;
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

/// Only change an interactive prompt, so upstream applies them unasked.
const PROMPTS: [&str; 3] = ["bash-prompt", "bash-prompt-prefix", "bash-prompt-suffix"];

/// Bash expands parameters, commands and arithmetic in PS1 after a `$` or a
/// backquote, and it decodes prompt escapes first: `\044` becomes `$` and
/// `\140` a backquote. So a value is inert only when it has neither character
/// and every backslash starts an escape that yields fixed or quoted text.
/// Octal escapes and `\D{format}` need a trust decision.
const SAFE_ESCAPES: &str = "$\\[]aenrhHuwWsvVjltT@Ad!#";

fn inert_prompt(name: &str, value: &str) -> bool {
    if !PROMPTS.contains(&name) {
        return false;
    }
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escape) if SAFE_ESCAPES.contains(escape) => {}
                _ => return false,
            },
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

fn trusted(policy: &Trust, name: &str, value: &str) -> Result<bool> {
    if policy.refuse {
        return Ok(false);
    }
    if policy.accept {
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
/// jdix's decision: an explicit refusal, then --accept-flake-config, then a
/// remembered answer, then a prompt on a terminal.
pub struct Trust {
    pub accept: bool,
    pub refuse: bool,
}

impl mise_pkg_flake::TrustPolicy for Trust {
    fn decide(&self, settings: &BTreeMap<String, String>) -> mise_pkg_flake::Result<Applied> {
        decide(self, settings).map_err(|err| mise_pkg_flake::Error::msg(err.to_string()))
    }
}

fn decide(policy: &Trust, settings: &BTreeMap<String, String>) -> Result<Applied> {
    let mut applied = Applied::default();
    let list =
        |value: &str| -> Vec<String> { value.split_whitespace().map(str::to_owned).collect() };
    for (name, value) in settings {
        if !PROMPTS.contains(&name.as_str()) && !CACHES.contains(&name.as_str()) {
            warn(&format!(
                "jdix ignores the flake configuration setting '{name}'"
            ));
            continue;
        }
        if !inert_prompt(name, value) && !trusted(policy, name, value)? {
            warn(&format!(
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
        assert!(!inert_prompt("bash-prompt", "\\044(id)"));
        assert!(!inert_prompt("bash-prompt", "\\140id\\140"));
        assert!(!inert_prompt("bash-prompt", "\\D{%H}"));
        assert!(!inert_prompt("bash-prompt", "trailing\\"));
        assert!(inert_prompt("bash-prompt", "\\[\\e[1m\\]\\u@\\h:\\w\\$ "));
        assert!(!inert_prompt("extra-substituters", "https://x"));
    }
}
