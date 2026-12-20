//! The `trust --allow` and `trust --revoke` argument grammar.
use super::grant::{check_attribute, normalize_flake, sha256_pin};
use super::{Error, Grant, Result};
use std::str::FromStr;

const FORMS: &str = "expected project, hook, hook:<flake>#<attribute>=sha256:<hex>, \
     nix-config, nix-config=sha256:<digest>, go-proxy, go-proxy=sha256:<hex>, \
     go-proxy:module=<pattern> or env:<VAR>";

/// A parsed `trust --allow <grant>` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllowRequest {
    /// `project`, `hook:<flake>#<attribute>=sha256:<hex>`,
    /// `go-proxy=sha256:<hex>`, `go-proxy:module=<pattern>` or `env:<VAR>`.
    ///
    /// Before recording a pinned `hook` or `go-proxy=sha256:` grant, the CLI
    /// checks the pin against the current artifact ([super::sha256_hex] of
    /// the hook text or `go.sum`), so a typo or a stale pin is refused.
    Grant(Grant),
    /// `nix-config=sha256:<digest>`. The grant stores the URLs and keys, so
    /// the CLI builds it from the flake's current `nixConfig` with
    /// [super::NixConfig::grant_for_digest], which also checks the pin.
    NixConfig { digest: String },
    /// A bare `hook`, `nix-config` or `go-proxy`: the CLI shows the current
    /// artifact and pins it after `y`. Without a TTY the CLI refuses it.
    Bare(BareKind),
}

/// The grant kind of a bare `--allow` form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BareKind {
    Hook,
    NixConfig,
    GoProxy,
}

/// A parsed `trust --revoke <grant>` argument: which grants to remove.
/// Unknown kinds are never removed by a revoke; `--untrust` deletes them with
/// the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revoke {
    /// `hook`: every hook grant.
    AllHooks,
    /// `hook:<flake>#<attribute>`: that attribute's hook grant. With
    /// `=sha256:<hex>`, only when the pin is that one.
    Hook {
        flake: String,
        attribute: String,
        sha256: Option<String>,
    },
    /// `nix-config`: every `nix-config` grant.
    AllNixConfig,
    /// `nix-config=sha256:<digest>`: the grant with that digest.
    NixConfig { digest: String },
    /// `go-proxy`: every `go-proxy` grant.
    AllGoProxy,
    /// `project`, `go-proxy=sha256:<hex>`, `go-proxy:module=<pattern>` or
    /// `env:<VAR>`: the grant with that pin (`env` names compare ASCII
    /// case-insensitively). Revoking `project` leaves the other grants on
    /// file, where they apply to nothing until `project` is granted again.
    Grant(Grant),
}

enum Parsed {
    Project,
    BareHook,
    Hook {
        flake: String,
        attribute: String,
        sha256: Option<String>,
    },
    BareNixConfig,
    NixConfig(String),
    BareGoProxy,
    GoSum(String),
    GoModule(String),
    Env(String),
}

fn parse(arg: &str) -> Result<Parsed> {
    let bad = |why: String| Error::invalid(format!("invalid grant {arg:?}: {why}"));
    let pin = |hex: &str| sha256_pin(hex).map_err(|e| bad(e.to_string()));
    Ok(match arg {
        "project" => Parsed::Project,
        "hook" => Parsed::BareHook,
        "nix-config" => Parsed::BareNixConfig,
        "go-proxy" => Parsed::BareGoProxy,
        _ => {
            if let Some(rest) = arg.strip_prefix("hook:") {
                let (target, hex) = split_pin(rest);
                let sha256 = hex.map(pin).transpose()?;
                let Some((flake, attribute)) = target.split_once('#') else {
                    return Err(bad("expected hook:<flake>#<attribute>".into()));
                };
                let flake = normalize_flake(flake).map_err(|e| bad(e.to_string()))?;
                check_attribute(attribute).map_err(|e| bad(e.to_string()))?;
                Parsed::Hook {
                    flake,
                    attribute: attribute.to_owned(),
                    sha256,
                }
            } else if let Some(hex) = arg.strip_prefix("nix-config=sha256:") {
                Parsed::NixConfig(pin(hex)?)
            } else if let Some(hex) = arg.strip_prefix("go-proxy=sha256:") {
                Parsed::GoSum(pin(hex)?)
            } else if let Some(pattern) = arg.strip_prefix("go-proxy:module=") {
                Grant::go_proxy_module(pattern).map_err(|e| bad(e.to_string()))?;
                Parsed::GoModule(pattern.to_owned())
            } else if let Some(name) = arg.strip_prefix("env:") {
                Grant::env(name).map_err(|e| bad(e.to_string()))?;
                Parsed::Env(name.to_owned())
            } else {
                return Err(bad(FORMS.into()));
            }
        }
    })
}

/// Split `<flake>#<attribute>[=sha256:<hex>]` at the last `=sha256:` in the
/// attribute that is outside a quoted segment, so `devShells.x."a=sha256:b"`
/// keeps its quoted text. In quotes, `\` escapes the next character.
fn split_pin(rest: &str) -> (&str, Option<&str>) {
    const SEPARATOR: &str = "=sha256:";
    let bytes = rest.as_bytes();
    let mut i = rest.find('#').map_or(rest.len(), |hash| hash + 1);
    let mut quoted = false;
    let mut found = None;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'=' if !quoted && rest[i..].starts_with(SEPARATOR) => found = Some(i),
            _ => {}
        }
        i += 1;
    }
    match found {
        Some(at) => (&rest[..at], Some(&rest[at + SEPARATOR.len()..])),
        None => (rest, None),
    }
}

impl AllowRequest {
    pub fn parse(arg: &str) -> Result<Self> {
        Ok(match parse(arg)? {
            Parsed::Project => Self::Grant(Grant::Project),
            Parsed::BareHook => Self::Bare(BareKind::Hook),
            Parsed::BareNixConfig => Self::Bare(BareKind::NixConfig),
            Parsed::BareGoProxy => Self::Bare(BareKind::GoProxy),
            Parsed::Hook {
                flake,
                attribute,
                sha256: Some(sha256),
            } => Self::Grant(Grant::Hook {
                flake,
                attribute,
                sha256,
            }),
            Parsed::Hook { sha256: None, .. } => {
                return Err(Error::invalid(format!(
                    "invalid grant {arg:?}: a hook grant needs its pin, \
                     hook:<flake>#<attribute>=sha256:<hex>; a bare hook shows the current hook"
                )));
            }
            Parsed::NixConfig(digest) => Self::NixConfig { digest },
            Parsed::GoSum(go_sum_sha256) => Self::Grant(Grant::GoProxySum { go_sum_sha256 }),
            Parsed::GoModule(pattern) => Self::Grant(Grant::GoProxyModule { pattern }),
            Parsed::Env(name) => Self::Grant(Grant::Env { name }),
        })
    }
}

impl FromStr for AllowRequest {
    type Err = Error;

    fn from_str(arg: &str) -> Result<Self> {
        Self::parse(arg)
    }
}

impl Revoke {
    pub fn parse(arg: &str) -> Result<Self> {
        Ok(match parse(arg)? {
            Parsed::Project => Self::Grant(Grant::Project),
            Parsed::BareHook => Self::AllHooks,
            Parsed::BareNixConfig => Self::AllNixConfig,
            Parsed::BareGoProxy => Self::AllGoProxy,
            Parsed::Hook {
                flake,
                attribute,
                sha256,
            } => Self::Hook {
                flake,
                attribute,
                sha256,
            },
            Parsed::NixConfig(digest) => Self::NixConfig { digest },
            Parsed::GoSum(go_sum_sha256) => Self::Grant(Grant::GoProxySum { go_sum_sha256 }),
            Parsed::GoModule(pattern) => Self::Grant(Grant::GoProxyModule { pattern }),
            Parsed::Env(name) => Self::Grant(Grant::Env { name }),
        })
    }

    /// Whether this revoke removes `grant`.
    pub fn matches(&self, grant: &Grant) -> bool {
        match (self, grant) {
            (Self::AllHooks, Grant::Hook { .. }) => true,
            (
                Self::Hook {
                    flake,
                    attribute,
                    sha256,
                },
                Grant::Hook {
                    flake: f,
                    attribute: a,
                    sha256: s,
                },
            ) => flake == f && attribute == a && sha256.as_ref().is_none_or(|pin| pin == s),
            (Self::AllNixConfig, Grant::NixConfig(_)) => true,
            (Self::NixConfig { digest }, Grant::NixConfig(set)) => *digest == set.digest(),
            (Self::AllGoProxy, Grant::GoProxySum { .. } | Grant::GoProxyModule { .. }) => true,
            (Self::Grant(revoked), grant) => revoked.same_pin(grant),
            _ => false,
        }
    }
}

impl FromStr for Revoke {
    type Err = Error;

    fn from_str(arg: &str) -> Result<Self> {
        Self::parse(arg)
    }
}
