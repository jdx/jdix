//! JSON conversion shared by toJSON and structured derivation attributes.
//! Keep dependency contexts outside the JSON, including in nested values.
use super::to_chars;
use crate::eval::builtins::Coercion;
use crate::eval::context::contextual;
use crate::eval::{Context, Eval, Head, Id, MAX_DATA_DEPTH, StringBuffer};
use crate::{Error, Result};
use serde_json::{Map, Number, Value};
use std::fmt::Write;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn encode_json(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let value = self.force(arg, depth)?;
        let mut context = Context::new();
        let json = self.structured_value(value, &mut context, depth, 0)?;
        let text = encode_value(&json);
        self.count_text(text.len())?;
        Ok(contextual(text.into(), context))
    }

    fn json_string(
        &mut self,
        value: Head<'a>,
        context: &mut Context,
        depth: usize,
        mode: Coercion,
    ) -> Result<Value> {
        let mut buffer = StringBuffer::default();
        self.stringify(value, &mut buffer, &mut Vec::new(), depth + 1, mode)?;
        let (text, buf_context) = buffer.into_text()?;
        self.charge(text.len().saturating_mul(8))?;
        self.merge_context(context, &buf_context)?;
        Ok(Value::String(text))
    }

    pub(in crate::eval) fn structured_value(
        &mut self,
        value: Head<'a>,
        context: &mut Context,
        depth: usize,
        level: usize,
    ) -> Result<Value> {
        if depth >= self.depth_limit || level >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        self.charge(512)?;
        match value {
            Head::Null => Ok(Value::Null),
            Head::Bool(b) => Ok(Value::Bool(b)),
            Head::Int(n) => Ok(n.into()),
            Head::String(crate::eval::Plain { text: ref s, .. })
            | Head::ContextString(ref s, _) => {
                self.charge(s.len().saturating_mul(16))?;
                if let Head::ContextString(_, deps) = &value {
                    self.merge_context(context, deps)?;
                }
                Ok(Value::String(s.to_string()))
            }
            Head::ByteString(..) => Err(Error::Unsupported("non-UTF-8 string")),
            Head::Path(_) => self.json_string(value, context, depth, Coercion::StringOnly),
            Head::List(items) => {
                let mut array = Vec::new();
                for &id in items.iter() {
                    let item = self.force(id, depth)?;
                    array.push(self.structured_value(item, context, depth + 1, level + 1)?);
                }
                Ok(Value::Array(array))
            }
            Head::Set(fields) => {
                if self.lookup(&fields, "__toString")?.is_some() {
                    // A hook coerces its result to text without copying a
                    // returned path. Plain path values and outPath below
                    // instead use the copied store identity.
                    return self.json_string(Head::Set(fields), context, depth, Coercion::PathName);
                }
                if let Some(id) = self.lookup(&fields, "outPath")? {
                    let output = self.force(id, depth)?;
                    return self.structured_value(output, context, depth + 1, level + 1);
                }
                let mut map = Map::new();
                for (key, id) in self.observed(&fields)? {
                    self.charge(key.len().saturating_mul(16))?;
                    let key = key.try_str()?;
                    let item = self.force(*id, depth)?;
                    map.insert(
                        key.to_owned(),
                        self.structured_value(item, context, depth + 1, level + 1)?,
                    );
                }
                Ok(Value::Object(map))
            }
            Head::Float(n) => Number::from_f64(n)
                .map(Value::Number)
                .ok_or(Error::Unsupported("JSON float formatting")),
            _ => Err(Error::Type("JSON-compatible value")),
        }
    }
}

pub(in crate::eval) fn encode_object(map: &Map<String, Value>) -> String {
    let mut out = String::new();
    write_object(&mut out, map);
    out
}

fn encode_value(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => write_number(out, n),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => write_object(out, map),
    }
}

fn write_object(out: &mut String, map: &Map<String, Value>) {
    out.push('{');
    if map.keys().is_sorted() {
        for (i, (key, item)) in map.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_string(out, key);
            out.push(':');
            write_value(out, item);
        }
    } else {
        let mut entries: Vec<_> = map.iter().collect();
        entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        for (i, (key, item)) in entries.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_string(out, key);
            out.push(':');
            write_value(out, item);
        }
    }
    out.push('}');
}

fn write_number(out: &mut String, n: &Number) {
    if let Some(i) = n.as_i64() {
        let _ = write!(out, "{i}");
    } else if let Some(u) = n.as_u64() {
        let _ = write!(out, "{u}");
    } else if let Some(f) = n.as_f64() {
        to_chars::write_float(out, f);
    } else {
        out.push_str("null");
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
