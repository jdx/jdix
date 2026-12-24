use super::{Eval, Head, Id, MAX_DATA_DEPTH, Thunk};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::rc::Rc;
use toml::de::{DeTable, DeValue};
use toml_parser::{Source, lexer::TokenKind};

// DeTable buffers tokens and parse events before building its tree. A large
// Cargo.lock has long strings, while an array like [0,0,...] can produce
// one token per byte. Cap the buffered input separately, including trivia.
// zed's 514,107-byte Cargo.lock has 107,484 tokens. A profile that reads
// documents over 1 MiB allows one token per four of its bytes. nixpkgs'
// Typst catalog has 6.4 bytes per token.
const MAX_TOML_TOKENS: usize = 256 * 1024;

const INVALID: Error = Error::Type("valid TOML document");

impl<'a> Eval<'a> {
    pub(super) fn decode_toml(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let text = self
            .force(arg, depth)?
            .plain_string("string argument to fromTOML")?;
        self.check_toml(&text)?;
        let table = DeTable::parse(&text).map_err(|_| INVALID)?;
        self.toml_value(DeValue::Table(table.into_inner()), 0)
    }

    // DeTable builds a temporary tree before conversion. Meter the streaming
    // lexer first, including malformed inputs and every repeated parse. Bound
    // both explicit containers and the implicit tables created by dotted keys.
    fn check_toml(&mut self, text: &str) -> Result<()> {
        use TokenKind::*;
        if text.len() > self.toml_bytes {
            return Err(Error::Limit);
        }
        self.charge(16 * text.len())?;
        let mut stack = Vec::new();
        let mut dots = 0;
        let mut last = None;
        let max_tokens = MAX_TOML_TOKENS.max(self.toml_bytes / 4);
        let source = Source::new(text);
        for (index, token) in source.lex().enumerate() {
            self.charge(128)?;
            let kind = token.kind();
            if index >= max_tokens && kind != Eof {
                return Err(Error::Limit);
            }
            match kind {
                LeftSquareBracket => stack.push((RightSquareBracket, dots)),
                LeftCurlyBracket => stack.push((RightCurlyBracket, dots)),
                RightSquareBracket | RightCurlyBracket => {
                    let (expected, outer_dots) = stack.pop().ok_or(INVALID)?;
                    if expected != kind {
                        return Err(INVALID);
                    }
                    dots = outer_dots;
                    if kind == RightCurlyBracket && last == Some(Comma) {
                        return Err(INVALID);
                    }
                }
                Dot => dots += 1,
                // Only arrays may span lines inside an inline table.
                Comment | Newline if matches!(stack.last(), Some((RightCurlyBracket, _))) => {
                    return Err(INVALID);
                }
                // A sibling starts with the enclosing key's depth. In
                // particular, array entries cannot erase an outer dotted
                // path or spend one another's nesting allowance.
                Comma | Newline => dots = stack.last().map_or(0, |&(_, outer)| outer),
                // Reject TOML 1.1 string escapes unsupported by stock Nix.
                BasicString | MlBasicString => {
                    let raw = source.get(token.span()).ok_or(INVALID)?;
                    let mut bytes = raw.as_str().bytes();
                    while let Some(b) = bytes.next() {
                        if b == b'\\' && matches!(bytes.next(), Some(b'e' | b'x')) {
                            return Err(INVALID);
                        }
                    }
                }
                Whitespace | Comment => continue,
                _ => {}
            }
            if stack.len() > 24 || dots > 32 {
                return Err(Error::Limit);
            }
            last = Some(kind);
        }
        if !stack.is_empty() {
            return Err(INVALID);
        }
        Ok(())
    }

    fn toml_value(&mut self, value: DeValue<'_>, depth: usize) -> Result<Head<'a>> {
        if depth >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        Ok(match value {
            DeValue::Boolean(b) => Head::Bool(b),
            DeValue::String(s) => {
                self.charge(s.len())?;
                self.count_text(s.len())?;
                if s.contains('\0') {
                    return Err(Error::Unsupported("NUL in TOML string"));
                }
                Head::String(s.into_owned().into())
            }
            DeValue::Datetime(_) => return Err(Error::Unsupported("TOML date or time")),
            DeValue::Integer(n) => {
                Head::Int(i64::from_str_radix(n.as_str(), n.radix()).map_err(|_| Error::Overflow)?)
            }
            DeValue::Float(n) => {
                let f = n.as_str().parse::<f64>().map_err(|_| INVALID)?;
                if !f.is_finite() {
                    return Err(Error::Unsupported("non-finite TOML number"));
                }
                Head::Float(f)
            }
            DeValue::Array(array) => {
                let mut ids = Vec::new();
                for item in array {
                    let value = self.toml_value(item.into_inner(), depth + 1)?;
                    ids.push(self.push(Thunk::Done(value)));
                }
                self.list(ids)
            }
            DeValue::Table(table) => {
                let mut fields = BTreeMap::new();
                for (name, value) in table {
                    let key = name.into_inner();
                    self.charge_insert(key.as_bytes(), fields.len())?;
                    if key.contains('\0') {
                        return Err(Error::Unsupported("NUL in TOML key"));
                    }
                    let value = self.toml_value(value.into_inner(), depth + 1)?;
                    fields.insert(key.into_owned().into(), self.push(Thunk::Done(value)));
                }
                Head::Set(Rc::new(fields.into_iter().collect()))
            }
        })
    }
}
