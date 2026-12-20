//! `jdix path-info`. Paths are logical `/nix/store` identities. Metadata
//! comes from the signed narinfos jdix verified and kept when it substituted
//! an output.
use super::args::PathInfo;
use super::flakeref::Installable;
use super::realise;
use super::{Context, Error, Result};
use mise_pkg_flake::metadata::{Info, STORE, closure_infos, closure_order};
use mise_pkg_flake::realise::select_outputs;
use mise_pkg_nix_build::Installable as Select;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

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
    let session = ctx.session()?;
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
        // A receipt outlives the path it describes after `store gc`; only
        // a realised path is valid.
        let valid = super::store::find_realised(&session.root, root)?.is_some();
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
    fn sizes() {
        assert_eq!(padded_size(279_592, false), "     279592");
        assert_eq!(padded_size(202_240, true), " 197.5 KiB");
        assert_eq!(padded_size(512, true), "   0.5 KiB");
    }
}
