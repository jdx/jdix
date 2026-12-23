//! URLs and texts that quote URLs, made safe to show in an error, a log or a
//! progress line. Only for messages: never request, compare, hash or record
//! what these functions return.
//!
//! The user info is left out, and so are the values of the query and the
//! fragment, except for a few that name a revision or a directory and never a
//! secret. The scheme, host and path stay. A URL that does not clearly have a
//! host loses everything that may come before one.

use std::borrow::Cow;
use std::fmt;
use std::io;

const HIDDEN: &str = "***";

/// Parameters of flake references and forge archives that hold no secret.
const HARMLESS: [&str; 16] = [
    "allRefs",
    "dir",
    "exportIgnore",
    "host",
    "lastModified",
    "lfs",
    "name",
    "narHash",
    "ref",
    "rev",
    "revCount",
    "service",
    "sha",
    "shallow",
    "submodules",
    "verifyCommit",
];

/// `url` for a message. The text need not be a valid URL.
pub fn url(url: &str) -> String {
    let start = url.len() - url.trim_start().len();
    let start = scheme_end(&url[start..]).map_or(start, |end| start + end);
    let rest = &url[start..];
    // Without a scheme there may be user info all the same, as in the proxy
    // `user:password@host:port`.
    let scheme = url[..start].ends_with("://");
    let (hidden, rest) = split_user_info(rest, scheme);
    let mut out = url[..start].to_owned();
    if hidden {
        out.push_str(HIDDEN);
    }
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let path = &rest[..end];
    match nested(path) {
        Some(at) => {
            out.push_str(&path[..at]);
            out.push_str(HIDDEN);
        }
        None => out.push_str(path),
    }
    push_parameters(&mut out, &rest[end..]);
    out
}

/// `text` without the values in the query and fragment that end it, such as a
/// file name taken from the end of a URL.
pub fn query(text: &str) -> String {
    let end = text.find(['?', '#']).unwrap_or(text.len());
    let mut out = text[..end].to_owned();
    push_parameters(&mut out, &text[end..]);
    out
}

/// `text` with [url] applied to every `scheme://` URL in it. Use [url] where
/// the whole text is one, because spaces and quotes can end a URL here.
pub fn text(text: &str) -> Cow<'_, str> {
    if !text.contains("://") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    while let Some(found) = text[done..].find("://") {
        let start = scheme_start(&text[done..], found) + done;
        let end = url_end(text, start, done + found + 3);
        out.push_str(&text[done..start]);
        if text[start..].starts_with(':') {
            // Something else than a scheme is before it. The rest is the same.
            out.push_str(&url(&format!("x{}", &text[start..end]))[1..]);
        } else {
            out.push_str(&url(&text[start..end]));
        }
        done = end;
    }
    out.push_str(&text[done..]);
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// `error` with [text] applied to its message. It is the same error, with any
/// inner one, unless there was something to hide.
pub fn error(error: io::Error) -> io::Error {
    let message = error.to_string();
    let shown = text(&message);
    if shown == message && matches!(text(&format!("{error:?}")), Cow::Borrowed(_)) {
        return error;
    }
    io::Error::new(error.kind(), shown.into_owned())
}

/// Shows a value as [text] of what it would show itself.
pub struct Redacted<T>(pub T);

impl<T: fmt::Display> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&text(&self.0.to_string()))
    }
}

impl<T: fmt::Debug> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&text(&format!("{:?}", self.0)))
    }
}

fn is_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-.".contains(&b)
}

/// The end of the `scheme://` that `text` begins with.
fn scheme_end(text: &str) -> Option<usize> {
    let end = text.find("://")?;
    let scheme = &text.as_bytes()[..end];
    (scheme.first().is_some_and(u8::is_ascii_alphabetic)
        && scheme.iter().copied().all(is_scheme_byte))
    .then_some(end + 3)
}

/// Where the scheme before the `://` at `end` begins.
fn scheme_start(text: &str, end: usize) -> usize {
    let bytes = &text.as_bytes()[..end];
    let length = bytes.iter().rev().take_while(|b| is_scheme_byte(**b));
    let mut start = end - length.count();
    while start < end && !bytes[start].is_ascii_alphabetic() {
        start += 1;
    }
    start
}

/// Where the URL ends whose scheme begins at `start` and ends at `host`.
fn url_end(text: &str, start: usize, host: usize) -> usize {
    let quote = text[..start]
        .chars()
        .next_back()
        .filter(|c| matches!(c, '\'' | '"' | '`'));
    let rest = &text[host..];
    let end = match quote.and_then(|quote| rest.find(quote)) {
        // The quote itself can be escaped.
        Some(end) => rest[..end].trim_end_matches('\\').len(),
        None => {
            let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '`' | '<' | '>');
            let word = &rest[..rest.find(ends).unwrap_or(rest.len())];
            // What follows a comma or a quote may be another URL.
            let next = word.match_indices("://").find_map(|(at, _)| {
                let start = scheme_start(word, at);
                word[..start]
                    .ends_with([',', ';', '\'', '('])
                    .then_some(start)
            });
            let word = &word[..next.unwrap_or(word.len())];
            let punctuation = |c: char| ",:;.)]}'\\".contains(c);
            word.trim_end_matches(punctuation).len()
        }
    };
    // A space or a quote in a password ended the URL too early. A bound on the
    // search keeps the work linear.
    let authority = rest[..end].split(['/', '?', '#']).next().unwrap_or("");
    let cut = !rest[..end].contains('@') && !plain_authority(authority);
    let mut near = rest[end..].char_indices().take(4096);
    match near.find(|(_, c)| cut && *c == '@') {
        Some((at, _)) => {
            let after = host + end + at;
            let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '`' | '\'' | '<' | '>');
            text[after..].find(ends).map_or(text.len(), |at| after + at)
        }
        None => host + end,
    }
}

/// Whether something before the host has to be hidden, and what follows it.
/// `rest` is a URL after its `scheme://`, or all of it if it has none.
fn split_user_info(rest: &str, scheme: bool) -> (bool, &str) {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let at = if !scheme {
        // Nothing tells a host from a password here.
        last_at(rest)
    } else if let Some(at) = authority.rfind('@') {
        // With an unescaped `@` and `/` in the password, the real one comes
        // later. The `@` of an npm scope follows a slash.
        let path = &tail[..tail.find(['?', '#']).unwrap_or(tail.len())];
        let later = path
            .match_indices('@')
            .rfind(|(at, _)| !path[..*at].ends_with('/'))
            .map(|(at, _)| end + at);
        if plain_authority(&authority[at + 1..]) {
            Some(later.unwrap_or(at))
        } else {
            Some(last_at(tail).map_or(end, |at| end + at))
        }
    } else if plain_authority(authority) {
        None
    } else {
        // An unescaped `/`, `?` or `#` in the password ends it too early.
        Some(last_at(rest).unwrap_or(end))
    };
    match at {
        Some(at) => (true, &rest[at..]),
        None => (false, rest),
    }
}

/// The last `@`, or the last escaped one if there is none.
fn last_at(text: &str) -> Option<usize> {
    text.rfind('@')
        .or_else(|| text.rfind("%40").filter(|at| !text[..*at].ends_with('/')))
}

/// Whether `text` can only be an empty host or `host[:port]`.
fn plain_authority(text: &str) -> bool {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, port))
                if ip
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b":.".contains(&b)) =>
            {
                ("", port)
            }
            _ => return false,
        },
        None => text.split_at(text.find(':').unwrap_or(text.len())),
    };
    let odd = |c: char| c.is_whitespace() || c.is_control() || "%@\\\"'`<>[]".contains(c);
    let digits = port.strip_prefix(':').unwrap_or(port);
    !host.contains(odd)
        && digits.len() <= 5
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (port.is_empty() || port.starts_with(':'))
}

/// Where a path has another URL, user info or a query with escapes in it. The
/// segment that has it is not shown.
fn nested(path: &str) -> Option<usize> {
    let lower = path.to_ascii_lowercase();
    let user = lower
        .find("%3a")
        .filter(|at| lower[*at..].contains("%40") || lower[*at..].contains('@'));
    let found = ["://", ":%2f", "%3a%2f", "%3a//", "%3f", "%253a"]
        .iter()
        .filter_map(|text| lower.find(text))
        .chain(user)
        .min()?;
    Some(path[..found].rfind('/').map_or(0, |slash| slash + 1))
}

/// Append `tail`, which is empty or begins with `?` or `#`.
fn push_parameters(out: &mut String, tail: &str) {
    let Some(first) = tail.chars().next() else {
        return;
    };
    let (query, fragment) = match first {
        '?' => match tail[1..].split_once('#') {
            Some((query, fragment)) => (Some(query), Some(fragment)),
            None => (Some(&tail[1..]), None),
        },
        _ => (None, Some(&tail[1..])),
    };
    for (mark, parameters) in [('?', query), ('#', fragment)] {
        let Some(parameters) = parameters else {
            continue;
        };
        out.push(mark);
        let mut left = parameters;
        while !left.is_empty() {
            let end = left.find(['&', ';']).unwrap_or(left.len());
            push_parameter(out, &left[..end]);
            // Both separators are one byte.
            let next = (end + 1).min(left.len());
            out.push_str(&left[end..next]);
            left = &left[next..];
        }
    }
}

fn push_parameter(out: &mut String, parameter: &str) {
    let plain = |key: &str| {
        (1..=40).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    };
    match parameter.split_once('=') {
        _ if parameter.is_empty() => {}
        Some((key, value)) if HARMLESS.contains(&key) && harmless(value) => {
            out.push_str(parameter);
        }
        // Without a value this can be Base64 with its padding.
        Some((key, value)) if plain(key) && !value.trim_matches('=').is_empty() => {
            out.push_str(key);
            out.push('=');
            out.push_str(HIDDEN);
        }
        _ => out.push_str(HIDDEN),
    }
}

/// Whether the value of a harmless parameter has no URL or user info in it.
fn harmless(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !["@", "%40", ":/", "%3a", "?", "%3f"]
        .iter()
        .any(|text| lower.contains(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_keeps_its_host_and_path() {
        for plain in [
            "https://example.com",
            "https://example.com:8443/a/b.tar.gz",
            "https://[::1]:8443/x",
            "https://example.com/a@b",
            "https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz",
            "https://registry.npmjs.org/%40scope%2fpkg",
            "https://example.com/a%20b",
            "git+https://example.com/r?dir=a&ref=main&rev=abc&submodules=1",
            "https://example.com/a.tar.gz?narHash=sha256-AAAA%3D",
            "git+file:///home/me/a@b",
            "github:o/r/main?dir=sub",
            "path:/a/b",
            "proxy:8080",
            "nixpkgs",
            "mirror://gnu/hello.tar.gz",
            "",
        ] {
            assert_eq!(url(plain), plain);
            assert_eq!(text(plain), plain);
        }
    }

    const CASES: [(&str, &str); 45] = [
        ("https://user:SECRET@h/x", "https://***@h/x"),
        ("https://SECRET@h:1/x", "https://***@h:1/x"),
        ("ssh://git@h/x", "ssh://***@h/x"),
        ("https://:SECRET@h/@s/p", "https://***@h/@s/p"),
        ("https://user:SECRET@[::1]:80/x", "https://***@[::1]:80/x"),
        ("https://user%3ASECRET@h/x", "https://***@h/x"),
        ("https://user%3ASECRET%40h/x", "https://***%40h/x"),
        ("https://user:SECRET%40h/x", "https://***%40h/x"),
        ("https%3A%2F%2Fuser%3ASECRET%40h%2Fx", "***%40h%2Fx"),
        ("https%3A%2F%2Fh%2Fx%3Ftoken%3DSECRET", "***"),
        // Characters that have to be escaped in a password.
        ("https://user:pa/SECRET@h/x", "https://***@h/x"),
        ("https://user:SECRET/pa%40h/x", "https://***%40h/x"),
        ("https://user:pa?SECRET@h/x", "https://***@h/x"),
        ("https://user:pa#SECRET@h/x", "https://***@h/x"),
        ("https://user:pa@SECRET@h/x", "https://***@h/x"),
        ("https://user:pa@w/SECRET@h/x", "https://***@h/x"),
        ("https://user:pa SECRET@h/x", "https://***@h/x"),
        ("https://user:pa\\SECRET@h/x", "https://***@h/x"),
        ("https://user:pa'SECRET\"@h/x", "https://***@h/x"),
        ("https://user:pa\nSECRET@h/x", "https://***@h/x"),
        // No host is certain.
        ("https://user:SECRET/x", "https://***/x"),
        ("https://user:SECRET", "https://***"),
        ("https://[SECRET/x", "https://***/x"),
        ("https:/user:SECRET@h/x", "***@h/x"),
        ("https:user:SECRET@h/x", "***@h/x"),
        ("//user:SECRET@h/x", "***@h/x"),
        ("user:SECRET@h:80", "***@h:80"),
        ("SECRET@h:o/r", "***@h:o/r"),
        ("1https://user:SECRET@h/x", "***@h/x"),
        (" https://user:SECRET@h/x", " https://***@h/x"),
        // Queries and fragments.
        (
            "https://h/x?private_token=SECRET",
            "https://h/x?private_token=***",
        ),
        (
            "https://h/x?a=1&X-Amz-Signature=SECRET&ref=main",
            "https://h/x?a=***&X-Amz-Signature=***&ref=main",
        ),
        ("https://h/x?a=1;b=SECRET#c", "https://h/x?a=***;b=***#***"),
        ("https://h/x?SECRET", "https://h/x?***"),
        ("https://h/x?SECRET==", "https://h/x?***"),
        ("https://h?SECRET", "https://h?***"),
        (
            "https://h/x#access_token=SECRET",
            "https://h/x#access_token=***",
        ),
        ("https://h/x#SECRET", "https://h/x#***"),
        ("https://h/x?ref=u:SECRET@h", "https://h/x?ref=***"),
        ("https://h/x?tok%65n=SECRET", "https://h/x?***"),
        ("https://h/x%3Ftoken=SECRET", "https://h/***"),
        ("github:o/r?token=SECRET", "github:o/r?token=***"),
        // A URL inside another one.
        ("https://h/get/https://u:SECRET@i/x", "https://h/get/***"),
        (
            "https://h/get/https%3a%2f%2fu%3aSECRET%40i",
            "https://h/get/***",
        ),
        ("https://h/get/u%3ASECRET%40i/x", "https://h/get/***"),
    ];

    #[test]
    fn a_url_loses_its_secrets() {
        for (secret, expected) in CASES {
            let shown = url(secret);
            assert_eq!(shown, expected, "{secret}");
            assert!(!shown.contains("SECRET"), "{shown}");
            // Several layers may do this to one URL.
            assert!(!url(&shown).contains("SECRET"));
            assert!(url(&shown).len() <= shown.len(), "{shown}");
        }
    }

    #[test]
    fn a_text_loses_the_secrets_of_its_urls() {
        for (secret, _) in CASES {
            if scheme_end(secret.trim_start()).is_none() {
                continue;
            }
            for message in [
                format!("has the URL {secret:?} of the kind \"x\""),
                format!("{secret} exceeds the limit"),
                format!("'{secret}': HTTP status 404"),
                format!("{:?}", format!("a {secret:?}, b")),
                format!("('https://a.example/x','{secret}')"),
                format!("a@{secret}, b@{secret}: no integrity"),
            ] {
                let shown = text(&message);
                assert!(!shown.contains("SECRET"), "{message}: {shown}");
            }
        }
        for (message, expected) in [
            (
                "fetching https://u:p@h/x?t=p: HTTP status 404",
                "fetching https://***@h/x?t=***: HTTP status 404",
            ),
            (
                "'https://a/x?q=1','https://b/y', see c@d",
                "'https://a/x?q=***','https://b/y', see c@d",
            ),
            (
                "https://a/x?q=1,https://b/y (at c@d)",
                "https://a/x?q=***,https://b/y (at c@d)",
            ),
            ("see (https://a/x).", "see (https://a/x)."),
            ("a :// b", "a :// b"),
            ("a.1://u:p@h/x", "a.1://***@h/x"),
            ("1://u:p@h/x", "1://***@h/x"),
            ("ä://ü", "ä://ü"),
        ] {
            assert_eq!(text(message), expected);
        }
    }

    #[test]
    fn an_error_is_kept_unless_it_has_a_secret() {
        let kept = error(io::Error::new(io::ErrorKind::TimedOut, fmt::Error));
        assert!(kept.get_ref().unwrap().is::<fmt::Error>());
        let changed = io::Error::new(io::ErrorKind::TimedOut, "no https://u:SECRET@h/x");
        let changed = error(changed);
        assert_eq!(changed.kind(), io::ErrorKind::TimedOut);
        assert_eq!(changed.to_string(), "no https://***@h/x");
        assert!(!format!("{changed:?}").contains("SECRET"));
    }

    #[test]
    fn a_wrapper_hides_both_forms() {
        let value = Redacted("https://u:SECRET@h/x?k=SECRET");
        assert_eq!(value.to_string(), "https://***@h/x?k=***");
        assert_eq!(format!("{value:?}"), "\"https://***@h/x?k=***\"");
        assert_eq!(query("a.tgz?k=SECRET"), "a.tgz?k=***");
        assert_eq!(query("a@b"), "a@b");
    }
}
