//! Structured derivations store typed attributes in one compact JSON value.
//! Keep dependency contexts outside the JSON, including in nested values.
use crate::eval::{Context, Eval, Head, MAX_DATA_DEPTH};
use crate::{Error, Result};
use serde_json::Value;

impl<'a> Eval<'a> {
    pub(super) fn structured_value(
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
            Head::String(ref s) | Head::ContextString(ref s, _) => {
                self.charge(s.len().saturating_mul(16))?;
                if let Head::ContextString(_, deps) = &value {
                    self.merge_context(context, deps)?;
                }
                Ok(Value::String(s.to_string()))
            }
            Head::Path(_) => Ok(Value::String(self.lower_string(value, context, depth)?)),
            Head::List(items) => {
                let mut array = Vec::new();
                for &id in items.iter() {
                    let item = self.force(id, depth)?;
                    array.push(self.structured_value(item, context, depth + 1, level + 1)?);
                }
                Ok(Value::Array(array))
            }
            Head::Set(fields) => {
                // The Nix JSON conversion can call user-defined functions.
                // Reject those until their return type and context are handled.
                if self.lookup(&fields, "__toString")?.is_some() {
                    return Err(Error::Unsupported("structured __toString"));
                }
                if let Some(id) = self.lookup(&fields, "outPath")? {
                    let output = self.force(id, depth)?;
                    return self.structured_value(output, context, depth + 1, level + 1);
                }
                let mut map = serde_json::Map::new();
                for (key, id) in fields.iter() {
                    self.charge(key.len().saturating_mul(16))?;
                    let item = self.force(*id, depth)?;
                    map.insert(
                        key.to_string(),
                        self.structured_value(item, context, depth + 1, level + 1)?,
                    );
                }
                Ok(Value::Object(map))
            }
            _ => Err(Error::Unsupported("structured derivation value")),
        }
    }
}
