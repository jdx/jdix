//! A flake's `nixConfig`, applied only after an explicit trust decision.
//! The evaluator has already checked that every value is a literal.
use super::{Result, trust, warn};
use mise_pkg_flake::nix_config::Applied;
use mise_pkg_flake::source::Flake;
use std::collections::BTreeMap;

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

/// jdix's decision for a flake's `nixConfig`. Caches and keys: an explicit
/// refusal, then --accept-flake-config, then a `nix-config` grant in the
/// shared trust store that covers them, then a prompt on a terminal, whose
/// `always` records that grant. A prompt setting that could run code needs
/// --accept-flake-config or a terminal answer, for this run only.
pub struct Trust {
    pub accept: bool,
    pub refuse: bool,
}

impl mise_pkg_flake::TrustPolicy for Trust {
    fn decide(
        &self,
        flake: &Flake,
        settings: &BTreeMap<String, String>,
    ) -> mise_pkg_flake::Result<Applied> {
        decide(self, flake, settings).map_err(|err| mise_pkg_flake::Error::msg(err.to_string()))
    }
}

fn untrusted(name: &str) {
    warn(&format!(
        "ignoring untrusted flake configuration setting '{name}'.\nPass '--accept-flake-config' to trust it"
    ));
}

fn decide(policy: &Trust, flake: &Flake, settings: &BTreeMap<String, String>) -> Result<Applied> {
    let mut applied = Applied::default();
    let list =
        |value: &str| -> Vec<String> { value.split_whitespace().map(str::to_owned).collect() };
    let caches = if policy.refuse {
        false
    } else if policy.accept {
        true
    } else {
        match trust::flake_caches(settings) {
            Ok(Some(requested)) => {
                trust::caches_allowed(&flake.root, &format!("flake '{}'", flake.url()), &requested)?
            }
            // Nothing to grant, or a value a grant cannot hold.
            Ok(None) | Err(_) => false,
        }
    };
    for (name, value) in settings {
        let is_cache = CACHES.contains(&name.as_str());
        if !PROMPTS.contains(&name.as_str()) && !is_cache {
            warn(&format!(
                "jdix ignores the flake configuration setting '{name}'"
            ));
            continue;
        }
        let allowed = if is_cache {
            caches
        } else {
            inert_prompt(name, value)
                || (!policy.refuse
                    && (policy.accept
                        || trust::ask(
                            &format!("allow flake setting '{name}' = '{value}'?"),
                            false,
                        )? == trust::Answer::Once))
        };
        if !allowed {
            untrusted(name);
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
