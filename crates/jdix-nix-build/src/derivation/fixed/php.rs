//! JSON values as PHP decodes them to arrays and encodes them again.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

/// A JSON value whose objects keep their order.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Null,
    Bool(bool),
    Integer(i64),
    /// A number with a fraction or an exponent, or one that is out of range for
    /// an integer.
    Float(f64),
    String(String),
    List(Vec<Value>),
    Object(Object),
}

/// An object without duplicate keys.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Object(Vec<(String, Value)>);

impl Object {
    /// Append a key that is not there yet.
    pub(super) fn push(&mut self, key: &str, value: impl Into<Value>) {
        self.0.push((key.to_owned(), value.into()));
    }

    /// PHP's `$object[$key] ?? null`.
    pub(super) fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
            .filter(|value| **value != Value::Null)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// Whether PHP decodes this object to the same array as a list.
    fn is_list(&self) -> bool {
        self.0
            .iter()
            .enumerate()
            .all(|(index, (key, _))| *key == index.to_string())
    }
}

impl FromIterator<(String, Value)> for Object {
    /// The keys must be different.
    fn from_iter<T: IntoIterator<Item = (String, Value)>>(entries: T) -> Self {
        Self(entries.into_iter().collect())
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::String(text.to_owned())
    }
}

impl From<Object> for Value {
    fn from(object: Object) -> Self {
        Self::Object(object)
    }
}

impl From<Vec<Value>> for Value {
    fn from(items: Vec<Value>) -> Self {
        Self::List(items)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl Value {
    pub(super) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn as_object(&self) -> Option<&Object> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    pub(super) fn is_array(&self) -> bool {
        matches!(self, Self::List(_) | Self::Object(_))
    }

    /// PHP's `empty()`.
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Bool(value) => !value,
            Self::Integer(value) => *value == 0,
            Self::Float(value) => *value == 0.0,
            Self::String(text) => text.is_empty() || text == "0",
            Self::List(items) => items.is_empty(),
            Self::Object(object) => object.0.is_empty(),
        }
    }

    /// `json_encode` with `JSON_PRETTY_PRINT`, `JSON_UNESCAPED_SLASHES` and
    /// `JSON_UNESCAPED_UNICODE`.
    pub(super) fn to_json(&self) -> String {
        let mut text = String::new();
        self.write_json(&mut text, 0);
        text
    }

    fn write_json(&self, text: &mut String, level: usize) {
        match self {
            Self::Null => text.push_str("null"),
            Self::Bool(value) => text.push_str(if *value { "true" } else { "false" }),
            Self::Integer(value) => text.push_str(&value.to_string()),
            Self::Float(value) => write_json_float(text, *value),
            Self::String(value) => write_json_string(text, value),
            Self::List(items) => {
                let items = items.iter().map(|item| (None, item));
                write_json_items(text, level, ['[', ']'], items);
            }
            Self::Object(object) => {
                let keys = !object.is_list();
                let brackets = if keys { ['{', '}'] } else { ['[', ']'] };
                let items = object
                    .iter()
                    .map(|(key, value)| (keys.then_some(key), value));
                write_json_items(text, level, brackets, items);
            }
        }
    }
}

fn write_json_items<'a>(
    text: &mut String,
    level: usize,
    [open, close]: [char; 2],
    items: impl Iterator<Item = (Option<&'a str>, &'a Value)>,
) {
    text.push(open);
    let mut empty = true;
    for (key, value) in items {
        if !empty {
            text.push(',');
        }
        empty = false;
        text.push('\n');
        text.push_str(&"    ".repeat(level + 1));
        if let Some(key) = key {
            write_json_string(text, key);
            text.push_str(": ");
        }
        value.write_json(text, level + 1);
    }
    if !empty {
        text.push('\n');
        text.push_str(&"    ".repeat(level));
    }
    text.push(close);
}

/// `json_encode` of a float with a `serialize_precision` of -1, PHP's default:
/// the fewest digits that tell it from other floats, and an exponent only for
/// long numbers.
fn write_json_float(text: &mut String, value: f64) {
    let scientific = format!("{value:e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or_default();
    if (-4..17).contains(&exponent) {
        // Without an exponent, `Display` writes all digits.
        text.push_str(&value.to_string());
        return;
    }
    text.push_str(digits);
    if !digits.contains('.') {
        text.push_str(".0");
    }
    text.push_str(&format!("e{exponent:+}"));
}

fn write_json_string(text: &mut String, value: &str) {
    text.push('"');
    for c in value.chars() {
        match c {
            '"' => text.push_str("\\\""),
            '\\' => text.push_str("\\\\"),
            '\u{8}' => text.push_str("\\b"),
            '\u{c}' => text.push_str("\\f"),
            '\n' => text.push_str("\\n"),
            '\r' => text.push_str("\\r"),
            '\t' => text.push_str("\\t"),
            '\0'..='\u{1f}' | '\u{2028}' | '\u{2029}' => {
                text.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => text.push(c),
        }
    }
    text.push('"');
}

/// `var_export` of a string without NUL bytes.
pub(super) fn export_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The order of `sort($list, SORT_NATURAL)` for versions: runs of digits
/// compare as numbers.
pub(super) fn natural_order(left: &str, right: &str) -> Ordering {
    let (mut left, mut right) = (left, right);
    loop {
        let (Some(a), Some(b)) = (left.chars().next(), right.chars().next()) else {
            return left.len().cmp(&right.len());
        };
        if a.is_ascii_digit() && b.is_ascii_digit() {
            let number = |text: &str| {
                text.find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(text.len())
            };
            let (a, rest_a) = left.split_at(number(left));
            let (b, rest_b) = right.split_at(number(right));
            let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
            match a.len().cmp(&b.len()).then_with(|| a.cmp(b)) {
                Ordering::Equal => (left, right) = (rest_a, rest_b),
                order => return order,
            }
        } else if a == b {
            (left, right) = (&left[a.len_utf8()..], &right[b.len_utf8()..]);
        } else {
            return a.cmp(&b);
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Value;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Integer(value))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
                Ok(i64::try_from(value).map_or(Value::Float(value as f64), Value::Integer))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(Value::Float(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_string<E>(self, value: String) -> Result<Value, E> {
                Ok(Value::String(value))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Value::List(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut object = Object::default();
                let mut keys = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    // A duplicate keeps the first position and the last value.
                    if let Some(index) = keys.get(&key) {
                        let entry: &mut (String, Value) = &mut object.0[*index];
                        entry.1 = value;
                    } else {
                        keys.insert(key.clone(), object.0.len());
                        object.0.push((key, value));
                    }
                }
                Ok(Value::Object(object))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(text: &str) -> String {
        serde_json::from_str::<Value>(text).unwrap().to_json()
    }

    #[test]
    fn encodes_like_php() {
        assert_eq!(
            encode(r#"{"b":{},"a":[1,"x\/y"],"b2":{"0":"x","1":null},"c":{"1":true},"a":[]}"#),
            r#"{
    "b": [],
    "a": [],
    "b2": [
        "x",
        null
    ],
    "c": {
        "1": true
    }
}"#
        );
        assert_eq!(
            encode(r#""\u00e9 \/ \" \\ \n \u0001 \u007f \u2028""#),
            "\"é / \\\" \\\\ \\n \\u0001 \u{7f} \\u2028\""
        );
    }

    /// What Composer 2.11.4 on PHP 8.3 writes to `installed.json` for numbers in
    /// a lockfile.
    #[test]
    fn encodes_numbers_like_php() {
        for (number, encoded) in [
            ("1.5", "1.5"),
            ("1.0", "1"),
            ("-0.0", "-0"),
            ("1e2", "100"),
            ("999999999999999.0", "999999999999999"),
            ("1e16", "10000000000000000"),
            ("1e17", "1.0e+17"),
            ("123456789012345678.0", "1.2345678901234568e+17"),
            ("0.00012", "0.00012"),
            ("0.0001", "0.0001"),
            ("0.00001", "1.0e-5"),
            ("0.0000123", "1.23e-5"),
            ("1e25", "1.0e+25"),
            ("1.5e300", "1.5e+300"),
            ("-2.5e-7", "-2.5e-7"),
            ("9223372036854775807", "9223372036854775807"),
            ("9223372036854775808", "9.223372036854776e+18"),
            ("18446744073709551616", "1.8446744073709552e+19"),
            ("0.30000000000000004", "0.30000000000000004"),
            ("3.14159265358979", "3.14159265358979"),
        ] {
            assert_eq!(encode(number), encoded, "{number}");
        }
    }

    #[test]
    fn exports_strings_and_orders_versions() {
        assert_eq!(export_string(r"a\b'c"), r"'a\\b\'c'");
        let mut versions = ["1.10", "1.9", "v1.0", "1.9.1", "1.0|2.0", "1.0"];
        versions.sort_by(|a, b| natural_order(a, b));
        assert_eq!(versions, ["1.0", "1.0|2.0", "1.9", "1.9.1", "1.10", "v1.0"]);
    }
}
