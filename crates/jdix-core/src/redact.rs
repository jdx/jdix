//! URLs and texts that quote URLs, made safe to show in an error, a log or a
//! progress line. Only for messages: never request, compare, hash or record
//! what these functions return.
//!
//! The user info is left out, and so are the values of the query and the
//! fragment, except for a few that name a revision or a directory and never a
//! secret. A path is cut where another URL begins in it.
//!
//! What is the host, the port and the user info is what [http::Uri] says, the
//! parser that requests are made with. So the host shown is the one that is
//! asked. A text that it refuses is never requested: more of it is hidden, and
//! nothing that only looks like its host is shown.

use http::uri::{Authority, Uri};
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
    let Some(end) = scheme_end(&url[start..]) else {
        return format!("{}{}", &url[..start], without_scheme(&url[start..]));
    };
    let (scheme, rest) = url.split_at(start + end);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, mut tail) = rest.split_at(end);
    if is_forge(&scheme[start..scheme.len() - 3]) && has_at(tail) {
        // Such a URL has no user info, and rarely a host. So what looks like the
        // host can be a token with an unescaped `/`, `?` or `#`.
        return format!("{scheme}{HIDDEN}");
    }
    let mut out = scheme.to_owned();
    let parsed = url[start..scheme.len() + end].parse::<Uri>().ok();
    if let Some(parsed) = parsed.as_ref().and_then(Uri::authority) {
        if !push_authority(&mut out, parsed) && has_at(tail) {
            // The user info may end only there, after an unescaped `/`, `?` or
            // `#` in a password.
            out.push_str(&tail[..1]);
            out.push_str(HIDDEN);
            return out;
        }
        // After user info, an `@` in the path can be the one that was meant to
        // end it, with an unescaped `@` and `/` in the password.
        let path = &tail[..tail.find(['?', '#']).unwrap_or(tail.len())];
        if let Some(at) = last_at(path).filter(|_| authority.contains('@')) {
            out.push('/');
            out.push_str(HIDDEN);
            let end = ["@", "%40", "%2540"]
                .iter()
                .find(|end| tail[at..].starts_with(**end));
            tail = &tail[at + end.map_or(0, |end| end.len())..];
        }
    } else if authority.is_empty() && is_file(&scheme[start..scheme.len() - 3]) {
        // Only a path follows.
    } else if has_at(rest) {
        out.push_str(HIDDEN);
        return out;
    } else if authority.contains(|c: char| odd(c) || c == ':') {
        out.push_str(HIDDEN);
    } else {
        out.push_str(authority);
    }
    push_tail(&mut out, tail, is_forge(&scheme[start..scheme.len() - 3]));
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

/// Whether [url] shows the parameter `key` with this `value`, whose escapes are already
/// decoded. The attributes of a flake reference have such values.
pub fn shows_parameter(key: &str, value: &str) -> bool {
    HARMLESS.contains(&key) && harmless(key, value)
}

/// Whether the branch, the directory or another attribute of a flake reference, with its
/// escapes decoded, looks as if it had a secret in it: an address with user info, or a
/// `key=value` after a separator. [url] hides more, such as a plain name with an `@`.
pub fn name_has_secret(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let address = ["://", ":%2f", "%3a%2f", "%3a//"]
        .iter()
        .filter_map(|text| lower.find(text))
        .min();
    address.is_some_and(|at| has_at(&lower[at..])) || parameters_in(name, false).is_some()
}

/// Whether [url] hides something of the address `text` that looks like a secret. Unlike
/// a parameter, a separator that is escaped and has no `=` after it does not.
pub fn url_has_secret(text: &str) -> bool {
    let escaped = ["%3b", "%3B", "%26", "%253b", "%253B", "%2526"];
    let plain: String = text
        .split_inclusive(['/', '?', '#', '&', ';'])
        .map(|part| match parameters_in(part, false) {
            Some(_) => part.to_owned(),
            None => escaped
                .iter()
                .fold(part.to_owned(), |part, text| part.replace(text, "_")),
        })
        .collect();
    url(&plain) != plain
}

/// `dir`, the directory of a flake, for a message. [url] hides the same ones.
pub fn directory(dir: &str) -> &str {
    if shows_parameter("dir", dir) {
        dir
    } else {
        HIDDEN
    }
}

/// `text` for a message if it is a name in a lockfile that can go on with a
/// URL, such as `pkg@https://h/x`. Unlike in [text], the URL goes on to the
/// end, also after a space or a quote.
pub fn named(text: &str) -> String {
    let Some(found) = text.find("://") else {
        return text.to_owned();
    };
    let start = scheme_start(text, found);
    format!("{}{}", &text[..start], url(&text[start..]))
}

/// `text` with [url] applied to every `scheme://` URL in it. Use [url] where
/// the whole text is one, because spaces and quotes can end a URL here.
pub fn text(text: &str) -> Cow<'_, str> {
    if !text.contains("://") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    let mut next_at = NextAt { text, found: 0 };
    while let Some(found) = text[done..].find("://") {
        let start = scheme_start(&text[done..], found) + done;
        let end = url_end(text, start, done + found + 3, &mut next_at);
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
    crate::unavailable::reworded(&error, error.kind(), shown.into_owned())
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

/// Append `authority` without its user info. Returns false if what follows the
/// host is no port, so that it may be a part of a password.
fn push_authority(out: &mut String, authority: &Authority) -> bool {
    let text = authority.as_str();
    let place = &text[text.rfind('@').map_or(0, |at| at + 1)..];
    if place.len() < text.len() {
        out.push_str(HIDDEN);
        out.push('@');
    }
    out.push_str(authority.host());
    if let Some(port) = authority.port_u16() {
        out.push_str(&format!(":{port}"));
        return true;
    }
    match &place[authority.host().len()..] {
        "" => return true,
        ":" => out.push(':'),
        _ => {
            out.push(':');
            out.push_str(HIDDEN);
        }
    }
    false
}

/// [url] for a text that does not begin with `scheme://`.
fn without_scheme(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    let forge = text
        .split_once(':')
        .is_some_and(|(scheme, _)| is_forge(scheme));
    if let Some((scheme, after)) = text.split_once(':')
        && (is_file(scheme) || is_forge(scheme))
    {
        // The `@` in `path:/home/a@b` or `github:o/r/pkg@1.2` ends no user info.
        let path = !is_forge(scheme) && !after.starts_with("//");
        // No owner has an `@`, and no repository one with a branch after it. An owner
        // without a repository can be cut off by a `?` or `#` in a token.
        let user = |after: &str| {
            let base = after.split(['?', '#']).next().unwrap_or(after);
            let mut parts = base.split('/').filter(|part| !part.is_empty());
            let (owner, repo) = (parts.next(), parts.next());
            match repo {
                None => has_at(after),
                Some(repo) => owner.is_some_and(has_at) || (has_at(repo) && parts.next().is_some()),
            }
        };
        if (!path && last_at(after).is_some_and(|at| after[..at].contains(':')))
            || (is_forge(scheme) && user(after))
        {
            return format!("{scheme}:{HIDDEN}");
        }
    } else if text.starts_with(['/', '.'])
        && !text.starts_with("//")
        && !last_at(text).is_some_and(|at| text[..at].contains(':'))
    {
        // A local path.
    } else if let Some(at) = last_at(text) {
        // As in the proxy `user:password@host:port`. With anything else than
        // one `@`, nothing tells the host from a password.
        if text.find('@') != Some(at) || text[..at].contains(['/', '?', '#', '\\', '%']) {
            return HIDDEN.to_owned();
        }
        out.push_str(HIDDEN);
        out.push('@');
        rest = &text[at + 1..];
    }
    push_tail(&mut out, rest, forge);
    out
}

/// Append a path with what follows it. The path of a forge can end with a branch.
fn push_tail(out: &mut String, tail: &str, forge: bool) {
    let end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..end];
    match [nested(path), parameters_in(path, forge)]
        .into_iter()
        .flatten()
        .min()
    {
        Some(at) => {
            out.push_str(&path[..at]);
            out.push_str(HIDDEN);
        }
        None => out.push_str(path),
    }
    push_parameters(out, &tail[end..]);
}

/// Flake references of the form `forge:owner/repo`, or with only a name.
const FORGES: [&str; 4] = ["github", "gitlab", "sourcehut", "flake"];

fn is_forge(scheme: &str) -> bool {
    FORGES
        .iter()
        .any(|forge| scheme.eq_ignore_ascii_case(forge))
}

/// Whether `scheme` is one for local paths, which has no user info.
fn is_file(scheme: &str) -> bool {
    let scheme = scheme.to_ascii_lowercase();
    scheme == "path" || scheme == "file" || scheme.ends_with("+file")
}

fn has_at(text: &str) -> bool {
    ["@", "%40", "%2540"].iter().any(|at| text.contains(at))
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

/// The next `@` from a place that only moves on, so that all searches together
/// read the text once.
struct NextAt<'a> {
    text: &'a str,
    found: usize,
}

impl NextAt<'_> {
    fn from(&mut self, place: usize) -> usize {
        // At the end of the text there is none left to search for.
        let stale = self.found < place || !self.text[self.found..].starts_with('@');
        if stale && self.found < self.text.len() {
            let found = self.text[place..].find('@');
            self.found = found.map_or(self.text.len(), |at| place + at);
        }
        self.found
    }
}

/// The end of the word that `rest` begins with. What follows a comma or a
/// quote in it may be another URL.
fn word_end(rest: &str) -> usize {
    for (at, c) in rest.char_indices() {
        if c.is_whitespace() || matches!(c, '"' | '`' | '<' | '>') {
            return at;
        }
        if c == ':' && rest[at..].starts_with("://") {
            let start = scheme_start(rest, at);
            if rest[..start].ends_with([',', ';', '\'', '(']) {
                return start;
            }
        }
    }
    rest.len()
}

/// Where the URL ends whose scheme begins at `start` and ends at `host`. It
/// reads little more than what it returns, or [text] would take quadratic time.
fn url_end(text: &str, start: usize, host: usize, next_at: &mut NextAt<'_>) -> usize {
    let quote = text[..start]
        .chars()
        .next_back()
        .filter(|c| matches!(c, '\'' | '"' | '`'));
    let rest = &text[host..];
    let end = match quote.and_then(|quote| rest.find(quote)) {
        // The quote itself can be escaped.
        Some(end) => rest[..end].trim_end_matches('\\').len(),
        None => {
            let punctuation = |c: char| ",:;.)]}'\\".contains(c);
            rest[..word_end(rest)].trim_end_matches(punctuation).len()
        }
    };
    let end = host + end;
    // A space or a quote in a password ended the URL too early. It is not
    // searched far, so that a later `@` does not hide the text before it.
    let authority = text[host..end].split(['/', '?', '#']).next().unwrap_or("");
    if text[host..end].contains('@') || plain_authority(authority) {
        return end;
    }
    let at = next_at.from(end);
    if at == text.len() || at - end > 4096 {
        return end;
    }
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '`' | '\'' | '<' | '>');
    text[at..].find(ends).map_or(text.len(), |end| at + end)
}

/// Where the last `@` is, escaped or not. A package scope such as `/%40scope` is
/// no end of a user part.
fn last_at(text: &str) -> Option<usize> {
    let mut escaped = text.rmatch_indices("%40").map(|(at, _)| at);
    [
        text.rfind('@'),
        escaped.find(|at| !text[..*at].ends_with('/')),
        text.rfind("%2540"),
    ]
    .into_iter()
    .flatten()
    .max()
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
    let digits = port.strip_prefix(':').unwrap_or(port);
    !host.contains(odd)
        && digits.len() <= 5
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (port.is_empty() || port.starts_with(':'))
}

/// Whether no host name has `c`.
fn odd(c: char) -> bool {
    c.is_whitespace() || c.is_control() || "%@\\\"'`<>[]".contains(c)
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

/// What separates parameters, also with its escape escaped again.
const SEPARATORS: [&str; 6] = [";", "&", "%3b", "%26", "%253b", "%2526"];

/// Where a path has parameters in it, as in `/a;key=value`. The segment that has them is
/// not shown. In a branch, a separator is enough.
fn parameters_in(path: &str, forge: bool) -> Option<usize> {
    let lower = path.to_ascii_lowercase();
    let found = SEPARATORS
        .iter()
        .filter_map(|text| lower.find(text))
        .min()?;
    let assigned = ["=", "%3d", "%253d"]
        .iter()
        .any(|text| lower[found..].contains(text));
    (forge || assigned).then(|| path[..found].rfind('/').map_or(0, |slash| slash + 1))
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
        Some((key, value)) if HARMLESS.contains(&key) && harmless(key, value) => {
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

/// Whether the value of a harmless parameter has no URL, user info or other parameter
/// in it.
fn harmless(key: &str, value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    // A hash can be `sha256:…`.
    let user = key != "narHash" && lower.contains(':');
    !user
        && !["@", "%40", "%2540", ":/", "%3a", "%253a", "?", "%3f"]
            .iter()
            .chain(&SEPARATORS)
            .any(|text| lower.contains(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every scheme, place and spelling. A URL that is valid with a secret as its
    /// host is not here, such as `https://SECRET/x@h`: that host is the one asked.
    #[test]
    fn generated_references_show_no_secret() {
        let forges = ["github", "gitlab", "sourcehut", "flake"];
        let others = [
            "https",
            "http",
            "ssh",
            "git+https",
            "git+ssh",
            "tarball+https",
            "file+https",
        ];
        let mut count = 0;
        for (scheme, forge) in forges
            .iter()
            .map(|scheme| (*scheme, true))
            .chain(others.iter().map(|scheme| (*scheme, false)))
        {
            for scheme in [scheme.to_owned(), scheme.to_ascii_uppercase()] {
                for at in ["@", "%40", "%2540"] {
                    for odd in [
                        "", "/", "?", "#", "@", "%40", "%2540", "@x/", "%40x/@", "@/x%40",
                    ] {
                        let secret = format!("SEC{odd}RET");
                        let mut texts = vec![
                            format!("{scheme}://user:{secret}{at}h.example/o/r"),
                            format!("{scheme}://h.example/o/r?host=user:{secret}{at}h"),
                            format!("{scheme}://h.example/o/r?ref=user:{secret}{at}h"),
                            format!("{scheme}://h.example/o/r?dir=user:{secret}{at}h"),
                            format!("{scheme}://h.example/o/r?token={secret}{at}h"),
                            format!("{scheme}://h.example/o/r#user:{secret}{at}h"),
                            format!("{scheme}://h.example/o/https://user:{secret}{at}h/x"),
                            format!("user:{secret}{at}h.example/o/r"),
                            format!("//user:{secret}{at}h.example/o/r"),
                        ];
                        if forge {
                            texts.extend([
                                format!("{scheme}://{secret}{at}h.example/o/r"),
                                format!("{scheme}:{secret}{at}h.example/o/r"),
                                format!("{scheme}:user:{secret}{at}h.example/o/r"),
                                format!("{scheme}:o/r/user:{secret}{at}h"),
                                format!("{scheme}:o/r?host=user:{secret}{at}h"),
                                format!("{scheme}:o/r?ref=user:{secret}{at}h"),
                                format!("{scheme}:o/r?dir=user:{secret}{at}h"),
                            ]);
                        } else if odd.is_empty() {
                            texts.push(format!("{scheme}://{secret}{at}h.example/o/r"));
                        }
                        for text in texts {
                            count += 1;
                            let shown = url(&text);
                            let leaks = ["SEC", "RET"].iter().any(|part| shown.contains(part));
                            assert!(!leaks, "{text}: {shown}");
                        }
                    }
                }
            }
        }
        assert!(count > 2000, "{count}");
        for plain in [
            "GitHub:o/r/pkg@1.2.3",
            "github:o/r@v1",
            "PATH:/home/a@b",
            "FILE:///home/a@b",
            "Git+File:///home/a@b",
        ] {
            assert_eq!(url(plain), plain);
        }
    }

    #[test]
    fn a_harmless_parameter_with_user_info_is_hidden() {
        for (text, shown) in [
            ("github:o/r?ref=user:SECRET", "github:o/r?ref=***"),
            ("github:o/r?dir=user%253ASECRET", "github:o/r?dir=***"),
            (
                "github:o/r?narHash=sha256:0a",
                "github:o/r?narHash=sha256:0a",
            ),
            ("github:o/r?ref=a..b", "github:o/r?ref=a..b"),
        ] {
            assert_eq!(url(text), shown);
        }
    }

    /// Some servers separate parameters with a semicolon. A value can have one, or an
    /// ampersand, that was escaped.
    #[test]
    fn a_parameter_after_any_separator_is_hidden() {
        for base in ["https://h/a", "git+https://h/a", "github:o/r", "nixpkgs"] {
            for separator in [";", "&"] {
                assert_eq!(
                    url(&format!("{base}?ref=x{separator}tok=SECRET")),
                    format!("{base}?ref=x{separator}tok=***")
                );
            }
            for separator in ["%3b", "%3B", "%26", "%253B", "%2526"] {
                for key in ["ref", "dir", "narHash"] {
                    for equals in ["=", "%3D", "%253D"] {
                        let text = format!("{base}?{key}=x{separator}tok{equals}SECRET&rev=1");
                        assert_eq!(url(&text), format!("{base}?{key}=***&rev=1"));
                    }
                }
            }
        }
        for (text, shown) in [
            ("github:o/r/x;tok=SECRET?dir=a", "github:o/r/***?dir=a"),
            ("github:o/r/x%3Btok%3DSECRET", "github:o/r/***"),
            ("github:o/r/x%26SECRET", "github:o/r/***"),
            ("flake:nixpkgs/x;tok=SECRET", "flake:nixpkgs/***"),
            ("https://h/a/x;tok=SECRET/b", "https://h/a/***"),
            ("https://h/a/x%3Btok%3DSECRET", "https://h/a/***"),
            ("https://h/a%26b;c.tar.gz", "https://h/a%26b;c.tar.gz"),
            ("https://h/a=b.tar.gz", "https://h/a=b.tar.gz"),
        ] {
            assert_eq!(url(text), shown);
        }
        assert!(shows_parameter("ref", "refs/heads/main"));
        assert!(shows_parameter("narHash", "sha256-+A/b="));
        for value in ["x;tok=SECRET", "x&tok=SECRET", "x%3Btok", "user:SECRET"] {
            assert!(!shows_parameter("ref", value), "{value}");
        }
        assert!(!shows_parameter("token", "x"));
        // Blanks before it change nothing.
        assert_eq!(url(" github:o/r/x;SECRET"), " github:o/r/***");
        assert_eq!(directory("a/b"), "a/b");
        assert_eq!(directory("x;tok=SECRET"), "***");
    }

    /// A name that is hidden to be safe need not be a secret.
    #[test]
    fn only_what_looks_like_a_secret_is_one() {
        for name in [
            "main",
            "packages/@scope/x",
            "@s/p@1.2",
            "a:b",
            "a&b;c",
            "a=b;c",
        ] {
            assert!(!name_has_secret(name), "{name}");
        }
        for name in [
            "x;tok=SECRET",
            "x&tok=SECRET",
            "x%3Btok%3DSECRET",
            "x%2526tok=SECRET",
            "https://SECRET@h/x",
            "https:%2F%2Fa:SECRET%40h",
        ] {
            assert!(name_has_secret(name), "{name}");
        }
        for text in [
            "https://h/a@1.2.tar.gz?ref=main&dir=b",
            "https://h/a?ref=x%26y%3Bz&rev=1",
            "https://h/a%26b.tar.gz",
        ] {
            assert!(!url_has_secret(text), "{text}");
        }
        for text in [
            "https://a:SECRET@h/a",
            "https://h/a?tok=SECRET",
            "https://h/a?SECRET",
            "https://h/a?ref=x;SECRET",
            "https://h/a?ref=x%3Btok=SECRET",
            "https://h/a?ref=x%26tok%3DSECRET&rev=1",
            "https://h/a?ref=x%26a%3ASECRET%40h",
            "https://h/a;tok=SECRET/b",
        ] {
            assert!(url_has_secret(text), "{text}");
        }
    }

    #[test]
    fn a_forge_url_shows_no_host_that_can_be_a_token() {
        for (text, shown) in [
            ("github://SECRET/x@github.com/o/r", "github://***"),
            ("gitlab://SECRET?x@gitlab.com/o/r", "gitlab://***"),
            ("sourcehut://SECRET#x@git.sr.ht/~o/r", "sourcehut://***"),
            ("flake://SECRET/x%40h/o", "flake://***"),
            ("github://SECRET/x%2540github.com/o/r", "github://***"),
            (
                "github://SECRET@github.com/o/r",
                "github://***@github.com/o/r",
            ),
            ("github://o/r?dir=x", "github://o/r?dir=x"),
        ] {
            assert_eq!(url(text), shown);
            assert_eq!(
                super::text(&format!("a '{text}' b")),
                format!("a '{shown}' b")
            );
        }
    }

    #[test]
    fn a_url_keeps_its_host_and_path() {
        for plain in [
            "https://example.com",
            "https://example.com:8443/a/b.tar.gz",
            "https://[::1]:8443/x",
            "https://example.com/a@b",
            "https://example.com/o/pkg@1.2.3.tar.gz",
            "https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz",
            "https://registry.npmjs.org/%40scope%2fpkg",
            "https://example.com/a%20b",
            "git+https://example.com/r?dir=a&ref=main&rev=abc&submodules=1",
            "https://example.com/a.tar.gz?narHash=sha256-AAAA%3D",
            "git+file:///home/me/a@b",
            "github:o/r/main?dir=sub",
            "github:o/r/pkg@1.2.3",
            "path:/a/b",
            "path:/home/a@corp/p",
            "/home/a@corp/p",
            "file:///home/a@corp/p",
            "https://bücher.example/x",
            "proxy:8080",
            "nixpkgs",
            "mirror://gnu/hello.tar.gz",
            "",
        ] {
            assert_eq!(url(plain), plain);
            assert_eq!(text(plain), plain);
        }
    }

    const CASES: [(&str, &str); 57] = [
        ("https://user:SECRET@h/x", "https://***@h/x"),
        ("https://SECRET@h:1/x", "https://***@h:1/x"),
        ("ssh://git:SECRET@h/x", "ssh://***@h/x"),
        ("https://:SECRET@h/@s/p", "https://***@h/***s/p"),
        ("https://user:SECRET@[::1]:80/x", "https://***@[::1]:80/x"),
        ("https://user%3ASECRET@h/x", "https://***@h/x"),
        ("https://user:pa@SECRET@h/x", "https://***@h/x"),
        ("https://user:pa'SECRET@h/x", "https://***@h/x"),
        // The host is certain, but the password may go on in the path.
        ("https://user:pa@w/SECRET@h/x", "https://***@w/***h/x"),
        (
            "https://user:pa@w/SEC@RET/SECRET@h/x?a=b@c",
            "https://***@w/***h/x?a=***",
        ),
        (
            "https://SECRET@h/o/pkg@1.2.tar.gz",
            "https://***@h/***1.2.tar.gz",
        ),
        ("https://SECRET@h/a@other/x", "https://***@h/***other/x"),
        // The parser takes what is before the colon for the host.
        ("https://user:pa/SECRET@h/x", "https://user:***/***"),
        ("https://user:/SECRET@h/x", "https://user:/***"),
        ("https://user:SECRET/pa%40h/x", "https://user:***/***"),
        ("https://user:pa?SECRET@h/x", "https://user:***?***"),
        ("https://user:pa#SECRET@h/x", "https://user:***#***"),
        ("https://user:SECRET/x", "https://user:***/x"),
        ("https://user:SECRET", "https://user:***"),
        // It refuses these.
        ("https://user%3ASECRET%40h/x", "https://***"),
        ("https://user:SECRET%40h/x", "https://***"),
        ("https://user:pa SECRET@h/x", "https://***"),
        ("https://user:pa\\SECRET@h/x", "https://***"),
        ("https://user:pa'SECRET\"@h/x", "https://***"),
        ("https://user:pa\nSECRET@h/x", "https://***"),
        ("https://u:SECRET@/x@h", "https://***"),
        ("https:///user:SECRET@h/x", "https://***"),
        ("https://[SECRET/x", "https://***/x"),
        ("https://a:SECRET:b/x", "https://***/x"),
        // Without a scheme.
        ("https%3A%2F%2Fuser%3ASECRET%40h%2Fx", "***"),
        ("https%3A%2F%2Fh%2Fx%3Ftoken%3DSECRET", "***"),
        ("https:/user:SECRET@h/x", "***"),
        ("https:user:SECRET@h/x", "***@h/x"),
        ("//user:SECRET@h/x", "***"),
        ("user:SECRET@h:80", "***@h:80"),
        ("user:pa/SECRET@h:80", "***"),
        ("user:pa@SECRET@h:80", "***"),
        ("SECRET@h:o/r", "***@h:o/r"),
        ("1https://user:SECRET@h/x", "***"),
        ("github:user:SECRET@h/x", "github:***"),
        ("github:user:pa?SECRET@h/x", "github:***"),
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

    // A failure names the case by its number, so that no test prints what it
    // checks is hidden.
    #[test]
    fn a_url_loses_its_secrets() {
        for (number, (given, expected)) in CASES.into_iter().enumerate() {
            let shown = url(given);
            assert!(shown == expected, "case {number}");
            assert!(!shown.contains("SECRET"), "case {number}");
            // Several layers may do this to one URL.
            assert!(!url(&shown).contains("SECRET"), "case {number}");
            assert!(url(&shown).len() <= shown.len(), "case {number}");
        }
    }

    #[test]
    fn a_name_loses_the_secrets_of_its_url() {
        for (number, (given, expected)) in [
            ("left@~1.0.0", "left@~1.0.0"),
            ("@scope/left@npm:1.0.0", "@scope/left@npm:1.0.0"),
            ("a@https://u:12 SECRET@h/x", "a@https://***"),
            ("a@https://u:12'SECRET@h/x", "a@https://***@h/x"),
            ("a@git+https://u:SECRET@h/x#b", "a@git+https://***@h/x#***"),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(named(given) == expected, "case {number}");
        }
    }

    #[test]
    fn a_text_loses_the_secrets_of_its_urls() {
        for (number, (given, _)) in CASES.into_iter().enumerate() {
            if scheme_end(given.trim_start()).is_none() {
                continue;
            }
            for (form, message) in [
                format!("has the URL {given:?} of the kind \"x\""),
                format!("{given} exceeds the limit"),
                format!("'{given}': HTTP status 404"),
                format!("{:?}", format!("a {given:?}, b")),
                format!("('https://a.example/x','{given}')"),
                format!("a@{given}, b@{given}: no integrity"),
            ]
            .into_iter()
            .enumerate()
            {
                let shown = text(&message);
                assert!(!shown.contains("SECRET"), "case {number}, form {form}");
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
    fn a_long_text_takes_linear_time() {
        // This took 40 seconds when the time was quadratic.
        for part in [
            "x://a;",
            "https://a,",
            "https://a:b ",
            "'x://a ",
            "x://,,,,",
            "1://",
            "https://u:p@h/%3a",
            "a",
        ] {
            let long = part.repeat((1 << 20) / part.len());
            for long in [long.clone(), format!("x://{long}"), format!("{long}@")] {
                let start = std::time::Instant::now();
                assert!(!text(&long).is_empty());
                let took = start.elapsed().as_secs();
                assert!(took < 10, "{part}: {took} s");
            }
        }
        // Each of these may go on up to an `@`, and there is none. This took
        // 22 seconds in a release build.
        let long = "https://a:b ".repeat((4 << 20) / 12);
        let start = std::time::Instant::now();
        assert_eq!(text(&long).len(), long.len() + long.len() / 12 * 2);
        let took = start.elapsed().as_secs();
        assert!(took < 10, "{took} s");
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
