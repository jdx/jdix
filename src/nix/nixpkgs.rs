//! Select named outputs from a trusted nixpkgs source NAR, without a
//! catalog, system Nix or a builder. Available with feature `nix-eval`.
//!
//! The caller must authenticate the source pin independently of both the
//! archive and the lock before calling [LargeSource::verify]. The archive
//! defines which package the name denotes. The binary cache authenticates
//! the resulting path, content and references, not the choice of package.
//!
//! For tools use [select_tool] and [select_tool_locked] to bind the output
//! and main program to the same evaluation. For a specific output name use
//! [select] and [select_locked]. For development libraries use
//! [select_library] and [select_library_locked].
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

mod tool;

pub use tool::{Tool, ToolRecord, select_tool, select_tool_locked};

use super::{Client, InstallError, Object, Report};
use crate::group;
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
    evaluate(source, system, attr, Some(output)).map(|(output, _)| output)
}

/// Select a library in discovery order from one evaluation. Require `out`
/// and prepend `dev` when the reconstructed derivation declares it. An
/// invalid declared output fails the selection. Program metadata is unused.
/// Check the version against the request before calling [install_group].
pub fn select_library(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
) -> Result<Vec<Output>, SelectError> {
    evaluate_outputs(source, system, attr, Request::Library).map(|(outputs, _)| outputs)
}

/// Re-evaluate the library independently of the lock. Require the exact
/// output count, discovery order and identity of every selected output.
pub fn select_library_locked(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &[Record],
) -> Result<Vec<Output>, SelectError> {
    let outputs = select_library(source, system, attr)?;
    if !outputs.iter().map(Output::record).eq(locked) {
        return Err(SelectError::LockMismatch);
    }
    Ok(outputs)
}

enum Request<'a> {
    Named(&'a str),
    Tool,
    Library,
}

fn evaluate(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    requested: Option<&str>,
) -> Result<(Output, Option<String>), SelectError> {
    let request = requested.map_or(Request::Tool, Request::Named);
    let (outputs, program) = evaluate_outputs(source, system, attr, request)?;
    let [output] = outputs.try_into().map_err(|_| SelectError::InvalidOutput)?;
    Ok((output, program))
}

fn evaluate_outputs(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    request: Request<'_>,
) -> Result<(Vec<Output>, Option<String>), SelectError> {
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
        || matches!(request, Request::Named(output) if output.len() > 64 || !component(output))
    {
        return Err(SelectError::InvalidRequest);
    }
    // Reconstruct the derivation from its actual builder inputs. A package
    // can override fields after calling derivation, including outPath.
    // Search the intrinsic output list to avoid selecting unrelated fields
    // (such as a passthrough argument named "bin") as if they were outputs.
    let attr_path = attr.replace('.', "\".\"");
    let (names, program) = match request {
        Request::Named(output) => (format!(r#"[ "{output}" ]"#), "null"),
        Request::Library => (
            r#"if has "dev" then [ "dev" "out" ] else [ "out" ]"#.into(),
            "null",
        ),
        Request::Tool => (
            r#"if has "bin" then [ "bin" ] else [ "out" ]"#.into(),
            r#"if builtins.isString pkg.name then
                 pkg.meta.mainProgram or (pkg.pname or (builtins.parseDrvName pkg.name).name)
               else null"#,
        ),
    };
    let expr = format!(
        r#"let
          pkgs = import ./. {{ system = "{system}"; config = {{}}; overlays = []; }};
          pkg = pkgs."{attr_path}";
          d = builtins.derivation pkg.drvAttrs;
          has = name: builtins.any (o: o.outputName == name) d.all;
          checked = output: let
            declared = builtins.getAttr output pkg;
            outputs = builtins.filter (o: o.outputName == output) d.all;
            computed = builtins.head outputs;
          in if builtins.length outputs == 1 && declared.drvPath == d.drvPath
             && declared.outputName == output && declared.outPath == computed.outPath
             && (pkg.outputName != output || pkg.outPath == computed.outPath)
             then [ output computed.outPath ] else null;
          paths = builtins.map checked ({names});
        in if pkg.type == "derivation" && d.system == "{system}" && pkg.system == d.system
           && pkg.drvPath == d.drvPath && builtins.all builtins.isList paths
           then [ pkg.version d.drvPath paths ({program}) ] else null"#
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
        Value::List(paths),
        program,
    ] = fields.as_slice()
    else {
        return Err(SelectError::InvalidOutput);
    };
    if version.is_empty() || version.chars().any(char::is_control) {
        return Err(SelectError::InvalidOutput);
    }
    let program = match (request, program) {
        (Request::Tool, Value::String(name)) => Some(name.clone()),
        (Request::Library | Request::Named(_), Value::Null) => None,
        _ => return Err(SelectError::InvalidOutput),
    };
    let mut outputs = Vec::with_capacity(paths.len());
    for path in paths {
        let Value::List(pair) = path else {
            return Err(SelectError::InvalidOutput);
        };
        let [Value::String(output), Value::String(store_path)] = pair.as_slice() else {
            return Err(SelectError::InvalidOutput);
        };
        outputs.push(Output(Record {
            source_nar_hash: source.nar_hash().into(),
            system: system.into(),
            attr: attr.into(),
            output: output.clone(),
            version: version.clone(),
            drv_path: drv_path.clone(),
            store_path: store_path.clone(),
        }));
    }
    Ok((outputs, program))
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

/// Install a native package group from evaluated outputs without a catalog.
///
/// Pass [select] or [select_locked] results from one source and system in
/// discovery order, e.g. the `dev` and `out` outputs of a library. Each store
/// path must be distinct. The caller chooses the attributes and output names
/// and checks the evaluated versions against the requests. A serialized
/// [Record] alone cannot authorize an install.
///
/// Use the private store and empty root required by [super::install]. As in
/// [group::install], each output gets its own numbered prefix under the root.
/// A dependency shared between outputs can have multiple relocated copies.
/// Discard the entire root on failure. Only the selected outputs contribute
/// search paths. Their verified dependencies can satisfy directory links.
/// Pass the returned environment to `mise_pkg_env::activation` for scoped
/// pkg-config and CMake discovery. This never runs setup hooks or builders.
pub fn install_group<R: Read>(
    outputs: &[Output],
    client: &Client,
    store: &Path,
    root: &Path,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<group::Installed, group::Error> {
    let first = outputs.first().ok_or(group::Error::EmptyGroup)?.record();
    let mut seen = std::collections::HashSet::new();
    for record in outputs.iter().map(Output::record) {
        if record.system != first.system || record.source_nar_hash != first.source_nar_hash {
            return Err(group::Error::Local(super::invalid(
                "expected one nixpkgs source and system for the group",
            )));
        }
        if !seen.insert(&record.store_path) {
            return Err(group::Error::Local(super::invalid(
                "duplicate nixpkgs output",
            )));
        }
    }
    // Validate the whole root before creating numbered children. Checking
    // only those children would allow a sibling store inside the group.
    super::paths::validate_paths(store, root).map_err(group::Error::Local)?;
    group::install_nix_outputs(outputs, root, |output, prefix| {
        output.install(client, store, prefix, &mut fetch)
    })
}
