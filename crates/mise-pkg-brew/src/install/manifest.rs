use crate::{Bottle, invalid};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io;

#[derive(Deserialize)]
pub(super) struct Tab {
    arch: String,
    runtime_dependencies: Vec<Value>,
    binary_relocation_files: Vec<String>,
    pub changed_files: HashSet<String>,
    pub linkage_files: HashSet<String>,
}

const REF: &str = "org.opencontainers.image.ref.name";

fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn verify(
    bottle: &Bottle,
    manifest_sha256: &str,
    manifest: &[u8],
    archive: &[u8],
    glibc: (u32, u32),
) -> io::Result<Tab> {
    if bottle.tag != "x86_64_linux"
        || !bottle.dependencies.is_empty()
        || bottle.revision != 0
        || bottle.rebuild != 0
        || !component(&bottle.name)
        || !component(&bottle.version)
    {
        return Err(invalid("expected an unrevisioned x86_64_linux leaf bottle"));
    }
    if manifest.len() > 4 << 20 || archive.len() > 64 << 20 {
        return Err(invalid("oversized bottle input"));
    }
    let digest = hex::encode(Sha256::digest(archive));
    if manifest_sha256 != hex::encode(Sha256::digest(manifest))
        || bottle.sha256 != digest
        || bottle.url
            != format!(
                "https://ghcr.io/v2/homebrew/core/{}/blobs/sha256:{digest}",
                bottle.name
            )
    {
        return Err(invalid("bottle or manifest identity mismatch"));
    }
    let index: Value = serde_json::from_slice(manifest)?;
    let annotations = &index["annotations"];
    if annotations["org.opencontainers.image.title"] != bottle.name
        || annotations["org.opencontainers.image.version"] != bottle.version
        || annotations[REF] != bottle.version
    {
        return Err(invalid("OCI formula or version mismatch"));
    }
    let reference = format!("{}.{}", bottle.version, bottle.tag);
    let mut matches = index["manifests"]
        .as_array()
        .ok_or_else(|| invalid("missing OCI manifests"))?
        .iter()
        .filter(|m| m["annotations"][REF] == reference);
    let entry = matches
        .next()
        .ok_or_else(|| invalid("missing OCI bottle"))?;
    let a = &entry["annotations"];
    if matches.next().is_some()
        || entry["platform"]["os"] != "linux"
        || entry["platform"]["architecture"] != "amd64"
        || a["sh.brew.bottle.cpu.variant"] != "core2"
        || a["sh.brew.bottle.digest"] != digest
        || a["sh.brew.bottle.size"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
            != Some(archive.len())
    {
        return Err(invalid("incompatible or ambiguous OCI bottle"));
    }
    let required = a["sh.brew.bottle.glibc.version"]
        .as_str()
        .and_then(|s| s.split_once('.'))
        .and_then(|(major, minor)| Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?)))
        .ok_or_else(|| invalid("invalid bottle glibc requirement"))?;
    if glibc < required {
        return Err(invalid(format!(
            "bottle requires glibc {}.{}",
            required.0, required.1
        )));
    }
    let tab: Tab = serde_json::from_str(
        a["sh.brew.tab"]
            .as_str()
            .ok_or_else(|| invalid("missing sh.brew.tab"))?,
    )?;
    if tab.arch != "x86_64"
        || !tab.runtime_dependencies.is_empty()
        || !tab.binary_relocation_files.is_empty()
    {
        return Err(invalid(
            "unsupported bottle architecture, dependencies or binary relocation",
        ));
    }
    Ok(tab)
}
