//! A flake's `nixConfig`, applied only after an explicit trust decision.
//! The evaluator has already checked that every value is a literal.
use super::{Result, trust, warn};
use jdix_flake::http::redact_url;
use jdix_flake::nix_config::Applied;
use jdix_flake::source::Flake;
use jdix_trust::NixConfig;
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
/// escape the flake starts, it can end in `$` or `\$` (as in `\w\$`), which
/// the flake text after it must not continue, and it can end in a backslash,
/// which would make the flake's leading digits a numeric escape. A user prompt that
/// leaves `$(` or a backquote open is already broken, and is not guarded.
fn inert_prompts(flake: [Option<&str>; 3], conf: [bool; 3]) -> bool {
    const UNKNOWN: &str = "x";
    let mut composed = String::new();
    let mut after_unknown = false;
    for (index, (own, from_conf)) in flake.into_iter().zip(conf).enumerate() {
        match own {
            Some(value) if !inert_ps1(value) => return false,
            Some("") => {}
            Some(value) => {
                if after_unknown && !continues_nothing(value) {
                    return false;
                }
                composed += value;
                after_unknown = false;
            }
            // Without `bash-prompt`, the prefix and suffix wrap the inherited PS1.
            None if from_conf || index == 1 => {
                composed += UNKNOWN;
                after_unknown = true;
            }
            None => {}
        }
    }
    inert_ps1(&composed)
}

/// Whether inert text can follow unknown text: after a `$` without forming
/// `$(`, `${` or `$[`, and after a backslash without forming a numeric
/// escape. Most display escapes insert text from the host (`\u`, `\h`,
/// `\W`, the time), which could start with one of those, so only escapes
/// with fixed output may come first.
fn continues_nothing(value: &str) -> bool {
    match value.strip_prefix('\\') {
        Some(escape) => escape.starts_with(['[', ']', 'e', 'a', 'n', 'r']),
        None => !value.starts_with(['(', '{', '[', '0', '1', '2', '3', '4', '5', '6', '7']),
    }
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
    /// Where [super::go_proxy] keeps what a build asked about.
    pub cache_dir: std::path::PathBuf,
    /// Whether [super::go_proxy] allowed a fetch, which may have been sent.
    pub go_allowed: std::cell::Cell<bool>,
    pub offline: bool,
}

impl jdix_flake::TrustPolicy for Trust {
    fn decide(
        &self,
        flake: &Flake,
        settings: &BTreeMap<String, String>,
    ) -> jdix_flake::Result<Applied> {
        decide(self, flake, settings).map_err(|err| jdix_flake::Error::msg(err.to_string()))
    }

    fn go_modules(
        &self,
        flake: &Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> jdix_flake::Result<bool> {
        let earlier = self.go_allowed.get();
        super::go_proxy::allowed(&self.cache_dir, flake, requests, earlier, self.offline)
            .inspect(|allowed| self.go_allowed.set(earlier || *allowed))
            .map_err(|err| jdix_flake::Error::msg(err.to_string()))
    }

    /// [super::go_proxy] checks them itself, as a grant overrules them.
    fn go_settings(&self) -> jdix_flake::Result<jdix_nix_build::GoSettings> {
        Ok(jdix_nix_build::GoSettings::default())
    }
}

fn untrusted(name: &str) {
    warn(&format!(
        "ignoring untrusted flake configuration setting '{name}'.\nPass '--accept-flake-config' to trust it"
    ));
}

fn decide(policy: &Trust, flake: &Flake, settings: &BTreeMap<String, String>) -> Result<Applied> {
    let mut applied = Applied::default();
    let mut only = None;
    let caches = if policy.refuse {
        false
    } else if policy.accept {
        true
    } else {
        match trust::flake_caches(settings) {
            Ok(Some(requested)) if !flake.is_remote() => {
                let dir = match &*flake.flake_dir {
                    "" => ".",
                    dir => dir,
                };
                let what = format!("flake '{}'", redact_url(&flake.url()));
                only = trust::caches_allowed(
                    &flake.root,
                    dir,
                    &flake.root.join(dir),
                    &what,
                    &requested,
                )?;
                only.is_some()
            }
            // Nothing to grant, a remote flake, or a value a grant cannot hold.
            Ok(_) | Err(_) => false,
        }
    };
    // Only what was allowed, which can be less than what the flake asks for.
    let words = |value: &str, allowed: Option<&[String]>| -> Vec<String> {
        let words = value.split_whitespace().map(str::to_owned);
        words
            .filter(|word| allowed.is_none_or(|allowed| allowed.contains(word)))
            .collect()
    };
    let urls = |value: &str| words(value, only.as_ref().map(NixConfig::substituters));
    let keys = |value: &str| words(value, only.as_ref().map(NixConfig::trusted_public_keys));
    let flake_prompt = |name: &str| settings.get(name).map(String::as_str);
    let prompts = inert_prompts(
        [
            flake_prompt("bash-prompt-prefix"),
            flake_prompt("bash-prompt"),
            flake_prompt("bash-prompt-suffix"),
        ],
        policy.conf_prompts,
    ) || (!policy.refuse && policy.accept);
    // With all of its caches left out, the flake does not replace the user's
    // caches, and so not their keys either.
    let none_left = settings
        .get("substituters")
        .is_some_and(|value| !value.trim().is_empty() && urls(value).is_empty());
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
            "substituters" if none_left => {}
            "trusted-public-keys" if none_left => {
                applied.extra_trusted_public_keys.extend(keys(value));
            }
            "substituters" => applied.substituters = Some(urls(value)),
            "extra-substituters" => applied.extra_substituters = urls(value),
            "trusted-public-keys" => applied.trusted_public_keys = Some(keys(value)),
            "extra-trusted-public-keys" => applied.extra_trusted_public_keys = keys(value),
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

    #[test]
    fn unknown_text_can_end_in_a_dollar() {
        let none = [false; 3];
        // The inherited PS1 may be `\w\$`, and `\$(id)` runs `id`.
        // It may also be `x\4`, and `\44(id)` decodes to `$(id)`.
        // Escapes that insert host text, such as a user or directory name,
        // could too.
        for suffix in [
            "(id)", "{x@P}", "[1]", "4(id)", "0", "\\W", "\\u", "\\h", "\\w", "\\t", "\\\\",
        ] {
            assert!(!inert_prompts([None, None, Some(suffix)], none), "{suffix}");
            assert!(
                !inert_prompts([None, Some(suffix), None], [true, false, false]),
                "{suffix}"
            );
        }
        // An empty value does not separate them.
        assert!(!inert_prompts(
            [None, Some(""), Some("(id)")],
            [true, false, false]
        ));
        assert!(inert_prompts([None, None, Some(" (dev)")], none));
        assert!(inert_prompts([None, None, Some("8 ok")], none));
        assert!(inert_prompts([None, None, Some("\\[\\e[32m\\]>")], none));
        assert!(inert_prompts([None, None, Some("\\n> ")], none));
        // Text the flake sets itself is known: `(` after it is fine.
        assert!(inert_prompts([None, Some("\\w> "), Some("(dev)")], none));
    }
}
