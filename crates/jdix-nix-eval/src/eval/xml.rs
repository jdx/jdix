//! Nix XML for data values. Attribute sets are traversed literally, even
//! when they have an outPath. Dependency context stays outside the XML.
use super::{Eval, Head, Id, MAX_DATA_DEPTH, StringBuffer};
use crate::{Error, Result};

const MAX_XML: usize = 16 << 20;

#[derive(Default)]
struct Xml {
    buffer: StringBuffer,
    indent: usize,
}

impl Xml {
    fn push(&mut self, text: &str) -> Result<()> {
        if text.len() > MAX_XML - self.buffer.text.len() {
            return Err(Error::Limit);
        }
        self.buffer.text.push_str(text);
        Ok(())
    }

    fn start(&mut self, tag: &str) -> Result<()> {
        for _ in 0..self.indent {
            self.push("  ")?;
        }
        self.push("<")?;
        self.push(tag)
    }

    fn open(&mut self, tag: &str) -> Result<()> {
        self.start(tag)?;
        self.indent += 1;
        self.push(">\n")
    }

    fn close(&mut self, tag: &str) -> Result<()> {
        self.indent -= 1;
        self.start("/")?;
        self.push(tag)?;
        self.push(">\n")
    }

    fn escaped(&mut self, text: &str) -> Result<()> {
        let mut start = 0;
        for (i, byte) in text.bytes().enumerate() {
            let entity = match byte {
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'&' => "&amp;",
                b'"' => "&quot;",
                b'\n' => "&#xA;",
                _ => continue,
            };
            self.push(&text[start..i])?;
            self.push(entity)?;
            start = i + 1;
        }
        self.push(&text[start..])
    }

    fn scalar(&mut self, tag: &str, text: &str) -> Result<()> {
        self.start(tag)?;
        self.push(" value=\"")?;
        self.escaped(text)?;
        self.push("\" />\n")
    }
}

impl<'a> Eval<'a> {
    pub(super) fn encode_xml(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let mut xml = Xml::default();
        xml.push("<?xml version='1.0' encoding='utf-8'?>\n")?;
        xml.open("expr")?;
        self.xml_value(arg, &mut xml, depth, 0)?;
        xml.close("expr")?;
        Ok(xml.buffer.finish())
    }

    fn xml_value(&mut self, id: Id, xml: &mut Xml, depth: usize, level: usize) -> Result<()> {
        if depth >= self.depth_limit || level >= MAX_DATA_DEPTH {
            return Err(Error::Limit);
        }
        // Charge tag overhead and indentation ahead of writing. Text and
        // attribute names can expand to six bytes per input byte.
        self.charge(512 + 8 * xml.indent)?;
        match self.force(id, depth)? {
            Head::Null => xml.start("null />\n"),
            Head::Bool(b) => xml.scalar("bool", if b { "true" } else { "false" }),
            Head::Int(n) => xml.scalar("int", &n.to_string()),
            Head::Float(n) => xml.scalar("float", &float(n)?),
            Head::String(text) => {
                self.charge(text.len().saturating_mul(16))?;
                xml.scalar("string", &text)
            }
            Head::ContextString(text, context) => {
                self.charge(text.len().saturating_mul(16))?;
                self.merge_context(&mut xml.buffer.context, &context)?;
                xml.scalar("string", &text)
            }
            Head::ByteString(..) => Err(Error::Unsupported("non-UTF-8 string")),
            #[cfg(feature = "verified-sources")]
            value @ (Head::Path(_) | Head::LexicalPath(..)) => {
                // XML displays the original path without copying it to the store.
                let mut path = StringBuffer::default();
                self.stringify(
                    value,
                    &mut path,
                    &mut Vec::new(),
                    depth + 1,
                    super::builtins::Coercion::PathName,
                )?;
                self.charge(path.text.len().saturating_mul(16))?;
                xml.scalar("path", &path.text)
            }
            Head::List(items) => {
                xml.open("list")?;
                for &item in items.iter() {
                    self.xml_value(item, xml, depth + 1, level + 1)?;
                }
                xml.close("list")
            }
            Head::Set(fields) => {
                // Nix has a distinct format and repetition rules for derivations.
                if let Some(kind) = self.lookup(&fields, "type")?
                    && matches!(self.force(kind, depth)?.without_context(), Head::String(s) if s.as_ref() == "derivation")
                {
                    return Err(Error::Unsupported("derivation in toXML"));
                }
                xml.open("attrs")?;
                for (name, item) in self.observed(&fields)? {
                    self.charge(256 + 8 * xml.indent)?;
                    self.charge(name.len().saturating_mul(16))?;
                    let name = name.try_str()?;
                    xml.start("attr name=\"")?;
                    xml.escaped(name)?;
                    xml.push("\">\n")?;
                    xml.indent += 1;
                    self.xml_value(*item, xml, depth + 1, level + 1)?;
                    xml.close("attr")?;
                }
                xml.close("attrs")
            }
            _ => Err(Error::Unsupported("non-data value in toXML")),
        }
    }
}

// Nix uses six significant digits. The rounded exponent determines the
// notation, including when rounding carries into a new power of ten.
fn float(n: f64) -> Result<String> {
    let scientific = format!("{n:.5e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .ok_or(Error::Unsupported("non-finite XML float"))?;
    let exponent: i32 = exponent
        .parse()
        .map_err(|_| Error::Unsupported("XML float exponent"))?;
    let trim = |s: &str| s.trim_end_matches('0').trim_end_matches('.').to_owned();
    if !(-4..6).contains(&exponent) {
        return Ok(format!("{}e{exponent:+03}", trim(mantissa)));
    }
    let places = (5 - exponent) as usize;
    let fixed = format!("{n:.places$}");
    Ok(if places == 0 { fixed } else { trim(&fixed) })
}

#[test]
fn output_bound_applies_to_expanded_entities() {
    let mut xml = Xml::default();
    xml.buffer.text = " ".repeat(MAX_XML - 6);
    xml.escaped("\"").unwrap();
    assert_eq!(xml.buffer.text.len(), MAX_XML);
    assert_eq!(xml.escaped("&"), Err(Error::Limit));
    assert_eq!(xml.buffer.text.len(), MAX_XML);
}
