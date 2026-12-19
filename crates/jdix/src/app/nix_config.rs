//! A flake's `nixConfig`, applied only after an explicit trust decision.
//! The evaluator has already checked that every value is a literal.
use super::{Result, trust, warn};
use mise_pkg_flake::nix_config::Applied;
use mise_pkg_flake::source::Flake;
use std::collections::BTreeMap;

/// Only change an interactive prompt, so upstream applies them unasked.
const PROMPTS: [&str; 3] = ["bash-prompt", "bash-prompt-prefix", "bash-prompt-suffix"];

/// Bash expands parameters, commands and arithmetic in PS1 after a `$` or a
/// backquote, and it decodes prompt escapes first: octal escapes such as
/// `\044`, or the short `\44`, become `$`. So a prompt is inert only when
/// every backslash starts one of these display escapes, it has no other `$`
/// and no backquote, and `\$` comes only before the end or a space (so the
/// usual `\$ ` ending stays inert). Numeric escapes and `\D{format}` need
/// --accept-flake-config.
const DISPLAY_ESCAPES: &str = "uhHwWnrea[]\\tT@AdjlsvV!#";

fn inert_ps1(value: &str) -> bool {
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('$') => {
                    if !matches!(chars.peek(), None | Some(' ')) {
                        return false;
                    }
                }
                Some(' ') | None => return false,
                Some(escape) if DISPLAY_ESCAPES.contains(escape) => {}
                _ => return false,
            },
            '$' | '`' => return false,
            _ => {}
        }
    }
    true
}

/// Bash sees `bash-prompt-prefix`, `bash-prompt` and `bash-prompt-suffix`
/// joined in that order, so an escape can be split across them. Each of the
/// flake's values must be inert on its own, and so must the joined prompt.
/// A piece the flake leaves to the user (nix.conf's value, or the inherited
/// PS1 when no `bash-prompt` is set) joins as unknown text: it can end an
/// escape the flake starts, but the user's own prompt never makes the
/// flake's untrusted.
fn inert_prompts(flake: [Option<&str>; 3], conf: [bool; 3]) -> bool {
    const UNKNOWN: &str = "x";
    let mut composed = String::new();
    for (index, (own, from_conf)) in flake.into_iter().zip(conf).enumerate() {
        match own {
            Some(value) if !inert_ps1(value) => return false,
            Some(value) => composed += value,
            // Without `bash-prompt`, the prefix and suffix wrap the inherited PS1.
            None if from_conf || index == 1 => composed += UNKNOWN,
            None => {}
        }
    }
    inert_ps1(&composed)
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
/// `y` records that grant. A prompt setting that could run code needs
/// --accept-flake-config, for this run only.
pub struct Trust {
    pub accept: bool,
    pub refuse: bool,
    /// Whether nix.conf sets `bash-prompt-prefix`, `bash-prompt` and
    /// `bash-prompt-suffix`, which the flake's values join.
    pub conf_prompts: [bool; 3],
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
    let flake_prompt = |name: &str| settings.get(name).map(String::as_str);
    let prompts = inert_prompts(
        [
            flake_prompt("bash-prompt-prefix"),
            flake_prompt("bash-prompt"),
            flake_prompt("bash-prompt-suffix"),
        ],
        policy.conf_prompts,
    ) || (!policy.refuse && policy.accept);
    for (name, value) in settings {
        let is_cache = CACHES.contains(&name.as_str());
        if !PROMPTS.contains(&name.as_str()) && !is_cache {
            warn(&format!(
                "jdix ignores the flake configuration setting '{name}'"
            ));
            continue;
        }
        let allowed = if is_cache { caches } else { prompts };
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
        for inert in [
            "\\[\\e[1;32m\\][dev]\\$ \\[\\e[0m\\]",
            "\\[\\e[1m\\]\\u@\\h:\\w\\$ ",
            "plain> ",
            "ends with \\$",
            "\\\\ \\t \\T \\@ \\A \\d \\j \\l \\s \\v \\V \\! \\# \\H \\W \\n \\r \\a",
        ] {
            assert!(inert_ps1(inert), "{inert}");
        }
        for live in [
            "$(touch /tmp/x)> ",
            "`id`",
            "${PWD}",
            "\\\\$(id)",
            "\\`id`",
            "\\044(id)",
            "\\44(id)",
            "\\4",
            "\\140id\\140",
            "\\D{%H}",
            "trailing\\",
            "\\$(id)",
            "\\$x",
            "\\ ",
        ] {
            assert!(!inert_ps1(live), "{live}");
        }
    }

    #[test]
    fn prompts_are_judged_together() {
        let none = [false; 3];
        // `\4` then `4` decode to `$` only when joined.
        assert!(!inert_prompts([Some("x\\4"), Some("4(id)"), None], none));
        // `\$` may end a value, but not before the next value's `(`.
        assert!(!inert_prompts([Some("\\$"), Some("(id)"), None], none));
        // Nor before text the flake does not control.
        assert!(!inert_prompts([Some("\\$"), None, None], none));
        assert!(!inert_prompts(
            [Some("\\$"), None, None],
            [false, true, false]
        ));
        assert!(inert_prompts([Some("\\$ "), None, None], none));
        assert!(inert_prompts([Some("[dev] "), Some("\\w\\$ "), None], none));
        assert!(inert_prompts(
            [Some("[dev] "), None, Some(" ok")],
            [false, true, false]
        ));
        assert!(inert_prompts([None, Some("\\w\\$"), None], none));
    }
}
