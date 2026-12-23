//! The parameters of a tarball or file input. As in Nix, a flake can pin the
//! input or name a directory in its URL. The lock has these as attributes, and
//! the URL there keeps only what the server gets.
use super::file::percent_decoded;
use super::{Error, Source, wire};
use serde_json::Value;

/// The attributes that a declaration can have beside its URL.
pub(super) const PINS: [&str; 5] = ["narHash", "rev", "revCount", "lastModified", "dir"];

/// Those that Nix reads and does not record.
const DROPPED: [&str; 3] = ["name", "unpack", "url"];

/// A declared URL without a `type`, as the lock has it: the URL that is sent and
/// the attributes. None if no such URL can be locked. Parameters that cannot be
/// attributes stay in the URL, where no supported source has them.
pub(super) fn recorded(url: &str) -> Option<(String, wire::Attrs)> {
    let mut attrs = wire::Attrs::new();
    let Some((base, query)) = url.split_once('?') else {
        return Some((url.into(), attrs));
    };
    let mut sent = Vec::new();
    for part in query.split('&').filter(|part| !part.is_empty()) {
        let (name, value) = part.split_once('=')?;
        let name = percent_decoded(name)?;
        let text = percent_decoded(value)?;
        let value: Value = match name.as_str() {
            "rev" if !super::source::commit(&text) => {
                sent.push(part);
                continue;
            }
            "narHash" | "dir" | "rev" => text.into(),
            "revCount" | "lastModified" => {
                if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                match text.parse::<i64>() {
                    Ok(number) => number.into(),
                    Err(_) => {
                        sent.push(part);
                        continue;
                    }
                }
            }
            name if DROPPED.contains(&name) => continue,
            _ => {
                sent.push(part);
                continue;
            }
        };
        if attrs.insert(name, value).is_some() {
            return None;
        }
    }
    if attrs.get("dir").and_then(Value::as_str) == Some("") {
        attrs.remove("dir");
    }
    let url = match sent.as_slice() {
        [] => base.to_owned(),
        parts => format!("{base}?{}", parts.join("&")),
    };
    Some((url, attrs))
}

/// A URL without the hash in its query, and that hash.
pub(super) fn without_hash(url: &str) -> Option<(String, String)> {
    let (base, query) = url.split_once('?')?;
    let mut hashes = Vec::new();
    let mut sent = Vec::new();
    for part in query.split('&').filter(|part| !part.is_empty()) {
        let (name, value) = part.split_once('=')?;
        if percent_decoded(name)? == "narHash" {
            hashes.push(percent_decoded(value)?);
        } else {
            sent.push(part);
        }
    }
    let [hash] = hashes.as_slice() else {
        return None;
    };
    let url = match sent.as_slice() {
        [] => base.to_owned(),
        parts => format!("{base}?{}", parts.join("&")),
    };
    Some((url, hash.clone()))
}

/// Whether the lock records exactly these attributes beside `type` and `url`.
/// A hash is recorded as it was declared, so compare its digest.
pub(super) fn attributes_match(declared: &wire::Attrs, original: &wire::Attrs) -> bool {
    original.len() == 2 + declared.len()
        && declared.iter().all(|(key, value)| {
            original.get(key).is_some_and(|recorded| {
                recorded == value
                    || key == "narHash"
                        && recorded
                            .as_str()
                            .zip(value.as_str())
                            .is_some_and(|(a, b)| same_hash(a, b))
            })
        })
}

/// Check the attributes of a declared tarball against the source that the lock
/// has for it. Each one is a pin, so another value is an invalid lock.
pub(super) fn check_attributes(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<(), Error> {
    let known = |key: &str| matches!(key, "type" | "url") || PINS.contains(&key);
    if original.keys().any(|key| !known(key)) {
        return Err(Error::UnsupportedSource(id.into()));
    }
    let agrees = PINS.iter().all(|key| {
        let Some(value) = original.get(*key) else {
            // A lock cannot add a directory that nobody declared.
            return *key != "dir" || source.dir.is_none();
        };
        match *key {
            "narHash" => value
                .as_str()
                .is_some_and(|hash| same_hash(hash, &source.nar_hash)),
            "rev" => value.as_str().is_some_and(|rev| rev == source.rev),
            "revCount" => value.is_u64() && value.as_u64() == source.rev_count,
            "lastModified" => value.is_u64() && value.as_u64() == source.last_modified,
            _ => value.is_string() && value.as_str() == source.dir.as_deref(),
        }
    });
    if agrees {
        Ok(())
    } else {
        Err(Error::InvalidSource(id.into()))
    }
}

/// Whether two hashes have the same digest. One without a digest equals none.
#[cfg(feature = "verified-sources")]
pub(super) fn same_hash(a: &str, b: &str) -> bool {
    use jdix_store::source::canonical_nar_hash;
    canonical_nar_hash(a).is_some_and(|a| canonical_nar_hash(b) == Some(a))
}

// Nothing decodes a hash without that feature, so accept only the usual text.
#[cfg(not(feature = "verified-sources"))]
pub(super) fn same_hash(a: &str, b: &str) -> bool {
    a == b
}

/// Whether a query has only parameters for the server and the hash that the lock
/// has. Beside a `type`, Nix leaves even a hash in the URL and does not check it.
/// Names are unique.
pub(super) fn sent_query(query: &str, hash: &str) -> bool {
    let mut seen = Vec::new();
    query.split('&').all(|option| {
        let Some((name, value)) = option.split_once('=') else {
            return false;
        };
        let new = !seen.contains(&name);
        seen.push(name);
        new && if name == "narHash" {
            percent_decoded(value).is_some_and(|value| same_hash(&value, hash))
        } else {
            super::file::valid_option(name, value)
        }
    })
}
