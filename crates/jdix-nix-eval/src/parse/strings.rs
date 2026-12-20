use super::{Expr, Parser};
use crate::{Error, Result};
use std::rc::Rc;

fn unescape(text: &str) -> Result<Rc<str>> {
    if !text.contains(['\\', '\r']) {
        return Ok(text.into());
    }
    let mut result = String::with_capacity(text.len());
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
                // Nix quotes any other character literally, including
                // punctuation in regex strings and the dollar sign.
                Some(c) => c,
                None => return Err(Error::Unsupported("incomplete string escape")),
            }
        } else {
            c
        });
    }
    Ok(result.into())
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

// Nix canonicalizes an absolute literal as it parses it: `.` and empty
// components vanish and `..` removes the previous one, never above /.
#[cfg(feature = "verified-sources")]
pub(crate) fn canonical_absolute(text: &str) -> String {
    let mut components = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                components.pop();
            }
            _ => components.push(part),
        }
    }
    format!("/{}", components.join("/"))
}

impl Parser<'_> {
    pub(super) fn path_literal(&mut self, depth: usize) -> Result<Expr> {
        let first = self.take();
        let relative = |text: &str| -> Result<Expr> {
            let origin = self.origin.clone().ok_or(Error::Unsupported("paths"))?;
            Ok(super::SourcePath::parse(origin, text)?
                .map(std::rc::Rc::new)
                .map_or(Expr::BlockedPath, Expr::Path))
        };
        let Some(prefix) = first.strip_suffix("${") else {
            return if first == "/." {
                Ok(Expr::FilesystemRoot)
            } else if first.starts_with('/') {
                #[cfg(feature = "verified-sources")]
                return Ok(Expr::AbsolutePath(canonical_absolute(first).into()));
                #[cfg(not(feature = "verified-sources"))]
                Ok(Expr::BlockedPath)
            } else {
                relative(first)
            };
        };
        // Only /${base} or a relative directory can supply the path.
        // Preserve all embedded expressions for lexical validation.
        let mut parts = Vec::new();
        if let Some(head) = prefix.strip_prefix('/') {
            // An absolute prefix makes the inert path it spells.
            if !head.is_empty() {
                #[cfg(feature = "verified-sources")]
                parts.push(Expr::String(head.into()));
                #[cfg(not(feature = "verified-sources"))]
                parts.push(Expr::BlockedPath);
            }
        } else {
            let slash = prefix.rfind('/').ok_or(Error::InvalidSourcePath)?;
            parts.push(relative(&format!("{}.", &prefix[..=slash]))?);
            parts.push(Expr::String(prefix[slash..].into()));
        }
        loop {
            parts.push(self.expression(depth + 1)?);
            let tail = self
                .peek(0)
                .strip_prefix('}')
                .ok_or_else(|| self.syntax("closing path interpolation brace"))?;
            self.take();
            let next = tail.strip_suffix("${");
            let literal = next.unwrap_or(tail);
            if !literal.is_empty() {
                parts.push(Expr::String(literal.into()));
            }
            if next.is_none() {
                return Ok(Expr::InterpolatedPath(parts));
            }
        }
    }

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
            return Ok(Expr::String(tail.into()));
        }
        let mut parts = Vec::new();
        for (index, (text, value)) in pieces.into_iter().enumerate() {
            let literal = dedent(text, index == 0, indent);
            if !literal.is_empty() {
                parts.push(Expr::String(literal.into()));
            }
            parts.push(value);
        }
        if !tail.is_empty() {
            parts.push(Expr::String(tail.into()));
        }
        Ok(Expr::Interpolate(parts))
    }
}
