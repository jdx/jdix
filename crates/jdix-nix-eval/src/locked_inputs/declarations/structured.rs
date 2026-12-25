//! The attribute form of an input that a parent flake replaces.

use std::net::Ipv6Addr;

use super::super::source::{component, revision, sha256_sri, subdirectory};
use super::super::{Error, fetch, git};
use super::registry::flake_id;
use super::{Expr, Fields, Forge, literal, value};

/// Check `type = "…"` and its attributes by syntax alone. The lock has no
/// record of a replaced input, so nothing here is compared, read or fetched.
/// `flake` and `inputs` are the caller's.
pub(super) fn valid(declaration: &Fields) -> Result<bool, Error> {
    let kind = literal(declaration, "type")?;
    let required: &[&str] = match kind {
        "github" | "gitlab" | "sourcehut" => &["owner", "repo"],
        "indirect" => &["id"],
        "git" | "file" | "tarball" => &["url"],
        _ => return Ok(false),
    };
    if required.iter().any(|key| !declaration.contains_key(key)) {
        return Ok(false);
    }
    // Only Git and the registry take a ref beside a revision.
    if required.contains(&"repo")
        && declaration.contains_key("ref")
        && declaration.contains_key("rev")
    {
        return Ok(false);
    }
    for (key, binding) in declaration {
        let valid = match (kind, key.as_str()) {
            (_, "type" | "flake" | "inputs") => true,
            ("git", "shallow" | "submodules" | "allRefs") => {
                matches!(value(binding)?, Expr::Var(flag, _) if flag == "true" || flag == "false")
            }
            ("file" | "tarball", "revCount" | "lastModified") => {
                matches!(value(binding)?, Expr::Int(number) if *number >= 0)
            }
            (_, key) => attribute(kind, key, literal(declaration, key)?),
        };
        if !valid {
            return Ok(false);
        }
    }
    Ok(true)
}

fn attribute(kind: &str, key: &str, text: &str) -> bool {
    match (kind, key) {
        ("sourcehut", "owner") => Forge::Sourcehut.valid_owner(text),
        ("gitlab", "owner") => Forge::Gitlab.valid_owner(text),
        ("github", "owner") | ("github" | "gitlab" | "sourcehut", "repo") => component(text),
        ("github" | "gitlab" | "sourcehut", "host") => fetch::hostname(text),
        ("indirect", "id") => flake_id(text),
        ("git", "url") => {
            let path = text.strip_prefix("https://").and_then(|rest| {
                let (host, path) = rest.split_once('/')?;
                url_host(host).then_some(path)
            });
            let path = path.or_else(|| text.strip_prefix("file:///"));
            text.len() <= 4096 && path.is_some_and(|path| !path.contains('?') && uri_text(path))
        }
        ("file" | "tarball", "url") => downloadable(text),
        ("github" | "gitlab" | "sourcehut" | "indirect" | "git", "ref") => git::valid_ref(text),
        (_, "rev") => revision(text),
        (_, "dir") => subdirectory(text),
        (_, "narHash") => sha256_sri(text),
        _ => false,
    }
}

/// An `https://` URL that Nix can take as a file or an archive. Nix takes the
/// path as it is, but parses the query and refuses a fragment. The null device
/// is the one local file, in the spellings that a lock can have.
pub(in crate::locked_inputs) fn downloadable(url: &str) -> bool {
    if matches!(url, "file:///dev/null" | "file:/dev/null") {
        return true;
    }
    let (address, query) = url.split_once('?').unwrap_or((url, ""));
    let host = address
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next());
    fetch::https_url(url) && host.is_some_and(url_host) && uri_text(query)
}

// The host of a URL that is never fetched: an IPv6 address in brackets or a URI
// name in either case, without credentials or a port. A source that is fetched
// needs the stricter `fetch::hostname`.
fn url_host(host: &str) -> bool {
    match host.strip_prefix('[') {
        Some(rest) => rest
            .strip_suffix(']')
            .is_some_and(|address| address.parse::<Ipv6Addr>().is_ok()),
        None => !host.is_empty() && !host.contains([':', '@', '/', '?']) && uri_text(host),
    }
}

// The characters of a URI path or query, with complete percent-encoding.
fn uri_text(text: &str) -> bool {
    let mut parts = text.split('%');
    let plain = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&b))
    };
    parts.next().is_some_and(plain)
        && parts.all(|part| {
            part.len() >= 2 && part.bytes().take(2).all(|b| b.is_ascii_hexdigit()) && plain(part)
        })
}

#[cfg(test)]
mod tests {
    use super::{attribute, downloadable, flake_id};

    // Nix 2.36.0 accepts the first list. In the second it refuses the fragment
    // and the invalid queries. The other refusals are stricter than Nix.
    #[test]
    fn downloads_need_a_host_alone_and_a_valid_query() {
        for url in [
            "https://example.org",
            "https://example.org/releases/active",
            "https://example.org/a/../b//c%zz^{d}",
            "https://example.org/a.json?x=1&y=%20b",
            "https://example.org/a.tar.gz?dir=lib",
            "https://flakehub.com/f/sample/crane/%2A",
            "https://Example.ORG/a.tar.gz",
            "https://foo_bar.example/a",
            "https://ex%61mple.org/a",
            "https://192.0.2.1/a",
            "https://[::1]/a.tar.gz",
            "https://[2001:DB8::1]",
            "https://[::ffff:192.0.2.1]/a?x=1",
            "file:///dev/null",
            "file:/dev/null",
        ] {
            assert!(downloadable(url), "{url}");
        }
        for url in [
            "",
            "https://",
            "https:///a",
            "http://example.org/a",
            "file:///dev/zero",
            "file:///dev/null/",
            "file:///dev/../dev/null",
            "file://localhost/dev/null",
            "file:///dev/null#x",
            "/dev/null",
            "https://user:secret@example.org/a",
            "https://example.org:8443/a",
            "https://exa mple.org/a",
            "https://ex%zzmple.org/a",
            "https://exa|mple.org/a",
            "https://[::1]:8443/a",
            "https://user@[::1]/a",
            "https://[::1/a",
            "https://::1/a",
            "https://[]/a",
            "https://[::1]x/a",
            "https://[::g]/a",
            "https://[example.org]/a",
            "https://example.org/a#fragment",
            "https://example.org/a b",
            "https://example.org/a?x=%zz",
            "https://example.org/a?x=%2",
            "https://example.org/a?x^y=1",
            "https://example.org/a?x|y=1",
        ] {
            assert!(!downloadable(url), "{url}");
        }
    }

    #[test]
    fn git_urls_are_parsed_in_full() {
        for url in [
            "https://example.org/a.git",
            "https://Example.org/a.git",
            "https://[::1]/a.git",
            "file:///work/a%20b",
        ] {
            assert!(attribute("git", "url", url), "{url}");
        }
        for url in [
            "https://example.org/a|b",
            "https://example.org/a%zz",
            "https://example.org/a.git?ref=main",
            "https://user@example.org/a.git",
            "https://example.org:x/a",
            "https://[::1/a",
            "https://[::1]:x/a",
            "git+https://example.org/a.git",
            "file://host/a",
            "/work/a",
            "example.org/a",
        ] {
            assert!(!attribute("git", "url", url), "{url}");
        }
    }

    #[test]
    fn registry_ids_have_no_dots() {
        assert!(["nixpkgs", "A", "a-b_1"].into_iter().all(flake_id));
        assert!(
            ["", "1x", "_x", "a.b", "x."]
                .into_iter()
                .all(|id| !flake_id(id))
        );
    }
}
