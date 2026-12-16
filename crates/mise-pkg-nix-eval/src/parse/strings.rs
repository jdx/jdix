use super::{Expr, Parser};
use crate::{Error, Result};

#[derive(Clone, Copy)]
pub(super) enum Quote {
    Double,
    Indented,
}

impl Quote {
    // Return the byte length through the delimiter and whether it opens
    // an interpolation. Skip escapes before looking for the next delimiter.
    pub(super) fn segment(self, text: &str, offset: usize) -> Result<(usize, bool)> {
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

fn unescape(text: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        result.push(if c == '\r' {
            chars.next_if_eq(&'\n');
            '\n'
        } else if c == '\\' {
            match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('r') => '\r',
                Some(c @ ('"' | '\\' | '$')) => c,
                _ => return Err(Error::Unsupported("string escape")),
            }
        } else {
            c
        });
    }
    Ok(result)
}

// Measure indentation on source lines while decoding escapes. Each
// interpolation and escape counts as content, even if it yields a newline
// or an empty string. The segment after an interpolation starts mid-line.
fn indented_text(text: &str, first: bool, last: bool, minimum: &mut usize) -> Result<String> {
    let mut result = String::with_capacity(text.len());
    let mut leading = first.then_some(0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => leading = Some(0),
            ' ' => {
                if let Some(spaces) = &mut leading {
                    *spaces += 1;
                }
            }
            _ => {
                if let Some(spaces) = leading.take() {
                    *minimum = (*minimum).min(spaces);
                }
            }
        }
        if c == '\'' && chars.next_if_eq(&'\'').is_some() {
            match chars.next() {
                Some('\'') => result.push_str("''"),
                Some('$') => result.push('$'),
                Some('\\') => result.push(match chars.next() {
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    Some(other) => other,
                    None => return Err(Error::Unsupported("incomplete indented string escape")),
                }),
                _ => return Err(Error::Unsupported("indented string escape")),
            }
        } else {
            result.push(c);
        }
    }
    if let Some(spaces) = leading {
        if last {
            // A spaces-only closing line contributes no text.
            result.truncate(result.len() - spaces);
        } else {
            *minimum = (*minimum).min(spaces);
        }
    }
    Ok(result)
}

// Strip on decoded lines, including newlines produced by an escape.
// Interpolated values never pass through here.
fn dedent(mut text: String, first: bool, indent: usize) -> String {
    let mut remaining = if first { indent } else { 0 };
    text.retain(|c| {
        if c == ' ' && remaining > 0 {
            remaining -= 1;
            false
        } else {
            remaining = if c == '\n' { indent } else { 0 };
            true
        }
    });
    text
}

impl Parser<'_> {
    pub(super) fn string(&mut self, depth: usize) -> Result<Expr> {
        let mut parts = Vec::new();
        loop {
            let token = self.take();
            let segment = &token[1..];
            if let Some(text) = segment.strip_suffix('"') {
                let tail = Expr::String(unescape(text)?);
                if parts.is_empty() {
                    return Ok(tail);
                }
                if !text.is_empty() {
                    parts.push(tail);
                }
                return Ok(Expr::Interpolate(parts));
            }
            // The only other segment terminator is an interpolation opener.
            let text = &segment[..segment.len() - 2];
            if !text.is_empty() {
                parts.push(Expr::String(unescape(text)?));
            }
            parts.push(self.interpolation(depth)?);
        }
    }

    fn interpolation(&mut self, depth: usize) -> Result<Expr> {
        let value = self.expression(depth + 1)?;
        if !self.peek(0).starts_with('}') || self.peek(0) == "}" {
            return Err(self.syntax("closing interpolation brace"));
        }
        Ok(value)
    }

    pub(super) fn indented_string(&mut self, depth: usize) -> Result<Expr> {
        let opening = &self.take()[2..];
        let mut segment = opening
            .trim_start_matches(' ')
            .strip_prefix('\n')
            .unwrap_or(opening);
        let mut pieces = Vec::new();
        let mut indent = usize::MAX;
        while let Some(text) = segment.strip_suffix("${") {
            let text = indented_text(text, pieces.is_empty(), false, &mut indent)?;
            pieces.push((text, self.interpolation(depth)?));
            segment = &self.take()[1..];
        }
        let tail = segment
            .strip_suffix("''")
            .ok_or_else(|| self.syntax("closing ''"))?;
        let tail = indented_text(tail, pieces.is_empty(), true, &mut indent)?;
        let tail = dedent(tail, pieces.is_empty(), indent);
        if pieces.is_empty() {
            return Ok(Expr::String(tail));
        }
        let mut parts = Vec::new();
        for (index, (text, value)) in pieces.into_iter().enumerate() {
            let literal = dedent(text, index == 0, indent);
            if !literal.is_empty() {
                parts.push(Expr::String(literal));
            }
            parts.push(value);
        }
        if !tail.is_empty() {
            parts.push(Expr::String(tail));
        }
        Ok(Expr::Interpolate(parts))
    }
}
