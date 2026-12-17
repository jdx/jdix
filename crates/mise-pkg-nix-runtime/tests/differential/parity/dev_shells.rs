//! Compare the unchanged flakes from dev-shells.sh with explicit Nix
//! derivation references. Shell hooks and builder strings remain data.
use crate::{SYSTEM, full};
use mise_pkg_nix_eval::verified::{Installable, installable_closure};
use mise_pkg_store::source::{LargeSource, nar_hash};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Error};
use std::path::Path;

// The single-file flake has no inputs and no lock on disk.
const EMPTY_LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;

fn reference(doc: &Value) -> io::Result<Value> {
    let drvs = doc["derivations"]
        .as_object()
        .filter(|d| doc["version"] == 4 && d.len() == 1)
        .ok_or_else(|| Error::other("expected one official v4 derivation"))?;
    let (drv, root) = drvs.iter().next().unwrap();
    let outputs = root["outputs"]
        .as_object()
        .filter(|m| !m.is_empty())
        .ok_or_else(|| Error::other("missing official outputs"))?;
    let mut paths = BTreeMap::new();
    for (name, output) in outputs {
        let path = output["path"]
            .as_str()
            .ok_or_else(|| Error::other("missing output path"))?;
        paths.insert(name, full(path));
    }
    Ok(json!({ "drv_path": full(drv), "outputs": paths }))
}

fn compare(
    dir: &Path,
    project: &str,
    names: &[Option<&str>],
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    rows: &mut Vec<Value>,
) -> io::Result<()> {
    let bytes = fs::read(dir.join(format!("{project}.nar")))?;
    let root = LargeSource::verify(&bytes, &nar_hash(&bytes))?;
    let lock = if inputs.is_empty() {
        EMPTY_LOCK
    } else {
        std::str::from_utf8(root.file("flake.lock")?).map_err(Error::other)?
    };
    for &name in names {
        let target = name.unwrap_or("default");
        let doc: Value =
            serde_json::from_slice(&fs::read(dir.join(format!("{project}-{target}.json")))?)?;
        let nix = reference(&doc)?;
        let attribute = format!("devShells.{SYSTEM}.{target}");
        let mut row = json!({
            "project": project, "name": name, "attribute": attribute,
            "nar_hash": root.nar_hash(), "nix": nix,
        });
        match installable_closure(lock, &root, inputs, SYSTEM, Installable::DevShell(name)) {
            Ok(plan) => {
                let native = json!({ "drv_path": plan.drv_path, "outputs": plan.outputs() });
                let matched = native == nix && plan.attribute == attribute;
                row["status"] = if matched { "match" } else { "mismatch" }.into();
                row["native"] = native;
                row["native"]["attribute"] = plan.attribute.into();
                row["native"]["derivations"] = plan.derivations.len().into();
            }
            Err(error) => {
                row["status"] = "native-rejected".into();
                row["error"] = error.to_string().into();
            }
        }
        rows.push(row);
    }
    Ok(())
}

pub fn run(dir: &Path) -> io::Result<()> {
    let mut rows = Vec::new();
    compare(
        dir,
        "minimal",
        &[None, Some("default"), Some("tools")],
        &BTreeMap::new(),
        &mut rows,
    )?;
    if dir.join("nix-update.nar").try_exists()? {
        let bytes = fs::read(dir.join("nixpkgs.nar"))?;
        let pkgs = LargeSource::verify(&bytes, &nar_hash(&bytes))?;
        let inputs = BTreeMap::from([("nixpkgs".to_owned(), &pkgs)]);
        for project in ["control", "nix-update"] {
            compare(dir, project, &[None], &inputs, &mut rows)?;
        }
    }
    println!("{}", serde_json::to_string_pretty(&rows)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_requires_one_root_and_every_output() {
        let mut doc = json!({"version":4,"derivations":{"shell.drv":{"outputs":{
            "dev":{"path":"shell-dev"}, "out":{"path":"shell"}
        }}}});
        let paths = reference(&doc).unwrap();
        assert_eq!(paths["drv_path"], "/nix/store/shell.drv");
        assert_eq!(
            paths["outputs"],
            json!({"dev":"/nix/store/shell-dev", "out":"/nix/store/shell"})
        );
        doc["derivations"]["shell.drv"]["outputs"]["dev"] = json!({});
        assert!(reference(&doc).is_err());
        doc["derivations"]["shell.drv"]["outputs"]["dev"] = json!({"path":"shell-dev"});
        doc["derivations"]["other.drv"] = doc["derivations"]["shell.drv"].clone();
        assert!(reference(&doc).is_err());
    }
}
