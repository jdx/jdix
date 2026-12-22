//! Read authority for a single, independently realised derivation output.
use super::FlakeClosure;
use crate::{Error, Result};
use jdix_store::source::{ClosureFiles, LargeSource};
use std::collections::{BTreeSet, HashMap};

/// A file or directory output a caller has independently authenticated for evaluation.
/// A bare store path, or even an identical output from a different derivation,
/// cannot grant read access to this archive.
pub struct ImportedOutput<'a> {
    pub(crate) drv: &'a str,
    pub(crate) name: &'a str,
    pub(crate) path: &'a str,
    pub(crate) archive: &'a LargeSource<'a>,
    pub(crate) references: Option<&'a BTreeSet<String>>,
    pub(crate) closure: Option<&'a ClosureFiles>,
}

impl<'a> ImportedOutput<'a> {
    /// Bind the output requested by [super::EvaluationStep::NeedsOutput] to
    /// a verified file or directory archive. The caller must authenticate the logical
    /// store path and NAR hash together, for example using a trusted cache
    /// signature, or use the canonical result of a trusted sandboxed build.
    /// A digest of untrusted downloaded bytes alone is insufficient.
    ///
    /// Evaluation can read all files in the supplied output, including Nix
    /// code. Pass the original, unrelocated bytes.
    pub fn from_trusted_output(
        producer: &'a FlakeClosure,
        path: &'a str,
        archive: &'a LargeSource<'a>,
    ) -> Result<Self> {
        let (drv, name) = check_output(producer, path)?;
        Ok(Self {
            drv,
            name,
            path,
            archive,
            references: None,
            closure: None,
        })
    }

    /// Attach the authenticated store-path references of this realized output.
    /// When `builtins.readFile` reads a file from this output, any store path
    /// in `references` whose hash appears in the file contents is attached as
    /// plain (`Opaque`) string context, matching Nix's `prim_readFile`.
    /// Each entry must be a valid `/nix/store/<hash>-<name>` store path.
    pub fn with_references(mut self, references: &'a BTreeSet<String>) -> Result<Self> {
        for reference in references {
            if store_path_hash(reference).is_none() {
                return Err(Error::InvalidPackage(
                    "invalid import from derivation reference",
                ));
            }
        }
        self.references = Some(references);
        Ok(self)
    }

    /// Attach the runtime closure of this output, including the
    /// output itself. Once the evaluation has read the output, Nix code can
    /// also read the other objects, through a link or by their store path.
    /// Each object that is consulted must match its NAR hash, and is recorded
    /// like the output.
    pub fn with_closure(mut self, closure: &'a ClosureFiles) -> Result<Self> {
        if closure.object(self.path).map(|object| &object.nar_hash)
            != Some(&self.archive.nix_nar_hash())
        {
            return Err(Error::InvalidPackage(
                "import from derivation closure lacks its output",
            ));
        }
        self.closure = Some(closure);
        Ok(self)
    }
}

/// A checked output identity. Keeping the identity between evaluations
/// avoids retaining a complete dependency graph for each earlier import.
pub struct ImportRequest {
    drv: String,
    name: String,
    path: String,
}

impl ImportRequest {
    /// Check that the caller's store path matches the required output.
    /// This check does not prove that an archive belongs to that path.
    pub fn new(producer: &FlakeClosure, path: &str) -> Result<Self> {
        let (drv, name) = check_output(producer, path)?;
        Ok(Self {
            drv: drv.into(),
            name: name.into(),
            path: path.into(),
        })
    }

    /// Supply the authenticated original output for this request. The
    /// same trust conditions as [ImportedOutput::from_trusted_output] apply.
    pub fn bind_trusted<'a>(&'a self, archive: &'a LargeSource<'a>) -> ImportedOutput<'a> {
        ImportedOutput {
            drv: &self.drv,
            name: &self.name,
            path: &self.path,
            archive,
            references: None,
            closure: None,
        }
    }
}

pub(crate) fn is_nix32_byte(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

pub(crate) fn store_path_hash(path: &str) -> Option<[u8; 32]> {
    let base = path.strip_prefix("/nix/store/")?;
    let (hash, name) = base.split_once('-')?;
    if hash.len() != 32
        || !hash.bytes().all(is_nix32_byte)
        || name.is_empty()
        || name.len() > 211
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    {
        return None;
    }
    hash.as_bytes().try_into().ok()
}

pub(crate) fn reference_hashes(references: &BTreeSet<String>) -> HashMap<[u8; 32], &str> {
    references
        .iter()
        .filter_map(|path| store_path_hash(path).map(|hash| (hash, path.as_str())))
        .collect()
}

fn check_output<'a>(producer: &'a FlakeClosure, path: &str) -> Result<(&'a str, &'a str)> {
    let invalid = Error::InvalidPackage("incorrect import from derivation output");
    let name = producer
        .output_name
        .as_deref()
        .ok_or_else(|| invalid.clone())?;
    let drv = &producer.drv_path;
    if !path
        .strip_prefix("/nix/store/")
        .is_some_and(|base| !base.is_empty() && !base.contains('/'))
        || [name, drv, path]
            .iter()
            .any(|v| v.is_empty() || v.len() > 4096)
        || producer
            .derivations
            .get(drv)
            .and_then(|d| d.outputs.get(name))
            .map(String::as_str)
            != Some(path)
    {
        return Err(invalid);
    }
    Ok((drv, name))
}
