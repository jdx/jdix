//! Parse `.gitmodules` files and resolve submodule URLs for native `fetchgit`.

use super::{invalid, too_large, unsupported};
use std::collections::BTreeMap;
use std::io;

/// Maximum `.gitmodules` file size parsed for one repository.
const MAX_GITMODULES_BYTES: usize = 1 << 20;

/// One submodule declaration from `.gitmodules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Submodule {
    /// `None` when the declaration has no URL.
    pub url: Option<String>,
    pub update_none: bool,
}

#[derive(Default)]
struct RawSubmodule {
    /// The path, after its position in the file.
    path: Option<(usize, String)>,
    url: Option<String>,
    update_none: bool,
}

/// Parse a `.gitmodules` file (git-config syntax) into a map keyed by
/// normalized repository-relative submodule path.
pub(super) fn parse_gitmodules(data: &[u8]) -> io::Result<BTreeMap<String, Submodule>> {
    if data.len() > MAX_GITMODULES_BYTES {
        return Err(too_large(".gitmodules exceeds size limit"));
    }
    let text = std::str::from_utf8(data).map_err(|_| invalid(".gitmodules is not valid UTF-8"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut sections: BTreeMap<String, RawSubmodule> = BTreeMap::new();
    let mut current_submodule: Option<String> = None;

    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip leading horizontal whitespace and empty/comment lines.
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'\n' => {
                i += 1;
                continue;
            }
            b'#' | b';' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'[' => {
                let (section, subsection, next) = parse_section_header(text, i)?;
                i = next;
                if section.eq_ignore_ascii_case("submodule") {
                    current_submodule = subsection;
                } else {
                    current_submodule = None;
                }
            }
            _ => {
                let (key, value, next) = parse_entry(text, i)?;
                i = next;
                let Some(name) = current_submodule.as_ref() else {
                    continue;
                };
                let Some(value) = value else {
                    continue;
                };
                let entry = sections.entry(name.clone()).or_default();
                if key.eq_ignore_ascii_case("path") {
                    entry.path = Some((i, value));
                } else if key.eq_ignore_ascii_case("url") {
                    entry.url = Some(value);
                } else if key.eq_ignore_ascii_case("update") {
                    entry.update_none = value == "none";
                }
            }
        }
    }

    // Several sections can name the same path. Git uses the last one in the
    // file and refuses it without a URL. Here one with a URL comes first, since
    // the commit is pinned and any repository that has it gives the same tree.
    let mut declared: Vec<_> = sections
        .into_values()
        .filter_map(|raw| {
            let (position, path) = raw.path?;
            let submodule = Submodule {
                url: raw.url,
                update_none: raw.update_none,
            };
            Some((position, path, submodule))
        })
        .collect();
    declared.sort_by_key(|(position, _, submodule)| (submodule.url.is_some(), *position));
    let mut by_path = BTreeMap::new();
    for (_, path, submodule) in declared {
        by_path.insert(normalize_submodule_path(&path)?, submodule);
    }
    Ok(by_path)
}

fn parse_section_header(text: &str, start: usize) -> io::Result<(String, Option<String>, usize)> {
    let bad = || invalid("invalid .gitmodules section header");
    let bytes = text.as_bytes();
    debug_assert_eq!(bytes[start], b'[');
    let mut i = start + 1;

    // Section name: ASCII alphanumeric, '-', or '.' (deprecated subsection form).
    let name_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    if i == name_start {
        return Err(bad());
    }
    let section = text[name_start..i].to_owned();

    let subsection = if i < bytes.len() && bytes[i] == b'.' {
        // Legacy `[section.subsection]` syntax (case-folded to lowercase).
        i += 1;
        let sub_start = i;
        while i < bytes.len() && bytes[i] != b']' && bytes[i] != b'\n' && bytes[i] != b'\r' {
            if bytes[i].is_ascii_whitespace() {
                return Err(bad());
            }
            i += 1;
        }
        if i == sub_start || i >= bytes.len() || bytes[i] != b']' {
            return Err(bad());
        }
        Some(text[sub_start..i].to_ascii_lowercase())
    } else {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut sub = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = text[i..].chars().next().ok_or_else(bad)?;
                match ch {
                    '"' => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    '\\' => {
                        i += 1;
                        if i >= bytes.len() {
                            return Err(bad());
                        }
                        let esc = text[i..].chars().next().ok_or_else(bad)?;
                        if esc == '\n' || esc == '\r' {
                            return Err(bad());
                        }
                        sub.push(esc);
                        i += esc.len_utf8();
                    }
                    '\n' | '\r' => return Err(bad()),
                    other => {
                        sub.push(other);
                        i += other.len_utf8();
                    }
                }
            }
            if !closed {
                return Err(bad());
            }
            Some(sub)
        } else {
            None
        }
    };

    if i >= bytes.len() || bytes[i] != b']' {
        return Err(bad());
    }
    i += 1;
    // Only whitespace or a comment may follow `]` on the same line.
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] != b'\n' {
        if matches!(bytes[i], b'#' | b';') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            return Err(bad());
        }
    }
    if i < bytes.len() && bytes[i] == b'\n' {
        i += 1;
    }
    Ok((section, subsection, i))
}

fn parse_entry(text: &str, start: usize) -> io::Result<(String, Option<String>, usize)> {
    let bad = || invalid("invalid .gitmodules entry");
    let bytes = text.as_bytes();
    let mut i = start;

    // Variable names start with an ASCII letter and contain letters, digits, or '-'.
    if i >= bytes.len() || !bytes[i].is_ascii_alphabetic() {
        return Err(bad());
    }
    let key_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    let key = text[key_start..i].to_owned();

    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] == b'\n' || bytes[i] == b'\r' || matches!(bytes[i], b'#' | b';')
    {
        // Bare boolean key without `=`.
        while i < bytes.len() && bytes[i] != b'\n' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'\n' {
            i += 1;
        }
        return Ok((key, None, i));
    }
    if bytes[i] != b'=' {
        return Err(bad());
    }
    i += 1;

    // Skip leading horizontal whitespace before value.
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }

    let mut value = String::new();
    let mut in_quotes = false;
    let mut pending_ws = String::new();

    while i < bytes.len() {
        let ch = text[i..].chars().next().ok_or_else(bad)?;
        match ch {
            '"' => {
                if !pending_ws.is_empty() {
                    value.push_str(&pending_ws);
                    pending_ws.clear();
                }
                in_quotes = !in_quotes;
                i += 1;
            }
            '\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(bad());
                }
                if bytes[i] == b'\n' {
                    i += 1;
                    continue;
                }
                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                    continue;
                }
                if !pending_ws.is_empty() {
                    value.push_str(&pending_ws);
                    pending_ws.clear();
                }
                let esc = match bytes[i] {
                    b'\\' => '\\',
                    b'"' => '"',
                    b'n' => '\n',
                    b't' => '\t',
                    b'b' => '\x08',
                    _ => return Err(bad()),
                };
                value.push(esc);
                i += 1;
            }
            '\n' => {
                i += 1;
                break;
            }
            '\r' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                    break;
                }
                if in_quotes {
                    value.push('\r');
                }
            }
            '#' | ';' if !in_quotes => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
                break;
            }
            ' ' | '\t' if !in_quotes => {
                pending_ws.push(ch);
                i += 1;
            }
            other => {
                if !pending_ws.is_empty() {
                    value.push_str(&pending_ws);
                    pending_ws.clear();
                }
                value.push(other);
                i += other.len_utf8();
            }
        }
    }

    if in_quotes {
        return Err(bad());
    }
    Ok((key, Some(value), i))
}

fn normalize_submodule_path(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err(invalid("invalid submodule path in .gitmodules"));
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || matches!(part, "." | "..") {
            return Err(invalid("invalid submodule path in .gitmodules"));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// Resolve a `.gitmodules` submodule URL against `parent_url` and enforce the
/// same HTTPS-only, credential-free URL policy as top-level `fetchgit`.
pub(super) fn resolve_url(parent_url: &str, raw_url: &str) -> io::Result<String> {
    let resolved = if raw_url.starts_with("./") || raw_url.starts_with("../") {
        resolve_relative(parent_url, raw_url)?
    } else {
        raw_url.to_owned()
    };
    if !crate::derivation::downloadable(&resolved) || resolved.contains(['?', '#']) {
        return Err(unsupported(
            "fetchgit submodule URL must be an HTTPS URL without credentials or query",
        ));
    }
    Ok(resolved)
}

fn resolve_relative(parent_url: &str, relative: &str) -> io::Result<String> {
    let Some(rest) = parent_url.strip_prefix("https://") else {
        return Err(unsupported(
            "fetchgit submodule URL requires an HTTPS parent repository",
        ));
    };
    if parent_url.contains(['?', '#']) || relative.contains(['?', '#']) {
        return Err(unsupported(
            "fetchgit submodule URL must be an HTTPS URL without credentials or query",
        ));
    }
    let (authority, path) = rest
        .split_once('/')
        .ok_or_else(|| invalid("parent repository URL has no path for relative submodule"))?;
    let mut segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    let mut tail = relative;
    loop {
        if let Some(after) = tail.strip_prefix("./") {
            tail = after;
        } else if let Some(after) = tail.strip_prefix("../") {
            if segments.pop().is_none() {
                return Err(invalid("relative submodule URL escapes repository root"));
            }
            tail = after;
        } else {
            break;
        }
    }
    if tail.is_empty() {
        return Err(invalid("relative submodule URL resolves to empty path"));
    }
    if segments.is_empty() {
        Ok(format!("https://{authority}/{tail}"))
    } else {
        Ok(format!("https://{authority}/{}/{tail}", segments.join("/")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_quoted_and_continued_gitmodules() {
        let input = b"\
# comment line
; another comment
[submodule \"vendor/foo\"]
\tpath = vendor/foo/
\turl = https://git.example.invalid/org/foo.git # inline comment

[SUBMODULE \"bar\"]
    path = \"libs/bar\"
    url = ../bar\\
.git
    shallow = true

[submodule \"skipped\"]
    path = optional/skip
    url = ssh://git@example.invalid/skip.git
    update = none

[submodule \"case-sensitive-update\"]
    path = optional/not-skipped
    url = https://git.example.invalid/org/keep.git
    update = None

[submodule.legacy]
    path = legacy/mod
    url = ./legacy.git
";
        let map = parse_gitmodules(input).unwrap();
        assert_eq!(map.len(), 5);
        assert_eq!(
            map["vendor/foo"],
            Submodule {
                url: Some("https://git.example.invalid/org/foo.git".into()),
                update_none: false,
            }
        );
        assert_eq!(
            map["libs/bar"],
            Submodule {
                url: Some("../bar.git".into()),
                update_none: false,
            }
        );
        assert_eq!(
            map["optional/skip"],
            Submodule {
                url: Some("ssh://git@example.invalid/skip.git".into()),
                update_none: true,
            }
        );
        assert_eq!(
            map["optional/not-skipped"],
            Submodule {
                url: Some("https://git.example.invalid/org/keep.git".into()),
                update_none: false,
            }
        );
        assert_eq!(
            map["legacy/mod"],
            Submodule {
                url: Some("./legacy.git".into()),
                update_none: false,
            }
        );
    }

    #[test]
    fn a_path_listed_twice_uses_the_last_section_with_a_url() {
        let url = |name: &str, url: &str| {
            format!("[submodule \"{name}\"]\n\tpath = dep\n\turl = {url}\n")
        };
        let bare = |name: &str| format!("[submodule \"{name}\"]\n\tpath = dep/\n");
        let none = |name: &str| format!("{}\tupdate = none\n", bare(name));
        // Section names must not matter, so each order is tried with both.
        for (a, b) in [("a", "b"), ("b", "a")] {
            for (input, expected, update_none) in [
                (url(a, "../x") + &bare(b), Some("../x"), false),
                (bare(a) + &url(b, "../x"), Some("../x"), false),
                (url(a, "../x") + &none(b), Some("../x"), false),
                (none(a) + &url(b, "../x"), Some("../x"), false),
                (url(a, "../x") + &url(b, "../y"), Some("../y"), false),
                (bare(a) + &none(b), None, true),
                (none(a) + &bare(b), None, false),
            ] {
                let map = parse_gitmodules(input.as_bytes()).unwrap();
                assert_eq!(map.len(), 1, "{input}");
                assert_eq!(
                    map["dep"],
                    Submodule {
                        url: expected.map(Into::into),
                        update_none,
                    },
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn rejects_malformed_gitmodules_and_paths() {
        assert!(parse_gitmodules(b"[submodule \"a\"]\n\tpath = ../escape\n\turl = ./x\n").is_err());
        assert!(parse_gitmodules(b"[submodule \"a\"]\n\tpath = /abs\n\turl = ./x\n").is_err());
        assert!(parse_gitmodules(b"[submodule \"unclosed]\n\tpath = a\n\turl = ./x\n").is_err());
        assert!(parse_gitmodules(b"[submodule \"a\"]\n\tpath = \"unclosed\n").is_err());
    }

    #[test]
    fn resolves_relative_and_validates_submodule_urls() {
        let parent = "https://git.example.invalid/org/repo.git";
        assert_eq!(
            resolve_url(parent, "https://git.example.invalid/other/lib.git").unwrap(),
            "https://git.example.invalid/other/lib.git"
        );
        assert_eq!(
            resolve_url(parent, "../lib.git").unwrap(),
            "https://git.example.invalid/org/lib.git"
        );
        assert_eq!(
            resolve_url("https://git.example.invalid/org/repo.git/", "../lib.git").unwrap(),
            "https://git.example.invalid/org/lib.git"
        );
        assert_eq!(
            resolve_url(parent, "./nested/lib.git").unwrap(),
            "https://git.example.invalid/org/repo.git/nested/lib.git"
        );
        assert_eq!(
            resolve_url(parent, "../../other-org/lib.git").unwrap(),
            "https://git.example.invalid/other-org/lib.git"
        );
        assert_eq!(
            resolve_url(parent, "./nested/../lib.git").unwrap(),
            "https://git.example.invalid/org/repo.git/nested/../lib.git"
        );

        for bad in [
            "../../../escape.git",
            "http://git.example.invalid/org/lib.git",
            "ssh://git@git.example.invalid/org/lib.git",
            "git@git.example.invalid:org/lib.git",
            "git://git.example.invalid/org/lib.git",
            "file:///tmp/repo",
            "ext::sh -c evil",
            "https://user:pass@git.example.invalid/org/lib.git",
            "https://git.example.invalid/org/lib.git?foo=1",
            "../lib.git?foo=1",
        ] {
            assert!(resolve_url(parent, bad).is_err(), "accepted {bad}");
        }
    }
}
