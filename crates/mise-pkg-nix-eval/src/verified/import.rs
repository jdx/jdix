//! Read authority for a single, independently realised derivation output.
use super::FlakeClosure;
use crate::{Error, Result};
use mise_pkg_store::source::LargeSource;

/// A file or directory output a caller has independently authenticated for evaluation.
/// A bare store path, or even an identical output from a different derivation,
/// cannot grant read access to this archive.
pub struct ImportedOutput<'a> {
    pub(crate) drv: &'a str,
    pub(crate) name: &'a str,
    pub(crate) path: &'a str,
    pub(crate) archive: &'a LargeSource<'a>,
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
        })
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
        }
    }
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
