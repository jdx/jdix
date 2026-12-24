//! Grants, their pins and their canonical forms.
use super::{Error, Result, is_sha256_hex, sha256_hex};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt;

/// One approval, by kind and pin. `granted` and `via` are not part of a
/// grant: they are recorded beside it ([super::Entry]) and never matched.
///
/// Build grants with the constructors, or validate a hand-built one with
/// [Grant::validate]; [super::TrustStore::allow] validates before recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// Evaluation, realizing inputs, sandboxed setup capture, mise's tasks and
    /// `_.source`. Every other grant also needs this one.
    Project,
    /// Running one exact hook of one flake's attribute on the host.
    Hook {
        /// The flake's directory relative to the project root, normalized:
        /// `.` for the root, else `a/b` with no `.`, `..` or empty
        /// components.
        flake: String,
        /// The attribute, compared exactly.
        attribute: String,
        /// Lowercase hex SHA-256 of the hook text's UTF-8 bytes.
        sha256: String,
    },
    /// A flake's `nixConfig` substituters and keys.
    NixConfig(NixConfig),
    /// A Go proxy fetch whose `go.sum` has this lowercase hex SHA-256.
    GoProxySum { go_sum_sha256: String },
    /// A Go proxy fetch whose every module path matches this pattern.
    ///
    /// A pattern is a module path, matched exactly, or a module path prefix
    /// followed by `/*`, which matches any module path that continues the
    /// prefix with one or more further `/`-separated segments:
    /// `github.com/acme-public/*` matches `github.com/acme-public/x` and
    /// `github.com/acme-public/x/v2`, but neither `github.com/acme-public`
    /// nor `github.com/acme-publicity/x`. `*` may appear only as that whole
    /// last segment, and at least one literal segment must precede it.
    /// Segments are non-empty and hold no whitespace or control characters.
    /// Comparison is case-sensitive, like Go module paths.
    ///
    /// A module path with `@` and a version, `github.com/acme/x@v1.2.0`,
    /// matches only that version. No module path has an `@`, so a release that
    /// does not know this form finds no match.
    GoProxyModule { pattern: String },
    /// This project's flake layer setting the variable on data-only paths.
    /// Names are `[A-Za-z_][A-Za-z0-9_]*` and compare ASCII
    /// case-insensitively.
    Env { name: String },
}

impl Grant {
    /// A `hook` grant. `sha256` may be in either case and is stored
    /// lowercase.
    pub fn hook(flake: &str, attribute: &str, sha256: &str) -> Result<Self> {
        Self::Hook {
            flake: flake.to_owned(),
            attribute: attribute.to_owned(),
            sha256: sha256.to_owned(),
        }
        .validate()
    }

    /// A `go-proxy` grant for a `go.sum` digest.
    pub fn go_proxy_sum(go_sum_sha256: &str) -> Result<Self> {
        Self::GoProxySum {
            go_sum_sha256: go_sum_sha256.to_owned(),
        }
        .validate()
    }

    /// A `go-proxy` grant for a module pattern (see [Grant::GoProxyModule]).
    pub fn go_proxy_module(pattern: &str) -> Result<Self> {
        Self::GoProxyModule {
            pattern: pattern.to_owned(),
        }
        .validate()
    }

    /// An `env:<VAR>` grant.
    pub fn env(name: &str) -> Result<Self> {
        Self::Env {
            name: name.to_owned(),
        }
        .validate()
    }

    /// Check and normalize a grant: hex pins lowercased, the hook's flake
    /// directory normalized, and a `nix-config` grant non-empty.
    pub fn validate(self) -> Result<Self> {
        Ok(match self {
            Self::Project => Self::Project,
            Self::Hook {
                flake,
                attribute,
                sha256,
            } => {
                check_attribute(&attribute)?;
                Self::Hook {
                    flake: normalize_flake(&flake)?,
                    attribute,
                    sha256: sha256_pin(&sha256)?,
                }
            }
            Self::NixConfig(set) => {
                let set = NixConfig::new(set.substituters, set.trusted_public_keys)?;
                if set.substituters.is_empty() && set.trusted_public_keys.is_empty() {
                    return Err(Error::invalid(
                        "a nix-config grant needs at least one substituter or key",
                    ));
                }
                Self::NixConfig(set)
            }
            Self::GoProxySum { go_sum_sha256 } => Self::GoProxySum {
                go_sum_sha256: sha256_pin(&go_sum_sha256)?,
            },
            Self::GoProxyModule { pattern } => {
                check_module_pattern(&pattern)?;
                Self::GoProxyModule { pattern }
            }
            Self::Env { name } => {
                check_env_name(&name)?;
                Self::Env { name }
            }
        })
    }

    /// The kind as written in the file: `project`, `hook`, `nix-config`,
    /// `go-proxy` or `env`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Hook { .. } => "hook",
            Self::NixConfig(_) => "nix-config",
            Self::GoProxySum { .. } | Self::GoProxyModule { .. } => "go-proxy",
            Self::Env { .. } => "env",
        }
    }

    /// Whether `other` has the same kind and pin. `env` names compare ASCII
    /// case-insensitively, except for a Bash function's `BASH_FUNC_<name>`:
    /// functions differ by case.
    pub fn same_pin(&self, other: &Grant) -> bool {
        match (self, other) {
            (Self::Env { name: a }, Self::Env { name: b }) => same_env_name(a, b),
            _ => self == other,
        }
    }

    /// Whether `self`, once recorded, replaces `old`: an approval for a
    /// flake's attribute replaces that attribute's old hook pin, and a
    /// `nix-config` grant replaces the old set.
    pub(super) fn replaces(&self, old: &Grant) -> bool {
        match (self, old) {
            (
                Self::Hook {
                    flake, attribute, ..
                },
                Self::Hook {
                    flake: old_flake,
                    attribute: old_attribute,
                    ..
                },
            ) => flake == old_flake && attribute == old_attribute,
            (Self::NixConfig(_), Self::NixConfig(_)) => true,
            _ => false,
        }
    }

    /// The canonical JSON of the kind and pin: an object with its keys in
    /// byte order, no whitespace, strings escaped as serde_json escapes them,
    /// and `nix-config` lists sorted and deduplicated. The `env` name is
    /// written as recorded.
    pub fn canonical_json(&self) -> String {
        let s = |v: &str| Value::from(v).to_string();
        let list = |v: &[String]| {
            let items: Vec<String> = v.iter().map(|i| s(i)).collect();
            format!("[{}]", items.join(","))
        };
        match self {
            Self::Project => r#"{"kind":"project"}"#.to_owned(),
            Self::Hook {
                flake,
                attribute,
                sha256,
            } => format!(
                r#"{{"attribute":{},"flake":{},"kind":"hook","sha256":{}}}"#,
                s(attribute),
                s(flake),
                s(sha256)
            ),
            Self::NixConfig(set) => format!(
                r#"{{"kind":"nix-config","substituters":{},"trusted_public_keys":{}}}"#,
                list(&set.substituters),
                list(&set.trusted_public_keys)
            ),
            Self::GoProxySum { go_sum_sha256 } => format!(
                r#"{{"go_sum_sha256":{},"kind":"go-proxy"}}"#,
                s(go_sum_sha256)
            ),
            Self::GoProxyModule { pattern } => {
                format!(r#"{{"kind":"go-proxy","module":{}}}"#, s(pattern))
            }
            Self::Env { name } => format!(r#"{{"kind":"env","name":{}}}"#, s(name)),
        }
    }

    /// The grant's fields in the project file, without `granted` and `via`.
    pub(super) fn to_json(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("kind".into(), self.kind().into());
        let mut put = |k: &str, v: Value| {
            map.insert(k.into(), v);
        };
        match self {
            Self::Project => {}
            Self::Hook {
                flake,
                attribute,
                sha256,
            } => {
                put("flake", flake.as_str().into());
                put("attribute", attribute.as_str().into());
                put("sha256", sha256.as_str().into());
            }
            Self::NixConfig(set) => {
                put("substituters", set.substituters.clone().into());
                put(
                    "trusted_public_keys",
                    set.trusted_public_keys.clone().into(),
                );
            }
            Self::GoProxySum { go_sum_sha256 } => {
                put("go_sum_sha256", go_sum_sha256.as_str().into())
            }
            Self::GoProxyModule { pattern } => put("module", pattern.as_str().into()),
            Self::Env { name } => put("name", name.as_str().into()),
        }
        map
    }

    /// Read a grant from a project file entry. `Ok(None)` is an entry this
    /// version does not understand: an unknown kind, or a known kind with a
    /// field beyond its pins, which a later version may have added to narrow
    /// it. Reading that as the wider grant would allow more than was granted.
    /// A known kind with missing or invalid pins is an error.
    pub(super) fn from_json(kind: &str, map: &Map<String, Value>) -> Result<Option<Self>> {
        let pins: &[&str] = match kind {
            "project" => &[],
            "hook" => &["flake", "attribute", "sha256"],
            "nix-config" => &["substituters", "trusted_public_keys"],
            "go-proxy" => &["go_sum_sha256", "module"],
            "env" => &["name"],
            _ => return Ok(None),
        };
        if map.keys().any(|key| {
            !matches!(key.as_str(), "kind" | "granted" | "via") && !pins.contains(&key.as_str())
        }) {
            return Ok(None);
        }
        let text = |key: &str| -> Result<String> {
            match map.get(key) {
                Some(Value::String(v)) => Ok(v.clone()),
                Some(_) => Err(Error::invalid(format!(
                    "{kind} grant: {key} is not a string"
                ))),
                None => Err(Error::invalid(format!("{kind} grant: missing {key}"))),
            }
        };
        let list = |key: &str| -> Result<Vec<String>> {
            let items = match map.get(key) {
                Some(Value::Array(items)) => items,
                Some(_) => {
                    return Err(Error::invalid(format!("{kind} grant: {key} is not a list")));
                }
                None => return Err(Error::invalid(format!("{kind} grant: missing {key}"))),
            };
            items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_owned).ok_or_else(|| {
                        Error::invalid(format!("{kind} grant: {key} holds a non-string"))
                    })
                })
                .collect()
        };
        let grant = match kind {
            "project" => Self::Project,
            "hook" => Self::Hook {
                flake: text("flake")?,
                attribute: text("attribute")?,
                sha256: text("sha256")?,
            },
            "nix-config" => Self::NixConfig(NixConfig {
                substituters: list("substituters")?,
                trusted_public_keys: list("trusted_public_keys")?,
            }),
            "go-proxy" => match (
                map.contains_key("go_sum_sha256"),
                map.contains_key("module"),
            ) {
                (true, false) => Self::GoProxySum {
                    go_sum_sha256: text("go_sum_sha256")?,
                },
                (false, true) => Self::GoProxyModule {
                    pattern: text("module")?,
                },
                _ => {
                    return Err(Error::invalid(
                        "go-proxy grant: needs exactly one of go_sum_sha256 and module",
                    ));
                }
            },
            "env" => Self::Env {
                name: text("name")?,
            },
            _ => return Ok(None),
        };
        let normalized = grant.clone().validate()?;
        // A file holds pins in their normalized form; anything else was not
        // written by this store.
        if normalized != grant {
            return Err(Error::invalid(format!(
                "{kind} grant is not in normalized form"
            )));
        }
        Ok(Some(grant))
    }
}

/// The `trust --allow` argument that records this grant: `project`,
/// `hook:<flake>#<attribute>=sha256:<hex>`, `nix-config=sha256:<digest>`,
/// `go-proxy=sha256:<hex>`, `go-proxy:module=<pattern>` or `env:<VAR>`.
impl fmt::Display for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Project => f.write_str("project"),
            Self::Hook {
                flake,
                attribute,
                sha256,
            } => write!(f, "hook:{flake}#{attribute}=sha256:{sha256}"),
            Self::NixConfig(set) => write!(f, "nix-config=sha256:{}", set.digest()),
            Self::GoProxySum { go_sum_sha256 } => write!(f, "go-proxy=sha256:{go_sum_sha256}"),
            Self::GoProxyModule { pattern } => write!(f, "go-proxy:module={pattern}"),
            Self::Env { name } => write!(f, "env:{name}"),
        }
    }
}

/// A set of substituter URLs and trusted public keys, sorted by bytes and
/// deduplicated. Used both for a `nix-config` grant's pin and for what a
/// flake's `nixConfig` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixConfig {
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
}

impl NixConfig {
    /// Each URL and key must be non-empty and hold no whitespace or control
    /// characters (`nixConfig` lists are whitespace-separated, so none can).
    pub fn new<S, K>(substituters: S, trusted_public_keys: K) -> Result<Self>
    where
        S: IntoIterator,
        S::Item: Into<String>,
        K: IntoIterator,
        K::Item: Into<String>,
    {
        let collect = |what: &str, items: Vec<String>| -> Result<Vec<String>> {
            for item in &items {
                if item.is_empty() || item.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err(Error::invalid(format!("invalid {what} {item:?}")));
                }
            }
            Ok(items
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect())
        };
        Ok(Self {
            substituters: collect(
                "substituter",
                substituters.into_iter().map(Into::into).collect(),
            )?,
            trusted_public_keys: collect(
                "trusted public key",
                trusted_public_keys.into_iter().map(Into::into).collect(),
            )?,
        })
    }

    pub fn substituters(&self) -> &[String] {
        &self.substituters
    }

    pub fn trusted_public_keys(&self) -> &[String] {
        &self.trusted_public_keys
    }

    /// The canonical digest that `nix-config=sha256:<digest>` pins: the
    /// lowercase hex SHA-256 of these bytes, in this order:
    ///
    /// - for each substituter, sorted by bytes and deduplicated, the ASCII
    ///   text `substituter`, one space (0x20), the URL's UTF-8 bytes and one
    ///   newline (0x0a);
    /// - then for each trusted public key, sorted and deduplicated the same
    ///   way, `trusted-public-key`, one space, the key's UTF-8 bytes and one
    ///   newline.
    ///
    /// Nothing else: no header and no trailing separator. Since no URL or key
    /// holds whitespace, the encoding is unambiguous, and it can be
    /// reproduced with `printf 'substituter %s\n' … | sha256sum`.
    pub fn digest(&self) -> String {
        let mut bytes = Vec::new();
        for url in &self.substituters {
            bytes.extend_from_slice(b"substituter ");
            bytes.extend_from_slice(url.as_bytes());
            bytes.push(b'\n');
        }
        for key in &self.trusted_public_keys {
            bytes.extend_from_slice(b"trusted-public-key ");
            bytes.extend_from_slice(key.as_bytes());
            bytes.push(b'\n');
        }
        sha256_hex(&bytes)
    }

    /// Check a `nix-config=sha256:<digest>` pin against this, the current
    /// set, and return the grant to record.
    pub fn grant_for_digest(&self, digest: &str) -> Result<Grant> {
        let actual = self.digest();
        let expected = sha256_pin(digest)?;
        if expected != actual {
            return Err(Error::PinMismatch { expected, actual });
        }
        Grant::NixConfig(self.clone()).validate()
    }

    /// Whether every substituter and key in `requested` is in `self`.
    pub fn covers(&self, requested: &NixConfig) -> bool {
        let has = |set: &[String], item: &String| set.binary_search(item).is_ok();
        requested
            .substituters
            .iter()
            .all(|s| has(&self.substituters, s))
            && requested
                .trusted_public_keys
                .iter()
                .all(|k| has(&self.trusted_public_keys, k))
    }
}

/// The digest a cache records for the grants it was built under: the
/// lowercase hex SHA-256 of `[` + the [Grant::canonical_json] of each grant,
/// sorted by bytes, deduplicated and joined by `,` + `]`. Order and
/// repetition in `grants` do not matter. Pass every grant the cached work
/// relied on, the `project` grant included.
pub fn grants_digest<'a>(grants: impl IntoIterator<Item = &'a Grant>) -> String {
    let items: BTreeSet<String> = grants.into_iter().map(Grant::canonical_json).collect();
    let items: Vec<String> = items.into_iter().collect();
    sha256_hex(format!("[{}]", items.join(",")).as_bytes())
}

/// Whether a module path matches a pattern (see [Grant::GoProxyModule]).
/// A wildcard matches only further segments that are all non-empty.
/// `module` can have a version, `path@version`, which a pattern without one
/// ignores.
pub(super) fn module_matches(pattern: &str, module: &str) -> bool {
    if pattern.contains('@') {
        return pattern == module;
    }
    let module = module.split_once('@').map_or(module, |(path, _)| path);
    match pattern.strip_suffix("/*") {
        Some(prefix) => module
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| rest.split('/').all(|segment| !segment.is_empty())),
        None => pattern == module,
    }
}

/// A lowercase 64-digit hex SHA-256 from a pin in either case.
pub(super) fn sha256_pin(pin: &str) -> Result<String> {
    let pin = pin.to_ascii_lowercase();
    if !is_sha256_hex(&pin) {
        return Err(Error::invalid(format!(
            "expected a SHA-256 of 64 hex digits, got {pin:?}"
        )));
    }
    Ok(pin)
}

/// Normalize a flake directory relative to the project root: `.` for the
/// root, else `a/b`. Absolute paths, `..`, empty components and `#` are
/// refused.
pub(super) fn normalize_flake(flake: &str) -> Result<String> {
    let bad = |why: &str| Error::invalid(format!("invalid flake directory {flake:?}: {why}"));
    if flake.is_empty() {
        return Err(bad("empty"));
    }
    if flake.starts_with('/') {
        return Err(bad("must be relative to the project root"));
    }
    if flake.contains('#') || flake.chars().any(char::is_control) {
        return Err(bad("holds '#' or a control character"));
    }
    let trimmed = flake.trim_end_matches('/');
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "." => {}
            "" => return Err(bad("empty path component")),
            ".." => return Err(bad("'..' leaves the project root")),
            part => parts.push(part),
        }
    }
    Ok(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

pub(super) fn check_attribute(attribute: &str) -> Result<()> {
    if attribute.is_empty() || attribute.chars().any(char::is_control) {
        return Err(Error::invalid(format!(
            "invalid hook attribute {attribute:?}"
        )));
    }
    Ok(())
}

pub(super) fn same_env_name(a: &str, b: &str) -> bool {
    let function = |name: &str| name.starts_with("BASH_FUNC_");
    if function(a) && function(b) {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

pub(super) fn check_env_name(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    let ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !ok {
        return Err(Error::invalid(format!(
            "invalid environment variable name {name:?}"
        )));
    }
    Ok(())
}

pub(super) fn check_module_pattern(pattern: &str) -> Result<()> {
    let bad = |why: &str| Error::invalid(format!("invalid module pattern {pattern:?}: {why}"));
    if pattern.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("holds whitespace or a control character"));
    }
    let segments: Vec<&str> = pattern.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return Err(bad("empty path segment"));
    }
    let Some((last, init)) = segments.split_last() else {
        return Err(bad("empty"));
    };
    if init.iter().any(|s| s.contains('*')) || (last.contains('*') && *last != "*") {
        return Err(bad("'*' may only be the whole last segment"));
    }
    if *last == "*" && init.is_empty() {
        return Err(bad("'*' needs a module path prefix"));
    }
    Ok(())
}
