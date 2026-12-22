//! Read authority for a single, independently realised derivation output.
use super::{FlakeClosure, References};
use crate::{Error, Result};
use jdix_store::source::{ClosureFiles, LargeSource};
use std::sync::Arc;

/// A file or directory output a caller has independently authenticated for evaluation.
/// A bare store path, or even an identical output from a different derivation,
/// cannot grant read access to this archive.
pub struct ImportedOutput<'a> {
    pub(crate) drv: &'a str,
    pub(crate) name: &'a str,
    pub(crate) path: &'a str,
    pub(crate) archive: &'a LargeSource<'a>,
    pub(crate) references: Arc<References>,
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
    /// code. Pass the original, unrelocated bytes, and the output's
    /// references with [Self::with_references].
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
            references: Arc::default(),
            closure: None,
        })
    }

    /// Supply every store path the output references, including itself if it
    /// does. `builtins.readFile` adds those that a file mentions to the
    /// context of its text, so a derivation that uses the text gets them as
    /// input sources. Pass an empty list for an output without references.
    ///
    /// Take the references from the same authenticated record as the NAR
    /// hash, never from the text of a file. Anything but a well-formed path
    /// directly in `/nix/store` is [Error::InvalidPackage]. Without this
    /// call, reading a file that contains a store path is
    /// [Error::Unsupported], since its context would be incomplete. A bare
    /// hash is not detected then.
    pub fn with_references<R: AsRef<str>>(
        mut self,
        references: impl IntoIterator<Item = R>,
    ) -> Result<Self> {
        self.references = Arc::new(References::new(references)?);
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
    references: Arc<References>,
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
            references: Arc::default(),
        })
    }

    /// Supply the output's references to every later [Self::bind_trusted],
    /// under the conditions of [ImportedOutput::with_references]. They are
    /// checked only once.
    pub fn with_references<R: AsRef<str>>(
        mut self,
        references: impl IntoIterator<Item = R>,
    ) -> Result<Self> {
        self.references = Arc::new(References::new(references)?);
        Ok(self)
    }

    /// Supply the authenticated original output for this request. The
    /// same trust conditions as [ImportedOutput::from_trusted_output] apply.
    pub fn bind_trusted<'a>(&'a self, archive: &'a LargeSource<'a>) -> ImportedOutput<'a> {
        ImportedOutput {
            drv: &self.drv,
            name: &self.name,
            path: &self.path,
            archive,
            references: Arc::clone(&self.references),
            closure: None,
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
