//! Select a named output from a trusted nixpkgs source NAR, without a
//! catalog, system Nix or a builder. Available with feature `nix-eval`.
//!
//! The caller must authenticate the source pin independently of both the
//! archive and the lock before calling [LargeSource::verify]. The archive
//! defines which package the name denotes. The binary cache authenticates
//! the resulting path, content and references, not the choice of package.
//!
//! ```no_run
//! use mise_pkg::nix::{Client, nixpkgs};
//! # use std::{fs::File, path::Path};
//! # fn example(nar: &[u8], pin: &str, cache: &Path, store: &Path, prefix: &Path)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! let source = nixpkgs::LargeSource::verify(nar, pin)?;
//! let hello = nixpkgs::select(&source, "x86_64-linux", "hello", "out")?;
//! let report = hello.install(&Client::default(), store, prefix, |key| {
//!     File::open(cache.join(key))
//! })?;
//! assert_eq!(report.objects[0].source.store_path, hello.record().store_path);
//! # Ok(())
//! # }
//! ```

use super::{Client, InstallError, Object, Report};
use mise_pkg_nix_eval::{ArchiveProfile, CompatibilityTarget, Value};
pub use mise_pkg_store::source::LargeSource;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    #[error("invalid nixpkgs system, attribute path or output name")]
    InvalidRequest,
    #[error("cannot evaluate nixpkgs: {0}")]
    Evaluation(#[from] mise_pkg_nix_eval::Error),
    #[error("expected a versioned derivation matching the requested system and output")]
    InvalidOutput,
    #[error("evaluated nixpkgs output differs from the locked selection")]
    LockMismatch,
}

/// Portable selection identity. Recheck against a trusted archive using
/// [select_locked] before installation. The cache closure is verified separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub source_nar_hash: String,
    pub system: String,
    pub attr: String,
    pub output: String,
    pub version: String,
    pub drv_path: String,
    pub store_path: String,
}

/// An output selected by evaluation, never constructed from record data alone.
#[derive(Debug)]
pub struct Output(Record);

/// Evaluate one versioned package under an explicit system with empty config
/// and overlays. The attribute is a dot-separated path, e.g. `python3Packages.pip`.
/// Name the output explicitly, e.g. `bin` for jq. No version search or fallback.
/// Uses [ArchiveProfile::Nixpkgs]. Bound concurrent calls and choose a system
/// compatible with the eventual installation host.
pub fn select(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    output: &str,
) -> Result<Output, SelectError> {
    // Interpolate only bounded literal components, always double quoted.
    // In particular, no escapes, quotes or Nix interpolation markers.
    let component = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_+-'".contains(&b))
    };
    if !matches!(
        system,
        "x86_64-linux" | "aarch64-linux" | "x86_64-darwin" | "aarch64-darwin"
    ) || attr.len() > 256
        || !attr.split('.').all(component)
        || output.len() > 64
        || !component(output)
    {
        return Err(SelectError::InvalidRequest);
    }
    // Reconstruct the derivation from its actual builder inputs. A package
    // can override fields after calling derivation, including outPath.
    // Search the intrinsic output list to avoid selecting unrelated fields
    // (such as a passthrough argument named "bin") as if they were outputs.
    let attr_path = attr.replace('.', "\".\"");
    let expr = format!(
        r#"let
          pkgs = import ./. {{ system = "{system}"; config = {{}}; overlays = []; }};
          pkg = pkgs."{attr_path}";
          d = builtins.derivation pkg.drvAttrs;
          declared = pkg."{output}";
          outputs = builtins.filter (o: o.outputName == "{output}") d.all;
          computed = builtins.head outputs;
        in if pkg.type == "derivation" && d.system == "{system}" && pkg.system == d.system
           && builtins.length outputs == 1
           && pkg.drvPath == d.drvPath && declared.drvPath == d.drvPath
           && declared.outputName == "{output}" && declared.outPath == computed.outPath
           && (pkg.outputName != "{output}" || pkg.outPath == computed.outPath)
           then [ pkg.version d.drvPath computed.outPath ] else null"#
    );
    let value = CompatibilityTarget::Nix2_36.evaluate_archive_with_profile(
        &expr,
        source,
        ArchiveProfile::Nixpkgs,
    )?;
    let Value::List(fields) = value else {
        return Err(SelectError::InvalidOutput);
    };
    let [
        Value::String(version),
        Value::String(drv_path),
        Value::String(store_path),
    ] = fields.as_slice()
    else {
        return Err(SelectError::InvalidOutput);
    };
    if version.is_empty() || version.chars().any(char::is_control) {
        return Err(SelectError::InvalidOutput);
    }
    Ok(Output(Record {
        source_nar_hash: source.nar_hash().into(),
        system: system.into(),
        attr: attr.into(),
        output: output.into(),
        version: version.clone(),
        drv_path: drv_path.clone(),
        store_path: store_path.clone(),
    }))
}

/// Re-evaluate the independently requested output. Even a change to the
/// source that preserves the selected store path invalidates the lock.
pub fn select_locked(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    output: &str,
    locked: &Record,
) -> Result<Output, SelectError> {
    let selected = select(source, system, attr, output)?;
    if selected.record() != locked {
        return Err(SelectError::LockMismatch);
    }
    Ok(selected)
}

impl Output {
    pub fn record(&self) -> &Record {
        &self.0
    }

    /// Verify the entire signed closure, root first, using only narinfo files.
    pub fn resolve<R: Read>(
        &self,
        client: &Client,
        read_narinfo: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, InstallError> {
        Ok(client.resolve(&self.0.store_path, read_narinfo)?)
    }

    /// Install the exact selected path under the same requirements as
    /// [super::install]. A cache miss never starts a build.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        store: &Path,
        prefix: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report, InstallError> {
        super::install(client, &self.0.store_path, store, prefix, fetch)
    }
}
