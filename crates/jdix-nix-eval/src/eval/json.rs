mod encode;
#[cfg(feature = "verified-sources")]
mod manifest;
pub(crate) mod to_chars;
pub(in crate::eval) use encode::encode_object;
#[cfg(feature = "verified-sources")]
pub(super) use manifest::Manifest;

use super::{Eval, Head, Id, MAX_DATA_DEPTH, Thunk};
use crate::{Error, Result};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(super) fn decode_json(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let text = self
            .force(arg, depth)?
            .plain_string("string argument to fromJSON")?;
        self.charge(text.len())?;
        #[cfg(feature = "verified-sources")]
        if let Some(value) = self.manifest.lookup(&text) {
            return Ok(value);
        }
        if text.len() > self.json_bytes {
            return Err(Error::Limit);
        }
        // Charge the original bytes before accepting one initial UTF-8 BOM.
        let document = text.strip_prefix('\u{feff}').unwrap_or(&text);
        self.json_value(document, 0)
    }

    fn json_value(&mut self, document: &str, depth: usize) -> Result<Head<'a>> {
        let bytes = self.integer_zeros(document)?;
        let mut parser = serde_json::Deserializer::from_slice(&bytes);
        let mut failure = Error::Type("valid JSON document");
        let value = Node {
            eval: self,
            failure: &mut failure,
            depth,
        }
        .deserialize(&mut parser)
        .and_then(|value| parser.end().map(|()| value));
        value.map_err(|_| failure)
    }

    // serde_json normally delivers -0 to visit_f64. Nix treats the literal
    // integer -0 as 0 but preserves the sign of floating-point -0.0. Handle
    // just the complete integer token before the distinction is lost.
    fn integer_zeros<'s>(&mut self, text: &'s str) -> Result<Cow<'s, [u8]>> {
        let bytes = text.as_bytes();
        let mut output = Cow::Borrowed(bytes);
        if !text.contains("-0") {
            return Ok(output);
        }
        self.charge(bytes.len())?;
        let mut in_string = false;
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => in_string = !in_string,
                b'\\' if in_string => i += 1,
                b'-' if !in_string
                    && bytes.get(i + 1) == Some(&b'0')
                    && (i == 0 || b"[,: \t\n\r".contains(&bytes[i - 1]))
                    && bytes.get(i + 2).is_none_or(|b| b"]}, \t\n\r".contains(b)) =>
                {
                    output.to_mut()[i] = b' ';
                }
                _ => {}
            }
            i += 1;
        }
        Ok(output)
    }
}

// Decode directly into the evaluator arena. A temporary JSON tree would
// allocate before charging work and discard earlier duplicate values.
struct Node<'e, 'a> {
    eval: &'e mut Eval<'a>,
    failure: &'e mut Error,
    depth: usize,
}

impl<'a> Node<'_, 'a> {
    fn child(&mut self) -> Node<'_, 'a> {
        Node {
            eval: self.eval,
            failure: self.failure,
            depth: self.depth + 1,
        }
    }

    // Preserve evaluator errors across serde's generic error boundary.
    fn fail<E: de::Error>(&mut self, error: Error) -> E {
        *self.failure = error;
        E::custom("unsupported JSON data")
    }

    fn charge<E: de::Error>(&mut self, amount: usize) -> std::result::Result<(), E> {
        self.eval.charge(amount).map_err(|e| self.fail(e))
    }

    fn count_text<E: de::Error>(&mut self, bytes: usize) -> std::result::Result<(), E> {
        self.eval.count_text(bytes).map_err(|e| self.fail(e))
    }
}

impl<'de, 'a> DeserializeSeed<'de> for Node<'_, 'a> {
    type Value = Head<'a>;

    fn deserialize<D: Deserializer<'de>>(
        mut self,
        d: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        if self.depth >= MAX_DATA_DEPTH {
            return Err(self.fail(Error::Limit));
        }
        self.charge(128)?;
        d.deserialize_any(self)
    }
}

impl<'de, 'a> Visitor<'de> for Node<'_, 'a> {
    type Value = Head<'a>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("plain JSON data")
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(Head::Null)
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
        Ok(Head::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
        Ok(Head::Int(value))
    }

    fn visit_u64<E: de::Error>(mut self, value: u64) -> std::result::Result<Self::Value, E> {
        i64::try_from(value)
            .map(Head::Int)
            .map_err(|_| self.fail(Error::Overflow))
    }

    fn visit_f64<E: de::Error>(mut self, value: f64) -> std::result::Result<Self::Value, E> {
        if !value.is_finite() {
            return Err(self.fail(Error::Unsupported("non-finite JSON number")));
        }
        Ok(Head::Float(value))
    }

    fn visit_str<E: de::Error>(mut self, text: &str) -> std::result::Result<Self::Value, E> {
        self.charge(text.len())?;
        self.count_text(text.len())?;
        if text.contains('\0') {
            return Err(self.fail(Error::Unsupported("NUL in JSON string")));
        }
        Ok(Head::String(text.into()))
    }

    fn visit_seq<S: SeqAccess<'de>>(
        mut self,
        mut items: S,
    ) -> std::result::Result<Self::Value, S::Error> {
        let mut ids = Vec::new();
        while let Some(value) = items.next_element_seed(self.child())? {
            ids.push(self.eval.push(Thunk::Done(value)));
        }
        Ok(self.eval.list(ids))
    }

    fn visit_map<M: MapAccess<'de>>(
        mut self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        let mut fields = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            self.eval
                .charge_insert(&key, fields.len())
                .map_err(|e| self.fail(e))?;
            self.count_text(key.len())?;
            if key.contains('\0') {
                return Err(self.fail(Error::Unsupported("NUL in JSON key")));
            }
            // With arbitrary_precision enabled by another crate, serde_json
            // represents non-integer numbers as single-field maps.
            if key == "$serde_json::private::Number" {
                return Err(self.fail(Error::Unsupported("reserved JSON number key")));
            }
            let value = map.next_value_seed(self.child())?;
            fields.insert(key.into(), self.eval.push(Thunk::Done(value)));
        }
        Ok(Head::Set(Rc::new(fields.into_iter().collect())))
    }
}
