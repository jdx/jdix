//! The parameters of a tarball or file input. As in Nix, a flake can pin the
//! input or name a directory in its URL. The lock has these as attributes, and
//! the URL there keeps only what the server gets.
use super::file::percent_decoded;
use super::{Error, Source, wire};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The attributes that a declaration can have beside its URL.
pub(super) const PINS: [&str; 5] = ["narHash", "rev", "revCount", "lastModified", "dir"];

/// Those that Nix reads and does not record.
const DROPPED: [&str; 3] = ["name", "unpack", "url"];

/// A parameter as it is written, and its decoded name and value.
type Parameter<'a> = (&'a str, Vec<u8>, Vec<u8>);

/// The parameters of a query in the order that they are written. Nix reads none
/// without a `=`. None for an invalid escape. Nix also refuses some characters. Here
/// they count as if they were encoded, as when jdix locks such a URL.
fn parameters(query: &str) -> Option<Vec<Parameter<'_>>> {
    let mut out = Vec::new();
    for part in query.split('&') {
        match part.split_once('=') {
            Some((name, value)) => out.push((part, decoded(name)?, decoded(value)?)),
            None => drop(decoded(part)?),
        }
    }
    Some(out)
}

/// Text without its percent-encoding. None for an invalid escape.
pub(super) fn decoded(text: &str) -> Option<Vec<u8>> {
    let mut bytes = text.bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        out.push(if byte == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            byte
        });
    }
    Some(out)
}

fn encoded(text: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text {
        if byte.is_ascii_alphanumeric() || b"-._~:/?@".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A URL of a tarball or a file with its query as Nix 2.36 locks and sends it: the
/// parameters in the order of their names, the first of each name, and in the
/// encoding of Nix. The rest of the URL stays as it is. None for an invalid escape,
/// and for two different hashes or commits.
pub fn canonical_download_url(url: &str) -> Option<String> {
    let Some((base, query)) = url.split_once('?') else {
        return Some(url.into());
    };
    let mut sent = BTreeMap::new();
    for (_, name, value) in parameters(query)? {
        let pin = matches!(name.as_slice(), b"narHash" | b"rev");
        let first = sent.entry(name).or_insert_with(|| value.clone());
        if pin && *first != value {
            return None;
        }
    }
    let sent: Vec<_> = sent
        .iter()
        .map(|(name, value)| format!("{}={}", encoded(name), encoded(value)))
        .collect();
    Some(match sent.as_slice() {
        [] => base.to_owned(),
        sent => format!("{base}?{}", sent.join("&")),
    })
}

/// Whether two URLs of a tarball or a file are the same one for Nix, which locks
/// some characters and the parameters in its own way (see [canonical_download_url]).
/// An encoded `/` separates no directories, so it is not the same as a plain one.
pub fn same_download_url(a: &str, b: &str) -> bool {
    let parts = |url: &str| {
        let url = canonical_download_url(url)?;
        let (address, query) = url.split_once('?').unwrap_or((&url, ""));
        let (scheme, rest) = address.split_once("://")?;
        let (host, path) = rest.split_once('/')?;
        // Nix refuses the other characters.
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/[]@!$'()*+,;=%".contains(&b);
        let path = Some(path).filter(|path| path.bytes().all(plain))?;
        let path: Vec<_> = path.split('/').map(decoded).collect::<Option<_>>()?;
        Some((scheme.to_owned(), host.to_owned(), path, query.to_owned()))
    };
    a == b || parts(a).is_some_and(|a| Some(a) == parts(b))
}

/// A declared URL without a `type`, as the lock has it: the URL that is sent and
/// the attributes. None if no such URL can be locked. Parameters that cannot be
/// attributes stay in the URL, where no supported source has them. An empty `dir`
/// is still there, which Nix does not record.
pub(super) fn recorded(url: &str) -> Option<(String, wire::Attrs)> {
    let mut attrs = wire::Attrs::new();
    let Some((base, query)) = url.split_once('?') else {
        return Some((url.into(), attrs));
    };
    // Of two different pins, neither may be dropped.
    canonical_download_url(url)?;
    let mut sent = Vec::new();
    let mut seen = BTreeSet::new();
    for (part, name, value) in parameters(query)? {
        if !seen.insert(name.clone()) {
            continue;
        }
        let (Ok(name), Ok(text)) = (String::from_utf8(name), String::from_utf8(value)) else {
            sent.push(part);
            continue;
        };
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
        attrs.insert(name, value);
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

/// Leave an empty directory out, as Nix does.
pub(super) fn drop_empty_dir(attrs: &mut wire::Attrs) {
    if attrs.get("dir").and_then(Value::as_str) == Some("") {
        attrs.remove("dir");
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical_download_url, same_download_url};

    const URL: &str = "https://example.org/a.tar.gz";

    // Each pair is what Nix 2.36.0 wrote into a lock.
    #[test]
    fn a_query_is_written_as_nix_locks_it() {
        for (declared, locked) in [
            ("ref_type=heads&path=x", "?path=x&ref_type=heads"),
            ("sha=refs%2Fheads%2Fmain", "?sha=refs/heads/main"),
            ("a=2&a=1", "?a=2"),
            ("%61=1&a=2", "?a=1"),
            ("a=%2fx", "?a=/x"),
            ("a=1&foo", "?a=1"),
            ("foo", ""),
            ("a=", "?a="),
            ("=1&=2", "?=1"),
            ("a=1=2", "?a=1%3D2"),
            ("a=1&&b=2&", "?a=1&b=2"),
            ("a=1;b=2", "?a=1%3Bb%3D2"),
            ("a=1+2", "?a=1%2B2"),
            ("a=%2b", "?a=%2B"),
            ("B=1&a=1&A=2", "?A=2&B=1&a=1"),
            ("a-b=1&aa=1&a.b=1&a_b=1", "?a-b=1&a.b=1&a_b=1&aa=1"),
            ("a=1&%26=2", "?%26=2&a=1"),
            ("a=%26b=2", "?a=%26b%3D2"),
            ("a=%2561", "?a=%2561"),
            ("a=%C3%A9%ff", "?a=%C3%A9%FF"),
            ("a=x!'()*,[]?y", "?a=x%21%27%28%29%2A%2C%5B%5D?y"),
        ] {
            let declared = format!("{URL}?{declared}");
            let locked = format!("{URL}{locked}");
            assert_eq!(canonical_download_url(&declared), Some(locked.clone()));
            assert_eq!(canonical_download_url(&locked), Some(locked.clone()));
            assert!(same_download_url(&declared, &locked), "{declared}");
            assert!(same_download_url(&locked, &declared), "{declared}");
        }
        assert_eq!(canonical_download_url(URL).as_deref(), Some(URL));
        // Nix refuses these characters, so any reading is as good.
        assert!(same_download_url(
            &format!("{URL}?a=x|y"),
            &format!("{URL}?a=x%7Cy")
        ));
        // Nix refuses these.
        for query in ["a=%zz", "a=%2", "a=%", "a=%+1", "foo%"] {
            let url = format!("{URL}?{query}");
            assert_eq!(canonical_download_url(&url), None, "{url}");
        }
    }

    #[test]
    fn different_urls_are_not_the_same_one() {
        let same =
            |a: &str, b: &str| same_download_url(&format!("https://{a}"), &format!("https://{b}"));
        for (a, b) in [
            ("a.org/x?a=1", "a.org/x?a=2"),
            ("a.org/x?a=1", "a.org/x"),
            ("a.org/x?a=1&a=2", "a.org/x?a=2&a=1"),
            ("a.org/x?a=1&b=2", "a.org/x?a=1%26b=2"),
            ("a.org/x?a=1&b=2", "a.org/x?a=1%26b%3D2"),
            ("a.org/x?a=%2561", "a.org/x?a=%61"),
            ("a.org/x?a=1+2", "a.org/x?a=1%202"),
            ("a.org/x?A=1", "a.org/x?a=1"),
            ("a.org/x?a=", "a.org/x"),
            ("a.org/x?narHash=1&narHash=2", "a.org/x?narHash=1"),
            ("a.org/x?rev=1&rev=2", "a.org/x?rev=1"),
            ("a.org/x/y", "a.org/x%2Fy"),
            ("a.org/x%3Fa=1", "a.org/x?a=1"),
            ("a.org/x", "b.org/x"),
            ("a.org/X", "a.org/x"),
            ("a.org/x^", "a.org/x%5E"),
        ] {
            assert!(!same(a, b), "{a} {b}");
            assert!(!same(b, a), "{a} {b}");
        }
        assert!(!same_download_url("http://a.org/x", "https://a.org/x"));
        for (a, b) in [
            ("a.org/x+1.tar.gz?a=1", "a.org/x%2B1.tar.gz?a=1"),
            ("a.org/x%2fy", "a.org/x%2Fy"),
            ("a.org/x?narHash=1&narHash=1", "a.org/x?narHash=1"),
        ] {
            assert!(same(a, b), "{a} {b}");
        }
    }
}
