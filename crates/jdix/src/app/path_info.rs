//! `jdix path-info`. Paths are logical `/nix/store` identities. Metadata
//! comes from the signed narinfos jdix verified and kept when it substituted
//! an output.
use super::args::PathInfo;
use super::build::select_outputs;
use super::flakeref::Installable;
use super::realise::{self, Runtime, Session};
use super::{Context, Error, Result};
use base64::Engine as _;
use mise_pkg_nix_build::Installable as Select;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

const STORE: &str = "/nix/store/";

#[derive(Clone, Debug, PartialEq)]
struct Info {
    deriver: Option<String>,
    nar_hash: String,
    nar_size: u64,
    references: Vec<String>,
    signatures: Vec<String>,
    registration: u64,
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

/// `sha256:<nix32>` to `sha256-<base64>`.
fn sri(hash: &str) -> String {
    match hash.split_once(':') {
        Some((algo, digest)) => match nix32_decode(digest) {
            Some(bytes) => format!(
                "{algo}-{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            ),
            None => hash.to_owned(),
        },
        None => hash.to_owned(),
    }
}

fn parse_narinfo(text: &str, registration: u64) -> Option<(String, Info)> {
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
fn closure_infos(session: &Session<'_>, logical: &str) -> Result<Option<BTreeMap<String, Info>>> {
    let runtime = Runtime::open(&session.root, &format!("output:{logical}"))?;
    let Some(record) = runtime.read::<Value>()? else {
        return Ok(None);
    };
    let registration = runtime.modified().unwrap_or(0);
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
fn closure_order(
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

fn padded_size(bytes: u64, human: bool) -> String {
    if !human {
        return format!("{bytes:>11}");
    }
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:6.1} {}", UNITS[unit])
}

fn base(path: &str) -> &str {
    path.strip_prefix(STORE).unwrap_or(path)
}

fn info_json(info: &Info, version: u8) -> Value {
    let name = |p: &str| -> Value {
        if version == 1 {
            p.into()
        } else {
            base(p).into()
        }
    };
    json!({
        "ca": null,
        "deriver": info.deriver.as_deref().map(name),
        "narHash": info.nar_hash,
        "narSize": info.nar_size,
        "references": info.references.iter().map(|r| name(r)).collect::<Vec<_>>(),
        "registrationTime": info.registration,
        "signatures": info.signatures,
        "storeDir": "/nix/store",
        "ultimate": false,
        "version": version,
    })
}

pub fn path_info(ctx: &Context, cmd: PathInfo) -> Result<()> {
    let version: u8 = match cmd.json_format.as_deref() {
        None => {
            if cmd.json {
                ctx.warn("'--json' without '--json-format' is deprecated; please specify '--json-format 1' or '--json-format 2'. This will become an error in a future release.");
            }
            1
        }
        Some("1") => 1,
        Some("2") => 2,
        Some(other) => {
            return Err(Error::Usage(format!("invalid JSON format '{other}'")));
        }
    };
    let session = Session::new(ctx)?;
    let texts = if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables.clone()
    };
    // Logical roots, in the order given.
    let mut roots = Vec::new();
    for text in &texts {
        match session.installable(text)? {
            Installable::StorePath(path) => roots.push((path, None)),
            Installable::Flake {
                flake,
                attr,
                outputs,
            } => {
                let (flake, inputs) = session.open(&flake)?;
                let fetches = session.fetches();
                let resolved =
                    session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
                for name in select_outputs(&resolved.closure, &outputs)? {
                    let drv = resolved.closure.drv_path.clone();
                    roots.push((resolved.closure.outputs()[&name].clone(), Some(drv)));
                }
            }
        }
    }
    let needs_metadata = cmd.recursive || cmd.size || cmd.closure_size || cmd.json;
    let mut infos = BTreeMap::new();
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    for (root, drv) in &roots {
        let found = closure_infos(&session, root)?;
        let valid = found.is_some() || super::store::find_realised(&session.root, root)?.is_some();
        // path-info never realises anything. Like upstream, it says what a
        // build would do, then fails.
        if !valid {
            match drv {
                None => eprintln!("don't know how to build these paths:\n  {root}"),
                Some(drv) => {
                    let cached = match realise::narinfo_key(root) {
                        Some(key) => session.substitute(&key).is_ok(),
                        None => false,
                    };
                    if !cached {
                        eprintln!("this derivation will be built:\n  {drv}");
                    }
                }
            }
            return Err(Error::msg(format!("path '{root}' is not valid")));
        }
        match found {
            Some(found) => {
                if cmd.recursive {
                    closure_order(root, &found, &mut paths, &mut seen);
                } else if seen.insert(root.clone()) {
                    paths.push(root.clone());
                }
                infos.extend(found);
            }
            None if needs_metadata && valid => {
                return Err(Error::Unsupported(format!(
                    "metadata of locally built paths yet: '{root}'"
                )));
            }
            None => {
                if seen.insert(root.clone()) {
                    paths.push(root.clone());
                }
            }
        }
    }
    let mut out = std::io::stdout().lock();
    if cmd.json {
        let mut map = Map::new();
        for path in &paths {
            let key = if version == 1 {
                path.as_str()
            } else {
                base(path)
            };
            map.insert(key.to_owned(), info_json(&infos[path], version));
        }
        let value = if version == 1 {
            Value::Object(map)
        } else {
            json!({"info": map, "storeDir": "/nix/store", "version": 2})
        };
        writeln!(out, "{value}")?;
        return Ok(());
    }
    let width = if cmd.size || cmd.closure_size {
        paths.iter().map(String::len).max().unwrap_or(0)
    } else {
        0
    };
    for path in &paths {
        let mut line = format!("{path:width$}");
        if cmd.size {
            line += &format!(
                "\t{}",
                padded_size(infos[path].nar_size, cmd.human_readable)
            );
        }
        if cmd.closure_size {
            let mut closure = Vec::new();
            closure_order(path, &infos, &mut closure, &mut BTreeSet::new());
            let total = closure
                .iter()
                .filter_map(|p| infos.get(p))
                .map(|i| i.nar_size)
                .sum();
            line += &format!("\t{}", padded_size(total, cmd.human_readable));
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix32_hashes_become_sri() {
        // The empty string's SHA-256, in both spellings.
        assert_eq!(
            sri("sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"),
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(padded_size(279_592, false), "     279592");
        assert_eq!(padded_size(202_240, true), " 197.5 KiB");
        assert_eq!(padded_size(512, true), "   0.5 KiB");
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
