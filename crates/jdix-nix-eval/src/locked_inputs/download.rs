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

// The scheme with the host, and the components of the path without their encoding.
// None for a path that Nix refuses.
fn address(url: &str) -> Option<(&str, Vec<Vec<u8>>)> {
    let start = url.find("://")? + 3;
    let (host, path) = url.split_at(start + url[start..].find('/')?);
    let path = &path[1..];
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/@!$&'()*+,;=%".contains(&b);
    if !path.bytes().all(plain) {
        return None;
    }
    let path = path.split('/').map(decoded).collect::<Option<_>>()?;
    Some((host, path))
}

/// Whether a component of `path`, decoded in `parts`, is an encoded `.` or `..`.
fn encodes_dots(path: &str, parts: &[Vec<u8>]) -> bool {
    let dots = |part: &[u8]| matches!(part, b"." | b"..");
    path.split('/')
        .zip(parts)
        .any(|(written, part)| dots(part) && !dots(written.as_bytes()))
}

/// A URL without its query, with its path in the encoding of Nix. An encoded `/`
/// stays encoded. A URL that Nix refuses stays as it is. So does one with an encoded
/// `.` or `..`, since decoding those could make a transport request another path.
fn canonical_address(url: &str) -> String {
    let Some((host, path)) = address(url) else {
        return url.into();
    };
    if encodes_dots(&url[host.len() + 1..], &path) {
        return url.into();
    }
    let path = path
        .iter()
        .map(|part| encoded(part).replace('/', "%2F").replace('?', "%3F"));
    format!("{host}/{}", path.collect::<Vec<_>>().join("/"))
}

/// Whether Nix reads a plain URL as a tarball by the name in its path. The declared
/// `flake` flag decides for any other path: a tarball for a flake, else a file. A
/// query or fragment is not part of the path. These are all the extensions Nix 2.36
/// knows, in lower case only. It decodes the path first, as in `.tar%2Egz`.
pub fn names_archive(url: &str) -> bool {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let url = &canonical_address(url);
    // A host such as `example.zip` is not part of the path either.
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => url,
    };
    [
        ".zip", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst",
    ]
    .iter()
    .any(|extension| path.ends_with(extension))
}

/// The text with a letter for each escape that Nix writes for harmless punctuation, to
/// check the rest of it. Any other escape stays: a server could read an encoded `%`,
/// `\\` or control character in its own way.
pub(super) fn without_punctuation(text: &str) -> String {
    b" !$&'()*+,;=[]"
        .iter()
        .fold(text.to_owned(), |text, byte| {
            text.replace(&format!("%{byte:02X}"), "x")
        })
}

/// A URL of a tarball or a file as Nix 2.36 locks and sends it: the path and the
/// query in the encoding of Nix, and the parameters in the order of their names, the
/// first of each name. None for an invalid escape in the query, and for two different
/// hashes or commits.
pub fn canonical_download_url(url: &str) -> Option<String> {
    let Some((base, query)) = url.split_once('?') else {
        return Some(canonical_address(url));
    };
    let base = canonical_address(base);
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
        [] => base,
        sent => format!("{base}?{}", sent.join("&")),
    })
}

/// Whether two URLs of a tarball or a file are the same one for Nix, which locks
/// some characters and the parameters in its own way (see [canonical_download_url]).
/// An encoded `/` separates no directories, so it is not the same as a plain one.
/// Neither is an encoded `.` or `..`, which stays as it is written.
pub fn same_download_url(a: &str, b: &str) -> bool {
    let parts = |url: &str| {
        let url = canonical_download_url(url)?;
        let (base, query) = url.split_once('?').unwrap_or((&url, ""));
        let (host, path) = address(base)?;
        if encodes_dots(&base[host.len() + 1..], &path) {
            return None;
        }
        Some((host.to_owned(), path, query.to_owned()))
    };
    a == b || parts(a).is_some_and(|a| Some(a) == parts(b))
}

/// Like [same_download_url], for a URL declared beside a `type`. It is requested as it
/// is written, and `&` in a path can mean something else than `%26` to a server.
pub fn same_typed_url(a: &str, b: &str) -> bool {
    let path = |url: &str| url.split('?').next().unwrap_or(url).contains('&');
    a == b || !path(a) && !path(b) && same_download_url(a, b)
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
    use super::{canonical_download_url, names_archive, same_download_url};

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
            ("a.org/x/%2E%2E/b", "a.org/x/../b"),
            ("a.org/x/%2e/b", "a.org/x/./b"),
            ("a.org/x/%2E/b", "a.org/x/%2e/b"),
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

    #[test]
    fn only_the_url_path_names_an_archive() {
        for name in [
            "x.zip",
            "x.tar",
            "x.tgz",
            "x.tar.gz",
            "x.tar.xz",
            "x.tar.bz2",
            "x.tar.zst",
        ] {
            for suffix in ["", "?dir=sub", "?a=b.json", "#part"] {
                let url = format!("https://example.org/{name}{suffix}");
                assert!(names_archive(&url), "{url}");
            }
        }
        for name in [
            "",
            "x",
            "x.json",
            "x.gz",
            "x.txz",
            "x.tbz2",
            "x.tar.lz4",
            "x.TAR.GZ",
            "tar.gz",
            "x.tar.gz/",
            "x.tar.gz/file",
        ] {
            for suffix in ["", "?dir=a.zip", "?a=b.tar.gz", "#part.tar.gz"] {
                let url = format!("https://example.org/{name}{suffix}");
                assert!(!names_archive(&url), "{url}");
            }
        }
        // Official Nix 2.36.1 locks these as `file` if they are not flakes.
        for url in [
            "http://example.zip",
            "https://example.zip",
            "http://example.zip?y=1",
            "http://example.zip/",
            "http://example.zip/x",
            "http://example.org/x?y=.zip",
            "http://example.org/x.TAR.GZ",
        ] {
            assert!(!names_archive(url), "{url}");
        }
        // Nix 2.36.0 decodes the path first.
        for path in ["x.tar%2Egz", "x%2etar%2Egz", "x.tar.g%7A", "a%2Fx.zi%70"] {
            assert!(
                names_archive(&format!("https://example.org/{path}")),
                "{path}"
            );
        }
        for path in ["x.tar.gz%2F", "x.tar%252Egz", "x%2Etxt", "x?a=.tar%2Egz"] {
            assert!(
                !names_archive(&format!("https://example.org/{path}")),
                "{path}"
            );
        }
        // And these as `tarball`. A `file` URL has an empty host.
        for url in [
            "http://example.org/x.tar.gz?y=1",
            "http://example.zip/x.tar.gz",
            "file:///x.zip",
        ] {
            assert!(names_archive(url), "{url}");
        }
    }

    // Each pair is what Nix 2.36.0 wrote into a lock.
    #[test]
    fn a_path_is_written_as_nix_locks_it() {
        for (declared, locked) in [
            ("data.tar%2Egz", "data.tar.gz"),
            ("data.tar%2egz", "data.tar.gz"),
            ("da%74a", "data"),
            ("a%7Eb", "a~b"),
            ("a%7eb", "a~b"),
            ("a%5Fb", "a_b"),
            ("a%40b", "a@b"),
            ("a%3Ab", "a:b"),
            ("a+b", "a%2Bb"),
            ("a%2bb", "a%2Bb"),
            ("a%2fb", "a%2Fb"),
            ("a%3fb", "a%3Fb"),
            ("a%20b", "a%20b"),
            ("a%25b", "a%25b"),
            ("a%23b", "a%23b"),
            ("a%2Cb", "a%2Cb"),
            ("a%28b", "a%28b"),
            ("a*b", "a%2Ab"),
            (
                "a!b$c&d'e(f)g,h;i=j",
                "a%21b%24c%26d%27e%28f%29g%2Ch%3Bi%3Dj",
            ),
            // Nix refuses these.
            ("a[b]", "a[b]"),
            ("a%zz", "a%zz"),
        ] {
            for query in ["", "?x=1"] {
                let url = format!("https://example.org/{declared}{query}");
                let locked = format!("https://example.org/{locked}{query}");
                assert_eq!(canonical_download_url(&url), Some(locked.clone()), "{url}");
                assert!(same_download_url(&url, &locked), "{url}");
            }
        }
        // Nix decodes these too, but a transport could then drop them.
        for path in ["x/%2E%2E/b", "x/%2e/b", "x/%2E./b"] {
            let url = format!("https://example.org/{path}");
            assert_eq!(canonical_download_url(&url), Some(url));
        }
        // The path is never decoded twice, and the host not at all.
        for (a, b) in [
            ("https://example.org/a%252Fb", "https://example.org/a%2Fb"),
            ("https://example.org/a%2Fb", "https://example.org/a/b"),
            ("https://example.org/a%3Fb", "https://example.org/a?b"),
            ("https://example.org/a%7Eb", "https://example.org/a%7eB"),
            ("https://ex%61mple.org/a", "https://example.org/a"),
            ("https://Example.org/a", "https://example.org/a"),
            ("https://example.org:443/a", "https://example.org/a"),
            ("http://example.org/a", "https://example.org/a"),
            ("https://example.org/a/", "https://example.org/a"),
            ("https://example.org//a", "https://example.org/a"),
        ] {
            assert!(!same_download_url(a, b), "{a} {b}");
            assert_ne!(
                canonical_download_url(a),
                canonical_download_url(b),
                "{a} {b}"
            );
        }
    }
}
