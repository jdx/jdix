use crate::{Error, Result};

pub(super) struct Token<'a> {
    pub(super) text: &'a str,
    pub(super) offset: usize,
}

pub(super) fn relative_path(text: &str) -> bool {
    text.starts_with("./") || text.starts_with("../")
}

pub(super) fn tokenize(source: &str, bundle: bool, limit: usize) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut rest = source;
    // Each open interpolation tracks its own unmatched expression braces.
    // String segments include their delimiters, so offsets stay source-relative.
    let mut interpolations = Vec::<(Quote, usize)>::new();
    while !rest.is_empty() {
        if tokens.len() >= limit {
            return Err(Error::Limit);
        }
        let offset = source.len() - rest.len();
        let bytes = rest.as_bytes();
        let len = match bytes[0] {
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
                let len = bytes
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\''))
                    .count();
                // An unquoted URI such as x:x takes precedence over a lambda.
                if bytes.get(len) == Some(&b':')
                    && !rest[..len].contains(['_', '\''])
                    && bytes.get(len + 1).is_some_and(|b| {
                        b.is_ascii_alphanumeric() || b"!$%&'*+,-./:=?@_~".contains(b)
                    })
                {
                    return Err(Error::Unsupported("unquoted URI"));
                }
                len
            }
            b'0'..=b'9' => {
                let n = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
                if matches!(bytes.get(n), Some(b'.' | b'e' | b'E')) {
                    return Err(Error::Unsupported("floating-point numbers"));
                }
                n
            }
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
                let (len, interpolated) = quote.segment(&rest[start..], offset)?;
                if interpolated {
                    if interpolations.len() >= 64 {
                        return Err(Error::Limit);
                    }
                    interpolations.push((quote, 0));
                }
                start + len
            }
            b'.' if rest.starts_with("...") => 3,
            b'.' if relative_path(rest) => {
                if !bundle {
                    return Err(Error::Unsupported("paths"));
                }
                // Reject suffixes of longer path components (import./file).
                // A preceding slash already consumed by the lexer belongs
                // to a block comment or the // operator.
                let component = |b: u8| b.is_ascii_alphanumeric() || b"+-._".contains(&b);
                if source.as_bytes()[..offset]
                    .last()
                    .copied()
                    .is_some_and(component)
                {
                    return Err(Error::InvalidSourcePath);
                }
                let len = bytes
                    .iter()
                    .take_while(|&&b| b == b'/' || component(b))
                    .count();
                // Leave adjacent arguments, operators and comments for the
                // next token, but never interpret a computed path as a prefix.
                if bytes.get(len) == Some(&b'$') {
                    return Err(Error::InvalidSourcePath);
                }
                len
            }
            b'=' if rest.starts_with("==") => 2,
            b'!' if rest.starts_with("!=") => 2,
            b'&' if rest.starts_with("&&") => 2,
            b'|' if rest.starts_with("||") => 2,
            b'-' if rest.starts_with("->") => 2,
            b'!' => 1,
            b'+' if rest.starts_with("++") => 2,
            b'/' if rest.starts_with("//") => 2,
            b'?' | b'@' => 1,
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
    ) && !matches!(
        text,
        "let" | "in" | "rec" | "if" | "then" | "else" | "with" | "assert" | "inherit" | "or"
    )
}

#[derive(Clone, Copy)]
enum Quote {
    Double,
    Indented,
}

impl Quote {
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
