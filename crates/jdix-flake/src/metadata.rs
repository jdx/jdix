//! Store-object metadata from the signed narinfos a substitution verified
//! and kept, as `path-info` reports it.
use crate::Result;
use crate::realise::{Runtime, Session};
use base64::Engine as _;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const STORE: &str = "/nix/store/";

#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub deriver: Option<String>,
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    pub signatures: Vec<String>,
    pub registration: u64,
}

/// Nix's base32 alphabet, least significant digit last.
fn nix32_decode(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let len = text.len() * 5 / 8;
    let mut out = vec![0u8; len];
    for (n, c) in text.bytes().rev().enumerate() {
        let digit = ALPHABET.iter().position(|&a| a == c)? as u16;
        let bit = n * 5;
        let (i, j) = (bit / 8, bit % 8);
        if i < len {
            out[i] |= (digit << j) as u8;
        }
        if j > 3 {
            let carry = (digit >> (8 - j)) as u8;
            if i + 1 < len {
                out[i + 1] |= carry;
            } else if carry != 0 {
                return None;
            }
        }
    }
    Some(out)
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() || !text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let s = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(out)
}

/// `sha256:<nix32>` or `sha256:<hex>` to `sha256-<base64>`.
pub fn sri(hash: &str) -> String {
    match hash.split_once(':') {
        Some((algo, digest)) => {
            let hex_len = match algo {
                "sha256" => Some(64),
                "sha512" => Some(128),
                "sha1" => Some(40),
                "md5" => Some(32),
                _ => None,
            };
            let decoded = if hex_len == Some(digest.len()) {
                hex_decode(digest)
            } else {
                nix32_decode(digest)
            };
            match decoded {
                Some(bytes) => format!(
                    "{algo}-{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                ),
                None => hash.to_owned(),
            }
        }
        None => hash.to_owned(),
    }
}

pub fn parse_narinfo(text: &str, registration: u64) -> Option<(String, Info)> {
    let mut fields = BTreeMap::new();
    let mut signatures = Vec::new();
    for line in text.lines() {
        let (key, value) = line.split_once(": ")?;
        if key == "Sig" {
            signatures.push(value.to_owned());
        } else {
            fields.insert(key, value);
        }
    }
    let path = fields.get("StorePath")?.to_string();
    let full = |name: &str| format!("{STORE}{name}");
    let mut references: Vec<String> = fields
        .get("References")
        .map(|r| r.split_whitespace().map(full).collect())
        .unwrap_or_default();
    references.sort();
    let deriver = fields
        .get("Deriver")
        .filter(|d| !d.is_empty() && **d != "unknown-deriver")
        .map(|d| full(d));
    Some((
        path,
        Info {
            deriver,
            nar_hash: sri(fields.get("NarHash")?),
            nar_size: fields.get("NarSize")?.parse().ok()?,
            references,
            signatures,
            registration,
        },
    ))
}

/// The verified metadata jdix kept for a substituted output's closure.
pub fn closure_infos(session: &Session, logical: &str) -> Result<Option<BTreeMap<String, Info>>> {
    // One record, which is only ever replaced as a whole. It needs no lock.
    let identity = format!("output:{logical}");
    let Some((record, date)) =
        Runtime::usable_dated::<Value>(&session.root, &identity, &*session.report)?
    else {
        return Ok(None);
    };
    let registration = date.unwrap_or(0);
    let mut infos = BTreeMap::new();
    if let Some(narinfos) = record["narinfos"].as_object() {
        for text in narinfos.values().filter_map(Value::as_str) {
            if let Some((path, info)) = parse_narinfo(text, registration) {
                infos.insert(path, info);
            }
        }
    }
    Ok(infos.contains_key(logical).then_some(infos))
}

/// Dependencies first: a post-order walk over sorted references.
pub fn closure_order(
    root: &str,
    infos: &BTreeMap<String, Info>,
    out: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
) {
    if !seen.insert(root.to_owned()) {
        return;
    }
    if let Some(info) = infos.get(root) {
        for reference in &info.references {
            closure_order(reference, infos, out, seen);
        }
    }
    out.push(root.to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix32_and_hex_hashes_become_sri() {
        // The empty string's SHA-256, in nix32 and lowercase hex (contains 'e').
        assert_eq!(
            sri("sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"),
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
        assert_eq!(
            sri("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
        // 64-char lowercase hex without 'e' must decode as 32-byte hex, not nix32.
        assert_eq!(
            sri(&format!("sha256:{}", "0".repeat(64))),
            "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        );
        // parse_narinfo reports SRI for a recorded lowercase-hex NarHash.
        let narinfo = "\
StorePath: /nix/store/00000000000000000000000000000000-example
NarHash: sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
NarSize: 123
";
        let (path, info) = parse_narinfo(narinfo, 1).unwrap();
        assert_eq!(path, "/nix/store/00000000000000000000000000000000-example");
        assert_eq!(
            info.nar_hash,
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
    }

    #[test]
    fn closure_is_dependencies_first() {
        let info = |refs: &[&str]| Info {
            deriver: None,
            nar_hash: String::new(),
            nar_size: 1,
            references: refs.iter().map(|r| r.to_string()).collect(),
            signatures: vec![],
            registration: 0,
        };
        let infos = BTreeMap::from([
            ("h".to_owned(), info(&["g", "h"])),
            ("g".to_owned(), info(&["a", "g", "l"])),
            ("l".to_owned(), info(&["l", "u"])),
            ("u".to_owned(), info(&[])),
            ("a".to_owned(), info(&[])),
        ]);
        let mut out = Vec::new();
        closure_order("h", &infos, &mut out, &mut BTreeSet::new());
        assert_eq!(out, ["a", "u", "l", "g", "h"]);
    }
}
