//! JSON conversion shared by toJSON and structured derivation attributes.
//! Keep dependency contexts outside the JSON, including in nested values.
use crate::eval::builtins::Coercion;
use crate::eval::context::contextual;
use crate::eval::{Context, Eval, Head, Id, MAX_DATA_DEPTH, StringBuffer};
use crate::{Error, Result};
use serde_json::Value;

impl<'a> Eval<'a> {
    pub(in crate::eval) fn encode_json(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let value = self.force(arg, depth)?;
        let mut context = Context::new();
        let json = self.structured_value(value, &mut context, depth, 0)?;
        let text = serde_json::to_string(&json).map_err(|_| Error::Unsupported("JSON encoding"))?;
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
                let mut map = serde_json::Map::new();
                for (key, id) in fields.iter() {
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
            Head::Float(n) if fixed_decimal(n) => Ok(Value::from(n)),
            Head::Float(_) => Err(Error::Unsupported("JSON float formatting")),
            _ => Err(Error::Type("JSON-compatible value")),
        }
    }
}

// Nix and serde_json can spell the same binary64 differently, even without
// an exponent. Restrict output to the common fixed-point range with up to
// 15 digits, at most two fractional. The scaled integer is then below 2^53.
// Check the exact round trip and serialize the original, including -0.0.
fn fixed_decimal(value: f64) -> bool {
    let scale = if value.abs() < 1e13 {
        100.0
    } else if value.abs() < 1e14 {
        10.0
    } else if value.abs() < 1e15 {
        1.0
    } else {
        return false;
    };
    (value * scale).round() / scale == value
}
