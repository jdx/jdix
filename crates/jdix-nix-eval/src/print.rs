//! A forced Nix value for display, as `nix eval` prints it.
//!
//! [Printed] keeps what plain [crate::Value] data drops: floats, paths,
//! derivations, functions and shared sets. Functions stay inside the
//! evaluator. Only their names and positions are described here.
use std::collections::BTreeMap;
use std::fmt::{self, Write};

/// What a value is forced for: `nix eval` with no flag, `--json` or `--raw`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Output {
    /// Force everything except the inside of a derivation.
    #[default]
    Display,
    /// Force what the JSON needs. A set with `__toString` becomes the
    /// string that function returns, and one with `outPath` becomes that
    /// value. The other fields of such a set are never forced.
    Json,
    /// Coerce to a string as `--raw` does: a string, the result of
    /// `__toString`, or `outPath`. A value that cannot be coerced is
    /// described for the error without forcing anything more.
    Raw,
}

/// A deeply forced value, except that a derivation is never entered.
///
/// Attribute sets and lists that are not empty are numbered in the order
/// they are printed: depth first, attributes in name order and list items in
/// order, counting each one when it starts and never descending into a
/// [Printed::Repeated] marker. The first one, often the root, is number 0.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Printed {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    /// A path as Nix displays it, without copying it to a store.
    Path(String),
    /// Names in byte order.
    Attrs(BTreeMap<String, Printed>),
    List(Vec<Printed>),
    /// A set whose `type` is `"derivation"`. Logical store paths, which
    /// grant no access to a store. `None` when the set has no such field.
    Derivation {
        drv_path: Option<String>,
        out_path: Option<String>,
    },
    /// A function written in Nix. `name` is the binding that directly
    /// defines it, and `position` its start as `<file>:<line>:<column>`.
    /// An expression string is the file `«string»`.
    Lambda {
        name: Option<String>,
        position: Option<String>,
    },
    /// A built-in function or a partial application of one.
    PrimOp,
    /// A set or list printed earlier in the same value, by its number.
    /// The second use of a shared value, including a cycle back to an
    /// enclosing one, prints as `«repeated»`.
    Repeated(usize),
    /// A value [Output::Raw] did not force, printed as `«thunk»`.
    Thunk,
    /// A value inside a set or list that failed to evaluate in
    /// [Output::Display] mode, printed as `«error: <message>»`.
    Error(String),
}

/// A value that `nix eval --json` or `--raw` cannot output. The message is
/// the final line of upstream's error, such as `cannot convert a function
/// to JSON`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError(pub String);

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RenderError {}

/// Upstream's syntax on one line, such as `{ a = 1; b = [ true null "x" ]; }`.
impl fmt::Display for Printed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(n) => write!(f, "{n}"),
            Self::Float(n) => f.write_str(&general_float(*n)),
            Self::String(text) => write_string(f, text),
            Self::Path(path) => f.write_str(path),
            Self::Attrs(attrs) if attrs.is_empty() => f.write_str("{ }"),
            Self::Attrs(attrs) => {
                f.write_str("{ ")?;
                for (name, value) in attrs {
                    write_name(f, name)?;
                    write!(f, " = {value}; ")?;
                }
                f.write_char('}')
            }
            Self::List(items) if items.is_empty() => f.write_str("[ ]"),
            Self::List(items) => {
                f.write_str("[ ")?;
                for item in items {
                    write!(f, "{item} ")?;
                }
                f.write_char(']')
            }
            Self::Derivation { drv_path, .. } => {
                write!(f, "«derivation {}»", drv_path.as_deref().unwrap_or("???"))
            }
            Self::Lambda { name, position } => {
                f.write_str("«lambda")?;
                if let Some(name) = name {
                    f.write_char(' ')?;
                    write_name(f, name)?;
                }
                if let Some(position) = position {
                    write!(f, " @ {position}")?;
                }
                f.write_char('»')
            }
            Self::PrimOp => f.write_str("«primop»"),
            Self::Repeated(_) => f.write_str("«repeated»"),
            Self::Thunk => f.write_str("«thunk»"),
            Self::Error(message) => write!(f, "«error: {message}»"),
        }
    }
}

impl Printed {
    /// The compact JSON `nix eval --json` prints. A derivation or another
    /// set with `outPath` becomes that value. Floats keep a decimal point or
    /// an exponent, such as `100000000.0` and `1e-07`. A repeated value is
    /// written out again. Functions, paths (which Nix would copy to the
    /// store) and sets with `__toString` (which Nix would call) fail.
    pub fn to_json(&self) -> Result<String, RenderError> {
        let containers = self.containers();
        let mut out = String::new();
        self.json(&containers, &mut out)?;
        Ok(out)
    }

    /// The text `nix eval --raw` prints, without a trailing newline: a
    /// string, a derivation's `outPath`, or the `outPath` of another set.
    /// Other values fail with upstream's coercion message, such as
    /// `cannot coerce an integer to a string: 42`. A path fails because
    /// Nix would copy it to the store.
    pub fn to_raw(&self) -> Result<String, RenderError> {
        self.raw(&self.containers())
    }

    // Neither this nor [Self::json] recurses: what a repeated value names can
    // hold another one, so together they go deeper than the value is nested.
    fn raw<'p>(&'p self, containers: &[&'p Self]) -> Result<String, RenderError> {
        let mut value = self;
        let mut open = Vec::new();
        loop {
            value = match value {
                Self::String(text) => return Ok(text.clone()),
                Self::Derivation {
                    out_path: Some(path),
                    ..
                } => return Ok(path.clone()),
                Self::Repeated(index) => {
                    let target = Self::target(*index, containers)?;
                    not_open(target, open.iter().copied())?;
                    target
                }
                Self::Attrs(attrs) if attrs.contains_key("__toString") => {
                    return Err(unsupported_hook());
                }
                Self::Attrs(attrs) if attrs.contains_key("outPath") => {
                    open.push(value);
                    &attrs["outPath"]
                }
                Self::Path(_) => {
                    return Err(RenderError(
                        "printing a path as raw output would copy it to the store, which is unsupported"
                            .into(),
                    ));
                }
                Self::Error(message) => return Err(RenderError(message.clone())),
                other => {
                    return Err(RenderError(format!(
                        "cannot coerce {} to a string: {other}",
                        other.type_name()
                    )));
                }
            };
        }
    }

    // Upstream's description of a value's type in error messages.
    fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "a Boolean",
            Self::Int(_) => "an integer",
            Self::Float(_) => "a float",
            Self::String(_) => "a string",
            Self::Path(_) => "a path",
            Self::Attrs(_) | Self::Derivation { .. } | Self::Repeated(_) => "a set",
            Self::List(_) => "a list",
            Self::Lambda { .. } => "a function",
            Self::PrimOp => "a built-in function",
            Self::Thunk => "a thunk",
            Self::Error(_) => "an error",
        }
    }

    // Each numbered set and list, in the order Repeated refers to them.
    fn containers(&self) -> Vec<&Self> {
        fn visit<'p>(value: &'p Printed, out: &mut Vec<&'p Printed>) {
            match value {
                Printed::Attrs(attrs) if !attrs.is_empty() => {
                    out.push(value);
                    attrs.values().for_each(|v| visit(v, out));
                }
                Printed::List(items) if !items.is_empty() => {
                    out.push(value);
                    items.iter().for_each(|v| visit(v, out));
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        visit(self, &mut out);
        out
    }

    // The container a Repeated marker names.
    fn target<'p>(index: usize, containers: &[&'p Self]) -> Result<&'p Self, RenderError> {
        let target = containers.get(index).copied();
        target.ok_or_else(|| RenderError("invalid repeated value".into()))
    }

    fn json<'p>(&'p self, containers: &[&'p Self], out: &mut String) -> Result<(), RenderError> {
        let mut open: Vec<Open<'p>> = Vec::new();
        let mut value = self;
        loop {
            // A container opens here, and its members follow below.
            match value {
                Self::Null => out.push_str("null"),
                Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                Self::Int(n) => out.push_str(&n.to_string()),
                Self::Float(n) => out.push_str(&json_float(*n)),
                Self::String(text) => json_string(out, text),
                Self::Path(_) => {
                    return Err(RenderError(
                        "converting a path to JSON would copy it to the store, which is unsupported"
                            .into(),
                    ));
                }
                Self::Derivation {
                    out_path: Some(path),
                    ..
                } => json_string(out, path),
                Self::Derivation { out_path: None, .. } => {
                    return Err(RenderError("derivation without an outPath".into()));
                }
                Self::Lambda { .. } | Self::PrimOp => {
                    return Err(RenderError("cannot convert a function to JSON".into()));
                }
                Self::Thunk => return Err(RenderError("cannot convert a thunk to JSON".into())),
                Self::Error(message) => return Err(RenderError(message.clone())),
                Self::Repeated(index) => {
                    let target = Self::target(*index, containers)?;
                    not_open(target, open.iter().map(|open| open.value))?;
                    value = target;
                    continue;
                }
                Self::Attrs(attrs) => {
                    if attrs.contains_key("__toString") {
                        return Err(unsupported_hook());
                    }
                    let rest = if let Some(path) = attrs.get("outPath") {
                        Rest::Path(Some(path))
                    } else {
                        out.push('{');
                        Rest::Attrs(attrs.iter())
                    };
                    let first = true;
                    open.push(Open { value, rest, first });
                }
                Self::List(items) => {
                    out.push('[');
                    let rest = Rest::List(items.iter());
                    let first = true;
                    open.push(Open { value, rest, first });
                }
            }
            // The next member of the innermost container that has one left.
            value = loop {
                let Some(last) = open.last_mut() else {
                    return Ok(());
                };
                if let Some(next) = last.next(out) {
                    break next;
                }
                open.pop();
            };
        }
    }
}

/// A set or list that JSON is being written for.
struct Open<'p> {
    value: &'p Printed,
    rest: Rest<'p>,
    first: bool,
}

enum Rest<'p> {
    /// The `outPath` that stands for the whole set.
    Path(Option<&'p Printed>),
    Attrs(std::collections::btree_map::Iter<'p, String, Printed>),
    List(std::slice::Iter<'p, Printed>),
}

impl<'p> Open<'p> {
    /// The next member, after what comes before it, or `None` after the end.
    fn next(&mut self, out: &mut String) -> Option<&'p Printed> {
        let comma = if std::mem::take(&mut self.first) {
            ""
        } else {
            ","
        };
        match &mut self.rest {
            Rest::Path(path) => path.take(),
            Rest::Attrs(attrs) => {
                let Some((name, value)) = attrs.next() else {
                    out.push('}');
                    return None;
                };
                out.push_str(comma);
                json_string(out, name);
                out.push(':');
                Some(value)
            }
            Rest::List(items) => {
                let Some(item) = items.next() else {
                    out.push(']');
                    return None;
                };
                out.push_str(comma);
                Some(item)
            }
        }
    }
}

// A cycle back to an enclosing value has no finite conversion.
fn not_open<'p>(
    target: &Printed,
    mut open: impl Iterator<Item = &'p Printed>,
) -> Result<(), RenderError> {
    if open.any(|value| std::ptr::eq(value, target)) {
        return Err(RenderError("infinite recursion encountered".into()));
    }
    Ok(())
}

fn unsupported_hook() -> RenderError {
    RenderError("converting a set with __toString is unsupported".into())
}

// Quote a name unless it is a plain identifier that is not a keyword.
fn write_name(f: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    let mut bytes = name.bytes();
    let plain = bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_'-".contains(&b))
        && !matches!(
            name,
            "assert" | "else" | "if" | "in" | "inherit" | "let" | "rec" | "then" | "with"
        );
    if plain {
        f.write_str(name)
    } else {
        write_string(f, name)
    }
}

// Escape quotes, backslashes, `${` and the three control characters Nix
// writes symbolically. Every other byte is written as is.
fn write_string(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_char('"')?;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            '$' if chars.peek() == Some(&'{') => f.write_str("\\$")?,
            c => f.write_char(c)?,
        }
    }
    f.write_char('"')
}

/// A float as C's `%g` prints it: six significant digits, without
/// trailing zeros, in exponent form below 1e-4 or from 1e6 on.
fn general_float(n: f64) -> String {
    if n.is_nan() {
        return if n.is_sign_negative() { "-nan" } else { "nan" }.into();
    }
    if n.is_infinite() {
        return if n < 0.0 { "-inf" } else { "inf" }.into();
    }
    if n == 0.0 {
        return if n.is_sign_negative() { "-0" } else { "0" }.into();
    }
    // The exponent after rounding to six significant digits decides the form.
    let scientific = format!("{n:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!(
            "{}e{sign}{:02}",
            trim_fraction(mantissa),
            exponent.unsigned_abs()
        );
    }
    let fixed = format!("{n:.*}", (5 - exponent) as usize);
    trim_fraction(&fixed).to_owned()
}

fn trim_fraction(text: &str) -> &str {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    }
}

/// The Grisu2 decimal digits and layout of the JSON library Nix uses: fixed
/// notation with at least one fractional digit for decimal exponents from -4
/// to 15, and otherwise `d.ddde±XX`.
fn json_float(n: f64) -> String {
    if !n.is_finite() {
        return "null".into();
    }
    let mut out = String::new();
    crate::eval::json::to_chars::write_float(&mut out, n);
    out
}

// JSON escapes for quotes, backslashes and control characters. Other text,
// including non-ASCII, is written as is.
fn json_string(out: &mut String, text: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_match_c_general_and_json_layouts() {
        for (n, general, json) in [
            (1.0 / 3.0, "0.333333", "0.3333333333333333"),
            (1.5, "1.5", "1.5"),
            (100000000.0, "1e+08", "100000000.0"),
            (1.0e-7, "1e-07", "1e-07"),
            (2.0, "2", "2.0"),
            (0.1, "0.1", "0.1"),
            (-2.5e-5, "-2.5e-05", "-2.5e-05"),
            (999999.5, "1e+06", "999999.5"),
            (123456.0, "123456", "123456.0"),
            (0.0001, "0.0001", "0.0001"),
            (1.0e15, "1e+15", "1e+15"),
            (1.0e14, "1e+14", "100000000000000.0"),
            (-0.077563, "-0.077563", "-0.07756299999999999"),
            (-0.0, "-0", "-0.0"),
        ] {
            assert_eq!(general_float(n), general, "{n}");
            assert_eq!(json_float(n), json, "{n}");
        }
    }
}
