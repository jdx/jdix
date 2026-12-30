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
//! [select_library] and [select_library_locked]. nixpkgs refuses unfree packages;
//! [select_tool_allowing] lets the caller allow them by name.
//!
//! ```no_run
//! use jdix_lib::nix::{Client, nixpkgs};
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

pub use tool::{
    Tool, ToolError, ToolRecord, Unfree, select_tool, select_tool_allowing, select_tool_explained,
    select_tool_locked, select_tool_locked_with_profile, select_tool_suggesting,
    select_tool_with_profile,
};

use super::{Client, InstallError, Object, Report};
use crate::group;
pub use jdix_nix_eval::{ArchiveProfile, Suggestion, Suggestions};
use jdix_nix_eval::{CompatibilityTarget, Value};
pub use jdix_store::source::LargeSource;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    #[error("invalid nixpkgs system, attribute path or output name")]
    InvalidRequest,
    #[error("cannot evaluate nixpkgs: {0}")]
    Evaluation(#[from] jdix_nix_eval::Error),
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
    /// The `version` of the package. If it has none, the version in its name by
    /// the rule of `builtins.parseDrvName`: `2026.05.21` for `kakoune-2026.05.21`.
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
/// Uses [ArchiveProfile::NixpkgsSelection], so the source must be one that the
/// caller pinned, never one that a project chooses. Bound concurrent calls and choose a system
/// compatible with the eventual installation host.
pub fn select(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    output: &str,
) -> Result<Output, SelectError> {
    select_with_profile(
        source,
        system,
        attr,
        output,
        ArchiveProfile::NixpkgsSelection,
    )
}

/// Like [select], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection opens roughly 2,000 files and 3,000 paths,
/// so it requires [ArchiveProfile::NixpkgsSelection] (after the caller has
/// pinned or explicitly trusted the project's locked `nixpkgs` source).
/// [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) and
/// [ArchiveProfile::Standard] lower file, path, token and work limits (while
/// [ArchiveProfile::NixpkgsSelection] also enforces explicit copied-data and
/// thunk ceilings); they are suitable only for smaller expressions or minimal
/// package sets, and will hit resource limits on full `nixpkgs`.
pub fn select_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    output: &str,
    profile: ArchiveProfile,
) -> Result<Output, SelectError> {
    Ok(evaluate_with_profile(source, system, attr, Some(output), profile, "{}", None)?.0)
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
    select_library_with_profile(source, system, attr, ArchiveProfile::NixpkgsSelection)
}

/// Like [select_library], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection requires [ArchiveProfile::NixpkgsSelection]
/// (after the caller has pinned or explicitly trusted the source); profiles
/// such as [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) lower file,
/// path, token and work limits (while [ArchiveProfile::NixpkgsSelection] also
/// enforces explicit copied-data and thunk ceilings) and are intended only for
/// smaller expressions or minimal package sets.
pub fn select_library_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    profile: ArchiveProfile,
) -> Result<Vec<Output>, SelectError> {
    Ok(evaluate_outputs(source, system, attr, Request::Library, profile, "{}", None)?.0)
}

/// Re-evaluate the library independently of the lock. Require the exact
/// output count, discovery order and identity of every selected output.
pub fn select_library_locked(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &[Record],
) -> Result<Vec<Output>, SelectError> {
    select_library_locked_with_profile(
        source,
        system,
        attr,
        locked,
        ArchiveProfile::NixpkgsSelection,
    )
}

/// Like [select_library_locked], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection requires [ArchiveProfile::NixpkgsSelection]
/// (after the caller has pinned or explicitly trusted the source); profiles
/// such as [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) lower file,
/// path, token and work limits (while [ArchiveProfile::NixpkgsSelection] also
/// enforces explicit copied-data and thunk ceilings) and are intended only for
/// smaller expressions or minimal package sets.
pub fn select_library_locked_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &[Record],
    profile: ArchiveProfile,
) -> Result<Vec<Output>, SelectError> {
    let outputs = select_library_with_profile(source, system, attr, profile)?;
    if !outputs.iter().map(Output::record).eq(locked) {
        return Err(SelectError::LockMismatch);
    }
    Ok(outputs)
}

/// The main program of a package.
struct Program {
    name: String,
    /// `meta.mainProgram` names it. Otherwise the name is a guess.
    declared: bool,
    /// The output that the attribute names, if it is not the selected one.
    ignored_output: Option<String>,
    /// The output that the attribute stands for, if it is not the selected one and is
    /// not for something else than programs.
    named: Option<Output>,
    /// The output `man`, if the package wants users to have it.
    man: Option<Output>,
}

enum Request<'a> {
    Named(&'a str),
    Tool,
    Library,
}

fn evaluate_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    requested: Option<&str>,
    profile: ArchiveProfile,
    config: &str,
    suggestions: Option<&Suggestions>,
) -> Result<(Output, Option<Program>), ToolError> {
    let request = requested.map_or(Request::Tool, Request::Named);
    let (outputs, program) =
        evaluate_outputs(source, system, attr, request, profile, config, suggestions)?;
    let [output] = outputs
        .try_into()
        .map_err(|_| ToolError::Invalid("it has several outputs"))?;
    Ok((output, program))
}

fn evaluate_outputs(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    request: Request<'_>,
    profile: ArchiveProfile,
    config: &str,
    suggestions: Option<&Suggestions>,
) -> Result<(Vec<Output>, Option<Program>), ToolError> {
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
        return Err(ToolError::InvalidRequest);
    }
    // A package can override any field after calling derivation, including
    // outPath and drvAttrs. nixpkgs' nodejs has the drvAttrs of another
    // package. Read only what the package declares here, and compare it with
    // the derivation that the evaluator computed.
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
                 [
                   (pkg ? meta.mainProgram)
                   (pkg.meta.mainProgram or (pkg.pname or (builtins.parseDrvName pkg.name).name))
                   (let
                     asked = builtins.tryEval (let
                       names = pkg.meta.outputsToInstall or null;
                     in builtins.isList names && builtins.elem "man" names);
                   in asked.success && asked.value)
                   (let
                     path = builtins.tryEval (
                       if pkg.outputSpecified or false == true && builtins.isString pkg.outPath
                       then pkg.outPath else null
                     );
                   in if path.success then path.value else null)
                 ]
               else null"#,
        ),
    };
    // nixpkgs' ruby has a set with `__toString` for its version, and some
    // packages have only a name. Say whether the version is its own, for the error.
    let expr = format!(
        r#"let
          pkgs = import ./. {{ system = "{system}"; config = {config}; overlays = []; }};
          pkg = pkgs."{attr_path}";
          declared = pkg.outputs or [ "out" ];
          has = name: builtins.elem name declared;
          names = {names};
          output = name: let
            value = if has name then pkg.${{name}} or null else null;
            field = key: if builtins.isAttrs value then value.${{key}} or null else null;
          in {{
            inherit name;
            drvPath = field "drvPath";
            outputName = field "outputName";
            outPath = field "outPath";
          }};
          outputs = builtins.map output names;
          matches = pkg.system == "{system}"
            && builtins.all (o: o.drvPath == pkg.drvPath && o.outputName == o.name) outputs;
          version = if !(pkg ? version) then (builtins.parseDrvName pkg.name).version
            else if builtins.isAttrs pkg.version && pkg.version ? __toString
            then builtins.toString pkg.version else pkg.version;
        in if pkg == null then false else if pkg.type != "derivation" then null else [
          pkg.drvPath pkg.system pkg.outputName
          (if builtins.elem pkg.outputName names then pkg.outPath else null)
          (builtins.map (o: [ o.name o.drvPath o.outputName o.outPath ]) outputs)
          (if matches then [ (pkg ? version) version ] else null)
          (if matches then {program} else null)
        ]"#
    );
    let found = CompatibilityTarget::Nix2_36.evaluate_archive_suggesting(
        &expr,
        source,
        profile,
        suggestions,
    )?;
    let invalid = |reason| Err(ToolError::Invalid(reason));
    // As nixpkgs has for fuse2fs on macOS.
    if found.value == Value::Bool(false) {
        return Err(jdix_nix_eval::Error::no_package(attr, system).into());
    }
    let Value::List(fields) = &found.value else {
        return invalid("it is not a derivation");
    };
    let [
        drv_path,
        pkg_system,
        default_name,
        default_path,
        Value::List(declared),
        version,
        program,
    ] = fields.as_slice()
    else {
        return invalid("it is not a derivation");
    };
    let Some((drv_path, derivation)) = (match drv_path {
        Value::String(path) => found.derivations.get_key_value(path),
        _ => None,
    }) else {
        return invalid("its drvPath does not come from a derivation");
    };
    if derivation.system != system || !is(pkg_system, system) {
        return invalid("it is for another system");
    }
    let expected = match request {
        Request::Named(output) => vec![output],
        Request::Tool if derivation.outputs.contains_key("bin") => vec!["bin"],
        Request::Library if derivation.outputs.contains_key("dev") => vec!["dev", "out"],
        Request::Tool | Request::Library => vec!["out"],
    };
    if declared.len() != expected.len() {
        return invalid("its outputs differ from those of its derivation");
    }
    let mut store_paths = Vec::with_capacity(declared.len());
    for (name, declared) in expected.into_iter().zip(declared) {
        let Some(store_path) = derivation.outputs.get(name) else {
            return invalid("its derivation does not have the requested output");
        };
        let matches = matches!(declared, Value::List(fields) if matches!(
            fields.as_slice(),
            [listed, drv, output, path]
                if is(listed, name) && is(drv, drv_path) && is(output, name) && is(path, store_path)
        ));
        if !matches {
            return invalid("its outputs differ from those of its derivation");
        }
        if is(default_name, name) && !is(default_path, store_path) {
            return invalid("its outPath differs from that of its derivation");
        }
        store_paths.push((name, store_path));
    }
    let version = match version {
        Value::List(fields) => match fields.as_slice() {
            [Value::Bool(false), Value::String(version)] if version.is_empty() => {
                return invalid(tool::NO_VERSION);
            }
            [_, Value::String(version)]
                if !version.is_empty() && !version.chars().any(char::is_control) =>
            {
                version
            }
            _ => return invalid("its version is not a printable string"),
        },
        _ => return invalid("its version is not a printable string"),
    };
    let output = |name: &str, store_path: &str| {
        Output(Record {
            source_nar_hash: source.nar_hash().into(),
            system: system.into(),
            attr: attr.into(),
            output: name.into(),
            version: version.clone(),
            drv_path: drv_path.clone(),
            store_path: store_path.into(),
        })
    };
    let outputs: Vec<_> = (store_paths.iter())
        .map(|(name, store_path)| output(name, store_path))
        .collect();
    let program = match (request, program) {
        (Request::Tool, Value::List(fields)) => match fields.as_slice() {
            [
                Value::Bool(declared),
                Value::String(name),
                Value::Bool(man),
                specified,
            ] => Some(Program {
                name: name.clone(),
                declared: *declared,
                ignored_output: ignored_output(attr, default_name, &outputs[0].0.output),
                // Only from the derivation, as `man`, and only if the attribute has the same
                // path. A selection of the other output goes on working without that.
                named: match default_name {
                    Value::String(name) if can_have_programs(name) => (derivation.outputs)
                        .get(name)
                        .filter(|store_path| is(specified, store_path))
                        .map(|store_path| output(name, store_path)),
                    _ => None,
                },
                // Only from the derivation: what the package has as `man` can be anything.
                man: (derivation.outputs.get("man"))
                    .filter(|_| *man)
                    .map(|store_path| output("man", store_path)),
            }),
            _ => return invalid("its main program is not a string"),
        },
        (Request::Library | Request::Named(_), Value::Null) => None,
        _ => return invalid("its main program is not a string"),
    };
    Ok((outputs, program))
}

/// The output at the end of `attr`, as in `openssl.dev`, if it is not the `selected` one.
/// Such an attribute is the same package with this output as its `default`.
fn ignored_output(attr: &str, default: &Value, selected: &str) -> Option<String> {
    let (_, last) = attr.rsplit_once('.')?;
    (is(default, last) && last != selected).then(|| last.to_owned())
}

/// Whether an attribute with the output `name` can stand for a tool of its own. `bin` and
/// `out` are what a tool has anyway. The others are those that nixpkgs' manual has for other
/// files (under "File type groups", and `debug` under `separateDebugInfo`), and common ones
/// that had no program in the top-level packages of nixpkgs dd3cfcafd316 that were looked at in
/// cache.nixos.org. For `dist` that was a sample.
fn can_have_programs(name: &str) -> bool {
    !matches!(
        name,
        "bin"
            | "out"
            | "dev"
            | "lib"
            | "doc"
            | "devdoc"
            | "man"
            | "devman"
            | "info"
            | "debug"
            | "data"
            | "dist"
            | "libgcc"
            | "static"
            | "terminfo"
            | "udev"
            | "webfont"
    )
}

fn is(value: &Value, text: &str) -> bool {
    matches!(value, Value::String(value) if value == text)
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
    select_locked_with_profile(
        source,
        system,
        attr,
        output,
        locked,
        ArchiveProfile::NixpkgsSelection,
    )
}

/// Like [select_locked], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection requires [ArchiveProfile::NixpkgsSelection]
/// (after the caller has pinned or explicitly trusted the source); profiles
/// such as [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) lower file,
/// path, token and work limits (while [ArchiveProfile::NixpkgsSelection] also
/// enforces explicit copied-data and thunk ceilings) and are intended only for
/// smaller expressions or minimal package sets.
pub fn select_locked_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    output: &str,
    locked: &Record,
    profile: ArchiveProfile,
) -> Result<Output, SelectError> {
    let selected = select_with_profile(source, system, attr, output, profile)?;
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
/// Pass the returned environment to `jdix_env::activation` for scoped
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
