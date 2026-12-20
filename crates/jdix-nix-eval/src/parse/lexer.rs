use super::ParseState;
use crate::{Error, Result};

pub(super) const FETCH_URL: &str = "<nix/fetchurl.nix>";

pub(super) struct Token<'a> {
    pub(super) text: &'a str,
    pub(super) offset: usize,
}

fn component_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._".contains(&b)
}

fn uri_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-.".contains(&b)
}

fn uri_body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!$%&'*+,-./:=?@_~".contains(&b)
}

// Return the byte length of an unquoted URI (RFC 2396 scheme followed by ':'
// and at least one body byte), or zero if bytes do not start one.
fn uri_len(bytes: &[u8]) -> usize {
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return 0;
    }
    let scheme = bytes.iter().take_while(|&&b| uri_scheme_byte(b)).count();
    if bytes.get(scheme) != Some(&b':') || !bytes.get(scheme + 1).is_some_and(|&b| uri_body_byte(b))
    {
        return 0;
    }
    scheme
        + 1
        + bytes[scheme + 1..]
            .iter()
            .take_while(|&&b| uri_body_byte(b))
            .count()
}

pub(super) fn uri_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty() && uri_len(bytes) == bytes.len()
}

// Only called on whole tokens. Quoted text and // also can contain slashes.
pub(super) fn relative_path(text: &str) -> bool {
    text.as_bytes().first().copied().is_some_and(component_byte)
        && text.contains('/')
        && !uri_token(text)
}

pub(super) fn absolute_path(text: &str) -> bool {
    text.starts_with("/${")
        || text.starts_with('/') && text.as_bytes().get(1).is_some_and(|&b| component_byte(b))
}

// A lookup path is one or more components separated by single slashes
// between angle brackets, as in <nixpkgs> or <nixpkgs/lib>. Return its
// length, or zero if the bytes after < do not form one.
fn lookup_path(bytes: &[u8]) -> usize {
    let mut i = 1;
    loop {
        let n = bytes[i..]
            .iter()
            .take_while(|&&b| component_byte(b))
            .count();
        if n == 0 {
            return 0;
        }
        i += n;
        match bytes.get(i) {
            Some(b'/') => i += 1,
            Some(b'>') => return i + 1,
            _ => return 0,
        }
    }
}

// Only called on whole tokens. A comparison operator is at most two bytes.
pub(super) fn lookup_token(text: &str) -> Option<&str> {
    text.strip_prefix('<')?
        .strip_suffix('>')
        .filter(|name| !name.is_empty())
}

// Look ahead through the first component before treating dots as selection,
// digits as numbers or + as addition. Remember failed lookahead so a long
// a.b.c chain is scanned once, not once per identifier.
fn starts_path(bytes: &[u8], offset: usize, scanned: &mut usize) -> bool {
    if offset < *scanned || !component_byte(bytes[0]) {
        return false;
    }
    let first = bytes.iter().take_while(|&&b| component_byte(b)).count();
    *scanned = offset + first;
    bytes.get(first) == Some(&b'/')
        && bytes
            .get(first + 1)
            .is_some_and(|&b| component_byte(b) || b == b'$')
}

pub(super) fn tokenize<'a>(
    source: &'a str,
    bundle: bool,
    state: &ParseState,
) -> Result<Vec<Token<'a>>> {
    let limit = state.remaining.get();
    let mut tokens = Vec::new();
    let mut rest = source;
    let mut scanned = 0;
    let mut scanned_uri = 0;
    // Each open interpolation tracks its own unmatched expression braces.
    // String segments include their delimiters, so offsets stay source-relative.
    let mut interpolations = Vec::<(Quote, usize)>::new();
    while !rest.is_empty() {
        if tokens.len() >= limit {
            return Err(Error::Limit);
        }
        let offset = source.len() - rest.len();
        let bytes = rest.as_bytes();
        let lookup = if bytes[0] == b'<' {
            lookup_path(bytes)
        } else {
            0
        };
        let len = match bytes[0] {
            b'/' if state.archive && absolute_path(rest) => {
                if !bundle {
                    return Err(Error::Unsupported("paths"));
                }
                Quote::Path(crate::bundle::MAX_PATH).scan(rest, offset, &mut interpolations)?
            }
            _ if starts_path(bytes, offset, &mut scanned) => {
                if !bundle {
                    return Err(Error::Unsupported("paths"));
                }
                let len = bytes
                    .iter()
                    .take_while(|&&b| b == b'/' || component_byte(b))
                    .count();
                if bytes.get(len) == Some(&b'$') {
                    if !state.archive || !rest[len..].starts_with("${") {
                        return Err(Error::InvalidSourcePath);
                    }
                    Quote::Path(crate::bundle::MAX_PATH).scan(rest, offset, &mut interpolations)?
                } else {
                    len
                }
            }
            b' ' | b'\t' | b'\r' | b'\n' => {
                rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
                continue;
            }
            b'#' => {
                rest = rest.split_once(['\r', '\n']).map_or("", |(_, after)| after);
                continue;
            }
            b'/' if rest.starts_with("/*") => {
                rest = rest[2..]
                    .split_once("*/")
                    .ok_or(Error::Syntax {
                        offset,
                        expected: "closing */",
                    })?
                    .1;
                continue;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                // An unquoted URI such as x:x or git+https://... takes precedence over
                // identifiers, operators in the scheme, and lambdas.
                let uri = if offset >= scanned_uri && bytes[0].is_ascii_alphabetic() {
                    let uri = uri_len(bytes);
                    if uri == 0 {
                        scanned_uri =
                            offset + bytes.iter().take_while(|&&b| uri_scheme_byte(b)).count();
                    }
                    uri
                } else {
                    0
                };
                if uri > 0 {
                    uri
                } else {
                    bytes
                        .iter()
                        .take_while(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
                        })
                        .count()
                }
            }
            _ if super::number::starts(bytes) => super::number::token_len(bytes),
            b'$' if !rest.starts_with("${") => return Err(Error::Unsupported("bare dollar")),
            b'{' | b'$' => {
                if let Some((_, level)) = interpolations.last_mut() {
                    *level += 1;
                }
                if bytes[0] == b'$' { 2 } else { 1 }
            }
            b'}' if !matches!(interpolations.last(), Some((_, 0))) => {
                if let Some((_, level)) = interpolations.last_mut() {
                    *level -= 1;
                }
                1
            }
            b'"' | b'\'' | b'}' => {
                let (quote, start) = match bytes[0] {
                    b'"' => (Quote::Double, 1),
                    b'\'' if rest.starts_with("''") => (Quote::Indented, 2),
                    b'\'' => {
                        return Err(Error::Syntax {
                            offset,
                            expected: "opening ''",
                        });
                    }
                    // A zero brace count resumes the enclosing string.
                    _ => (interpolations.pop().unwrap().0, 1),
                };
                start + quote.scan(&rest[start..], offset, &mut interpolations)?
            }
            b'.' if rest.starts_with("...") => 3,
            b'=' if rest.starts_with("==") => 2,
            b'!' if rest.starts_with("!=") => 2,
            b'&' if rest.starts_with("&&") => 2,
            b'|' if rest.starts_with("||") => 2,
            b'-' if rest.starts_with("->") => 2,
            b'<' if state.archive && rest.starts_with(FETCH_URL) => FETCH_URL.len(),
            // Like Nix, prefer the longest token, so a<b>c contains a lookup path.
            b'<' if lookup > 0 => lookup,
            // Leave other bracketed text such as <a//b> unsupported.
            b'<' if bytes[1..]
                .iter()
                .find(|&&b| !component_byte(b) && b != b'/')
                == Some(&b'>') =>
            {
                return Err(Error::Unsupported("search paths"));
            }
            b'<' | b'>' if bytes.get(1) == Some(&b'=') => 2,
            b'!' | b'<' | b'>' => 1,
            b'+' if rest.starts_with("++") => 2,
            b'/' if rest.starts_with("//") => 2,
            // A slash followed by a path component starts an absolute path.
            // Never reinterpret it as arithmetic or consult the host.
            b'/' if bytes
                .get(1)
                .is_some_and(|&b| !component_byte(b) && b != b'$') =>
            {
                1
            }
            b'?' | b'@' | b'*' => 1,
            b'[' | b']' | b'(' | b')' | b'.' | b',' | b':' | b'=' | b';' | b'+' | b'-' => 1,
            _ => return Err(Error::Unsupported("token outside the supported grammar")),
        };
        let (text, after) = rest.split_at(len);
        tokens.push(Token { text, offset });
        rest = after;
    }
    tokens.push(Token {
        text: "",
        offset: source.len(),
    });
    Ok(tokens)
}

pub(super) fn identifier(text: &str) -> bool {
    matches!(
        text.as_bytes().first(),
        Some(b'a'..=b'z' | b'A'..=b'Z' | b'_')
    ) && !relative_path(text)
        && !uri_token(text)
        && !matches!(
            text,
            "let" | "in" | "rec" | "if" | "then" | "else" | "with" | "assert" | "inherit" | "or"
        )
}

#[derive(Clone, Copy)]
enum Quote {
    Double,
    Indented,
    // Count literal bytes across the entire interpolated path.
    Path(usize),
}

impl Quote {
    fn scan(mut self, text: &str, offset: usize, stack: &mut Vec<(Self, usize)>) -> Result<usize> {
        let (len, interpolated) = if let Self::Path(remaining) = &mut self {
            let n = text
                .bytes()
                .take_while(|&b| b == b'/' || component_byte(b))
                .count();
            *remaining = remaining.checked_sub(n).ok_or(Error::InvalidSourcePath)?;
            let more = text[n..].starts_with("${");
            if text[..n].contains("//") || !more && text[..n].ends_with('/') {
                return Err(Error::InvalidSourcePath);
            }
            (n + if more { 2 } else { 0 }, more)
        } else {
            self.segment(text, offset)?
        };
        if interpolated {
            if stack.len() >= 64 {
                return Err(Error::Limit);
            }
            stack.push((self, 0));
        }
        Ok(len)
    }

    // Return the byte length through the delimiter and whether it opens
    // an interpolation. Skip escapes before looking for the next delimiter.
    fn segment(self, text: &str, offset: usize) -> Result<(usize, bool)> {
        let mut chars = text.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            match (self, c) {
                (Self::Double, '"') => return Ok((i + 1, false)),
                (Self::Double, '\\') => {
                    chars.next();
                }
                (Self::Indented, '\0') => {
                    return Err(Error::Syntax {
                        offset,
                        expected: "indented string without raw NUL",
                    });
                }
                (Self::Indented, '\'') if chars.next_if(|(_, c)| *c == '\'').is_some() => {
                    match chars.peek() {
                        Some((_, '\'' | '$')) => {
                            chars.next();
                        }
                        Some((_, '\\')) => {
                            chars.next();
                            chars.next();
                        }
                        _ => return Ok((i + 2, false)),
                    }
                }
                (_, '$') => match chars.peek() {
                    Some((_, '$')) => {
                        chars.next();
                    }
                    Some((_, '{')) => return Ok((i + 2, true)),
                    _ => {}
                },
                _ => {}
            }
        }
        Err(Error::Syntax {
            offset,
            expected: "closing quote",
        })
    }
}
