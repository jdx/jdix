//! What the native dependency fetchers share: reading a derivation's
//! attributes and a lockfile, and writing files.

use super::{decode, downloadable, file_digest, set_mode};
use crate::BuildError;
use BuildError::Unsupported;
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::Sha512;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

/// Maximum lockfile size read from `src`.
const MAX_LOCK: u64 = 16 << 20;
/// Maximum number of opening brackets and braces in a lockfile, since an object or
/// array takes much more memory than its text. The densest lockfile of a large
/// project would have half of this in 16 MiB.
pub(super) const MAX_COLLECTIONS: usize = 1 << 18;
/// Maximum size of one package tarball.
pub(super) const MAX_TARBALL: u64 = 256 << 20;
/// Maximum aggregate size of all tarballs in one output.
pub(super) const MAX_TOTAL: u64 = 1 << 30;
/// Maximum number of distinct tarball URLs in one lockfile.
pub(super) const MAX_PACKAGES: usize = 10_000;

/// A derivation's attributes as its builder sees them: environment variables,
/// or structured attributes with a nested `env` of exported variables.
pub(super) struct Attributes<'a> {
    pub(super) env: &'a BTreeMap<String, String>,
    pub(super) structured: Option<&'a Map<String, Value>>,
}

impl Attributes<'_> {
    fn text(key: &str, value: Option<&Value>) -> Result<String, String> {
        Ok(match value {
            None | Some(Value::Null | Value::Bool(false)) => String::new(),
            Some(Value::Bool(true)) => "1".into(),
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().ok_or(()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|()| format!("{key} is not a list of strings"))?
                .join(" "),
            Some(Value::Object(fields)) if fields.is_empty() => String::new(),
            Some(Value::Object(_)) => return Err(format!("{key} is not a string")),
        })
    }

    /// The nested `env` of structured attributes, or nothing without one.
    fn nested(&self) -> Result<Option<&Map<String, Value>>, String> {
        match self.structured.and_then(|attrs| attrs.get("env")) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(env)) => Ok(Some(env)),
            Some(_) => Err("env is not an object".into()),
        }
    }

    /// The names of the variables a derivation exports.
    pub(super) fn exported_keys(&self) -> impl Iterator<Item = &str> {
        let nested = self.structured.map(|attrs| attrs.get("env"));
        let nested = nested.flatten().and_then(Value::as_object);
        let plain = self.structured.is_none().then_some(self.env);
        let plain = plain.into_iter().flat_map(BTreeMap::keys);
        plain
            .chain(nested.into_iter().flat_map(Map::keys))
            .map(String::as_str)
    }

    /// An exported variable, or nothing if it is unset.
    pub(super) fn exported(&self, key: &str) -> Result<String, String> {
        let Some(attrs) = self.structured else {
            return Ok(self.env.get(key).cloned().unwrap_or_default());
        };
        let value = self.nested()?.and_then(|env| env.get(key));
        // Bash does not export an array, whatever is assigned to it.
        if value.is_some() && matches!(attrs.get(key), Some(Value::Array(_) | Value::Object(_))) {
            return Err(format!("{key} is both a list and in env"));
        }
        Self::text(key, value)
    }

    /// A shell variable of the builder, exported or not. nixpkgs' setup script
    /// exports the nested `env` over structured attributes of the same name. For
    /// a list, which is a Bash array, that replaces only the first element.
    pub(super) fn get(&self, key: &str) -> Result<String, String> {
        let attribute = self.structured.and_then(|attrs| attrs.get(key));
        let Some(value) = self.nested()?.and_then(|env| env.get(key)) else {
            return match attribute {
                Some(value) => Self::text(key, Some(value)),
                None => self.exported(key),
            };
        };
        let first = Self::text(key, Some(value))?;
        match attribute {
            Some(Value::Array(items)) if items.len() > 1 => {
                let mut items = items.clone();
                items[0] = Value::String(first);
                Self::text(key, Some(&Value::Array(items)))
            }
            Some(Value::Object(fields)) if !fields.is_empty() => {
                Err(format!("{key} is both a set and in env"))
            }
            _ => Ok(first),
        }
    }

    pub(super) fn flag(&self, key: &str) -> Result<bool, String> {
        match self.get(key)?.as_str() {
            "" => Ok(false),
            "1" => Ok(true),
            _ => Err(format!("{key} is not a boolean")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Integrity {
    Sha1([u8; 20]),
    Sha512([u8; 64]),
}

impl Integrity {
    /// The strongest hash of a lockfile's `integrity`, a list separated by blank
    /// space. As in `prefetch-npm-deps`, only SHA-1 and SHA-512 are known.
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut best: Option<Self> = None;
        for word in text.split_ascii_whitespace() {
            let hash = match word.split_once('-') {
                Some(("sha1", digest)) => decode(digest).map(Self::Sha1),
                Some(("sha512", digest)) => decode(digest).map(Self::Sha512),
                _ => None,
            }
            .ok_or_else(|| format!("unsupported integrity {word:?}"))?;
            best = Some(match best {
                None => hash,
                Some(best) => best.stronger(hash)?,
            });
        }
        best.ok_or_else(|| "empty integrity".into())
    }

    fn algo(&self) -> &'static str {
        match self {
            Self::Sha1(_) => "sha1",
            Self::Sha512(_) => "sha512",
        }
    }

    pub(super) fn digest(&self) -> &[u8] {
        match self {
            Self::Sha1(digest) => digest,
            Self::Sha512(digest) => digest,
        }
    }

    /// The preferred one of two hashes of the same tarball. Two different ones
    /// from the same algorithm cannot both be right.
    pub(super) fn stronger(self, other: Self) -> Result<Self, String> {
        if self.algo() == other.algo() && self != other {
            return Err(format!("conflicting {} integrity values", self.algo()));
        }
        Ok(self.max(other))
    }

    pub(super) fn sri(&self) -> String {
        use base64::prelude::*;
        format!("{}-{}", self.algo(), BASE64_STANDARD.encode(self.digest()))
    }

    pub(super) fn matches(&self, file: &mut fs::File) -> io::Result<bool> {
        Ok(match self {
            Self::Sha1(digest) => file_digest::<Sha1>(file)?[..] == digest[..],
            Self::Sha512(digest) => file_digest::<Sha512>(file)?[..] == digest[..],
        })
    }
}

/// The first of `names` in the root of `src`, without following symlinks.
pub(super) fn read_lock(src: &Path, names: &[&str], drv: &str) -> Result<Vec<u8>, BuildError> {
    for name in names {
        if let Some(lock) = read_file(&src.join(name), name, drv)? {
            return Ok(lock);
        }
    }
    Err(BuildError::Fixed {
        drv: drv.to_owned(),
        reason: format!("src has no {}", names.join(" or ")),
    })
}

/// The regular file at `path`, or nothing if there is none or, like for the build
/// phases' `-f` test, a directory. Errors call it `name`.
pub(super) fn read_file(path: &Path, name: &str, drv: &str) -> Result<Option<Vec<u8>>, BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.is_dir() {
        return Ok(None);
    }
    if !meta.is_file() {
        return Err(failed(format!("{name} is not a regular file")));
    }
    let mut text = Vec::new();
    fs::File::open(path)?
        .take(MAX_LOCK + 1)
        .read_to_end(&mut text)?;
    if text.len() as u64 > MAX_LOCK {
        return Err(failed(format!("{name} exceeds 16 MiB")));
    }
    Ok(Some(text))
}

pub(super) fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    set_mode(path, 0o444)
}

/// Whether an HTTPS URL that may be downloaded is written exactly as a URL parser
/// would print it. The cache is keyed by that form.
pub(super) fn normal_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    // A last label that starts with a digit may be an IPv4 address, which has
    // several spellings.
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
        && !host.contains("xn--")
        && host
            .trim_end_matches('.')
            .rsplit('.')
            .next()
            .is_some_and(|label| label.starts_with(|c: char| c.is_ascii_lowercase()));
    let port_ok =
        port.is_none_or(|port| port != "443" && !port.starts_with('0') && !port.is_empty());
    let path_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%/".contains(&b))
        && !path.split('/').any(|part| {
            matches!(
                part.to_ascii_lowercase().replace("%2e", ".").as_str(),
                "." | ".."
            )
        });
    downloadable(url) && host_ok && port_ok && path_ok
}

/// Errors that name a derivation and the hook that nixpkgs runs there.
pub(super) struct Context<'a> {
    pub(super) drv: &'a str,
    pub(super) hook: &'static str,
}

impl Context<'_> {
    pub(super) fn failed(&self, reason: String) -> BuildError {
        BuildError::Fixed {
            drv: self.drv.to_owned(),
            reason,
        }
    }

    pub(super) fn unsupported(&self, reason: &str) -> BuildError {
        let Self { drv, hook } = self;
        Unsupported(format!("fixed-output derivation {drv}: {hook} {reason}"))
    }
}
