use super::{
    ArchiveProfile, Client, InstallError, LargeSource, Output, Program, Record, Report,
    SelectError, Suggestions, evaluate_with_profile,
};
use crate::nix::invalid;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Portable tool lock. Authenticate the snapshot independently and replay
/// with [select_tool_locked] before substituting the selected output. For a tool from
/// [select_tool_allowing] see there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRecord {
    pub selection: Record,
    /// One filename under the selected output's `bin` directory. The file may be
    /// missing, above all if the package doesn't declare its main program and this
    /// is a guess: see [Tool::install].
    pub main_program: String,
}

/// A tool selected by evaluation of a verified snapshot.
#[derive(Debug)]
pub struct Tool {
    output: Output,
    main_program: String,
    /// Whether the package itself names the main program.
    declared: bool,
    ignored_output: Option<String>,
    named: Option<Output>,
    man: Option<Output>,
}

/// Select a tool without consulting a catalog or running Nix. Prefer the
/// derivation's `bin` output, otherwise require `out`. The program name is
/// `meta.mainProgram`, then `pname`, then the unversioned derivation name.
/// The name is a prediction until [Tool::install] looks for the actual file.
/// This doesn't change if the attribute names another output, as `openssl.dev` and
/// `netcat` do: see [Tool::ignored_output] and [Tool::named_output].
///
/// If nixpkgs has `null` for the attribute, as for `fuse2fs` on macOS, it has no such
/// package for the system. Then the error is [jdix_nix_eval::Error::NoPackage].
///
/// Only opt into this source on an explicit lookup miss. A failed signature,
/// network request or lock replay must not trigger a new selection.
pub fn select_tool(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
) -> Result<Tool, SelectError> {
    Ok(select_tool_explained(source, system, attr)?)
}

/// A set of other packages, as nixpkgs' influxdb2, often has neither.
pub(super) const NO_VERSION: &str = "it has no version, and its name does not contain one";

/// Why [select_tool_explained] selected nothing.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ToolError {
    #[error("invalid nixpkgs system, attribute path or output name")]
    InvalidRequest,
    /// An expression in nixpkgs throws. Usually nixpkgs refuses the package
    /// because it is unfree, broken, removed or not available on the system,
    /// but any other `throw` in nixpkgs has this error too. The message is the
    /// first line of the one in nixpkgs, since the others are about Nix
    /// settings that the selection does not read.
    #[error("nixpkgs stops with an error: {}", first_line(.0))]
    Refused(jdix_nix_eval::Error),
    #[error("cannot evaluate nixpkgs: {0}")]
    Evaluation(jdix_nix_eval::Error),
    /// The package evaluates, but is not a derivation that can be selected.
    /// This says which condition failed.
    #[error("cannot select this nixpkgs package: {0}")]
    Invalid(&'static str),
    /// Only from [select_tool_allowing]: the caller did not allow this package.
    #[error("{} is unfree ({})", .0.name, .0.licenses.join(", "))]
    Unfree(Unfree),
}

impl From<jdix_nix_eval::Error> for ToolError {
    fn from(error: jdix_nix_eval::Error) -> Self {
        match error.root() {
            jdix_nix_eval::Error::Throw(_) => Self::Refused(error),
            _ => Self::Evaluation(error),
        }
    }
}

impl From<ToolError> for SelectError {
    fn from(error: ToolError) -> Self {
        match error {
            ToolError::InvalidRequest => Self::InvalidRequest,
            ToolError::Refused(error) | ToolError::Evaluation(error) => Self::Evaluation(error),
            // As before, not one of the vague errors: callers show its text.
            ToolError::Invalid(NO_VERSION) => {
                Self::Evaluation(jdix_nix_eval::Error::InvalidPackage(NO_VERSION))
            }
            ToolError::Invalid(_) | ToolError::Unfree(_) => Self::InvalidOutput,
        }
    }
}

fn first_line(error: &jdix_nix_eval::Error) -> String {
    let message = error.root().to_string();
    let first = message.trim_start().lines().next();
    first.unwrap_or_default().trim_end().to_owned()
}

/// Like [select_tool], but the error says which condition failed, and tells a
/// `throw` in nixpkgs, as for an unfree package, from other failures.
pub fn select_tool_explained(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
) -> Result<Tool, ToolError> {
    select_tool_with_profile(source, system, attr, ArchiveProfile::NixpkgsSelection)
}

/// Like [select_tool_explained], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection opens roughly 2,000 files and 3,000 paths,
/// so it requires [ArchiveProfile::NixpkgsSelection] (after the caller has
/// pinned or explicitly trusted the project's locked `nixpkgs` source).
/// [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) and
/// [ArchiveProfile::Standard] lower file, path, token and work limits (while
/// [ArchiveProfile::NixpkgsSelection] also enforces explicit copied-data and
/// thunk ceilings); they are suitable only for smaller expressions or minimal
/// package sets, and will hit resource limits on full `nixpkgs`.
pub fn select_tool_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    profile: ArchiveProfile,
) -> Result<Tool, ToolError> {
    select_with(source, system, attr, profile, "{}", None)
}

/// Like [select_tool_explained]. If nixpkgs has no package `attr`, this also adds what to
/// say about that to `suggestions`. Get it with [Suggestions::find] and the text of the
/// error. It has up to three names like the missing one, which is a part of `attr` between dots.
/// None of them is evaluated, so one can be a package that nixpkgs refuses.
///
/// ```no_run
/// use jdix_lib::nix::nixpkgs::{LargeSource, Suggestions, select_tool_suggesting};
/// # fn example(source: &LargeSource<'_>) {
/// let suggestions = Suggestions::default();
/// if let Err(err) = select_tool_suggesting(source, "x86_64-linux", "helllo", &suggestions) {
///     eprintln!("{err}");
///     if let Some(suggestion) = suggestions.find(&err.to_string()) {
///         eprintln!("{suggestion}"); // did you mean hello?
///     }
/// }
/// # }
/// ```
pub fn select_tool_suggesting(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    suggestions: &Suggestions,
) -> Result<Tool, ToolError> {
    select_with(
        source,
        system,
        attr,
        ArchiveProfile::NixpkgsSelection,
        "{}",
        Some(suggestions),
    )
}

/// An unfree package that nixpkgs only evaluates if it is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Unfree {
    /// The name without its version, as nixpkgs' `lib.getName` returns it.
    pub name: String,
    /// The full names of its licenses, or whatever short text nixpkgs has instead.
    pub licenses: Vec<String>,
}

/// How many unfree packages one tool may need, itself included.
const MAX_UNFREE: usize = 8;
/// Starts the error of the predicate, before the package as JSON.
const UNFREE: &str = "jdix: unfree package ";

/// Like [select_tool_explained], but `allow` decides about each unfree package that
/// the tool needs, itself included, instead of nixpkgs refusing them all. It is called
/// once for each. The result has those that were allowed, in the order they were found.
/// Anything else that nixpkgs refuses, as a broken or insecure package, stays refused.
///
/// As in nixpkgs, a name stands for every package that has it. If the tool needs a
/// second package of an allowed name, `allow` isn't asked again and the result doesn't
/// have it, even if its licenses are others.
///
/// [select_tool_locked] allows no unfree package, so it refuses such a tool. To replay a
/// lock, save the names of the result beside the [ToolRecord], call this function again
/// with the same source, system and attribute, allow only those names, and require that
/// [Tool::record] equals the saved one before you use the tool. If it doesn't, the saved
/// one can be that of [Tool::named_output].
///
/// This sets `config.allowUnfreePredicate` to the exact names and never
/// `config.allowUnfree`, which some packages read to change what they build. So a
/// package is the same derivation as for others who allow it. Each unfree package costs
/// one more evaluation. The binary cache rarely has one, so a tool usually has to be
/// built, with the same predicate.
pub fn select_tool_allowing(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    mut allow: impl FnMut(&Unfree) -> bool,
) -> Result<(Tool, Vec<Unfree>), ToolError> {
    let mut allowed: Vec<Unfree> = Vec::new();
    loop {
        let names: Vec<_> = allowed.iter().map(|p| format!("\"{}\"", p.name)).collect();
        // `throw` takes a string, which has to survive the evaluator's error.
        let config = format!(
            r#"{{
              allowUnfreePredicate = pkg:
                let
                  name = pkg.pname or (builtins.parseDrvName pkg.name).name;
                  licenses = pkg.meta.license or [ ];
                  text = license: if builtins.isString license then license
                    else license.fullName or (license.shortName or "unknown");
                in builtins.elem name [ {} ] || throw ("{UNFREE}" + builtins.toJSON [
                  name
                  (builtins.map text (if builtins.isList licenses then licenses else [ licenses ]))
                ]);
            }}"#,
            names.join(" ")
        );
        let error = match select_with(
            source,
            system,
            attr,
            ArchiveProfile::NixpkgsSelection,
            &config,
            None,
        ) {
            Ok(tool) => return Ok((tool, allowed)),
            Err(error) => error,
        };
        let Some(unfree) = unfree(&error) else {
            return Err(error);
        };
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"_+-.".contains(&b);
        if unfree.name.is_empty() || !unfree.name.bytes().all(plain) {
            return Err(ToolError::Invalid("an unfree package has an invalid name"));
        }
        if allowed.iter().any(|p| p.name == unfree.name) {
            return Err(ToolError::Invalid("an allowed unfree package is refused"));
        }
        if allowed.len() == MAX_UNFREE {
            return Err(ToolError::Invalid("it needs more than 8 unfree packages"));
        }
        if !allow(&unfree) {
            return Err(ToolError::Unfree(unfree));
        }
        allowed.push(unfree);
    }
}

/// The package that the predicate of [select_tool_allowing] refused.
fn unfree(error: &ToolError) -> Option<Unfree> {
    let ToolError::Refused(error) = error else {
        return None;
    };
    let jdix_nix_eval::Error::Throw(message) = error.root() else {
        return None;
    };
    let (name, mut licenses): (_, Vec<String>) =
        serde_json::from_str(message.strip_prefix(UNFREE)?).ok()?;
    // For a terminal.
    for license in &mut licenses {
        license.retain(|c| !c.is_control());
    }
    Some(Unfree { name, licenses })
}

fn select_with(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    profile: ArchiveProfile,
    config: &str,
    suggestions: Option<&Suggestions>,
) -> Result<Tool, ToolError> {
    let (output, program) =
        evaluate_with_profile(source, system, attr, None, profile, config, suggestions)?;
    let Program {
        name: main_program,
        declared,
        ignored_output,
        named,
        man,
    } = program.ok_or(ToolError::Invalid("it has no main program"))?;
    if matches!(main_program.as_str(), "" | "." | "..")
        || main_program.len() > 255
        || main_program.contains(['/', '\\'])
        || main_program.chars().any(char::is_control)
    {
        return Err(ToolError::Invalid(
            "its main program is not a plain file name",
        ));
    }
    Ok(Tool {
        output,
        main_program,
        declared,
        ignored_output,
        named,
        man,
    })
}

/// Re-evaluate the caller's independently requested tool and compare every
/// field, including the source hash, output choice and program name. A lock made from
/// [Tool::named_output] gives that tool again.
pub fn select_tool_locked(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &ToolRecord,
) -> Result<Tool, SelectError> {
    select_tool_locked_with_profile(
        source,
        system,
        attr,
        locked,
        ArchiveProfile::NixpkgsSelection,
    )
}

/// Like [select_tool_locked], with an explicit [ArchiveProfile].
///
/// Full `nixpkgs` package selection requires [ArchiveProfile::NixpkgsSelection]
/// (after the caller has pinned or explicitly trusted the source); profiles
/// such as [ArchiveProfile::Nixpkgs] (512 files / 1,024 paths) lower file,
/// path, token and work limits (while [ArchiveProfile::NixpkgsSelection] also
/// enforces explicit copied-data and thunk ceilings) and are intended only for
/// smaller expressions or minimal package sets.
pub fn select_tool_locked_with_profile(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &ToolRecord,
    profile: ArchiveProfile,
) -> Result<Tool, SelectError> {
    let tool = select_tool_with_profile(source, system, attr, profile)?;
    if &tool.record() == locked {
        return Ok(tool);
    }
    tool.named_output()
        .filter(|named| &named.record() == locked)
        .ok_or(SelectError::LockMismatch)
}

impl Tool {
    pub fn record(&self) -> ToolRecord {
        ToolRecord {
            selection: self.output.record().clone(),
            main_program: self.main_program.clone(),
        }
    }

    /// The output that the requested attribute names, if [Self::output] is another one:
    /// `dev` for `openssl.dev`, which selects `bin`. Tell the user when they choose the
    /// tool, since they get other files than they asked for. There is no need to when a
    /// lock is replayed.
    pub fn ignored_output(&self) -> Option<&str> {
        self.ignored_output.as_deref()
    }

    /// The tool that the attribute stands for, if it is another output than [Self::output].
    /// nixpkgs' `netcat` is the output `nc` of libressl, and `dnsutils` an output of bind.
    /// [Self::output] has the `openssl` of the one and none of the programs of the other.
    ///
    /// Use this for a new selection. To replay a lock, use the one whose [Self::record] is
    /// the saved one, as [select_tool_locked] does: a lock from before 1.12 has the other
    /// output. Versions before 1.12 refuse a lock with this one, since they select the other.
    ///
    /// An output that nixpkgs doesn't use for programs, such as `dev`, `lib`, `man` or
    /// `static`, isn't offered: see [Self::ignored_output]. Nor is one that nobody asked
    /// for, such as `dev`, the first output of lz4. An unusual one, such as `apparmor`, can
    /// still have no program. Then [Self::install] says so, and a new selection can use
    /// [Self::output] instead, as before.
    pub fn named_output(&self) -> Option<Self> {
        let output = Output(self.named.as_ref()?.record().clone());
        Some(Self {
            output,
            main_program: self.main_program.clone(),
            // It is that of the whole package: `kubectl` for kubectl-convert.
            declared: false,
            ignored_output: None,
            named: None,
            // Belongs to the package, and the attribute names only one output of it.
            man: None,
        })
    }

    /// The main program that the package declares, if the installed package doesn't have it.
    /// `report` is that of [Self::install], which accepts another program then. Tell the user:
    /// nixpkgs' cargo-edit declares `cargo-edit`, but has `cargo-add` and others.
    ///
    /// Always `None` for a [Self::named_output]. nixpkgs declares one program for the whole
    /// package, so it is often in another output: `kubectl` for kubectl-convert.
    pub fn missing_program(&self, report: &Report) -> Option<&str> {
        let package = &report.objects.first()?.path;
        let program = package.join("bin").join(&self.main_program);
        (self.declared && is_missing(&program)).then_some(&self.main_program)
    }

    /// The output with the man pages, if the package has one of its own and lists it in
    /// `meta.outputsToInstall`. [Self::install] doesn't include it, and [Self::record]
    /// doesn't name it. Install it with [Output::install], which makes the same checks,
    /// into a prefix of its own. The pages are in `share/man`. That can lead to another
    /// package of its closure.
    pub fn man_output(&self) -> Option<&Output> {
        self.man.as_ref()
    }

    /// Use [Output::resolve] to verify cache availability without downloading NARs.
    pub fn output(&self) -> &Output {
        &self.output
    }

    /// Substitute using [Output::install] and require an executable regular
    /// file at `bin/<main_program>` within the verified closure. Never execute it.
    /// If there is no file of that name, any other program in `bin` is enough:
    /// postgresql has many, and none of that name. If the package declares the missing
    /// program, [Self::missing_program] tells. The install still fails if there is a
    /// [Self::named_output], since the declared program is probably in that one.
    /// If the program is missing and `bin` has no other one, as in a library, the
    /// error says that the package has no program.
    /// Keep the prefix private until this succeeds. A failed executable check
    /// can leave a complete relocated closure, which the caller must discard.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        store: &Path,
        prefix: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report, InstallError> {
        let report = self.output.install(client, store, prefix, fetch)?;
        if jdix_core::is_fhs_directory_link(&report.objects[0].path, "bin") {
            // Any program there is the user's own.
            return Err(invalid("the package has no programs: its bin leads to /usr").into());
        }
        let bin = report.objects[0].path.join("bin");
        let program = bin.join(&self.main_program);
        if is_missing(&program) {
            if !has_program(&report, &bin)? {
                let reason = no_program(&self.output.0.attr);
                return Err(io::Error::new(io::ErrorKind::NotFound, reason).into());
            }
            if !self.declared || self.named.is_none() {
                return Ok(report);
            }
        }
        check_program(&report, &program)?;
        Ok(report)
    }
}

fn is_missing(program: &Path) -> bool {
    matches!(program.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn no_program(attr: &str) -> String {
    // Python doesn't find a module that is only in the `packages` of a dev shell.
    let instead = if attr.starts_with("python") && attr.contains("Packages.") {
        "To use a Python module, add it to the dev shell of a flake with `python3.withPackages`"
    } else {
        "If it is a library, add it to the dev shell of a flake instead"
    };
    format!(
        "the package {attr} has no program to run, so it can't be installed as a tool. {instead}"
    )
}

/// Whether any visible file in `bin` is a program.
fn has_program(report: &Report, bin: &Path) -> io::Result<bool> {
    let entries = match bin.read_dir() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        // Wrapped programs, as `.name-wrapped`, are not for users.
        let hidden = entry.file_name().as_bytes().starts_with(b".");
        if !hidden && check_program(report, &entry.path()).is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Require an executable regular file within the verified closure.
fn check_program(report: &Report, path: &Path) -> io::Result<()> {
    let program = path.canonicalize().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot resolve tool program {}: {err}", path.display()),
        )
    })?;
    if !report.objects.iter().any(|o| program.starts_with(&o.path)) {
        return Err(invalid("tool program escapes the verified closure"));
    }
    let metadata = program.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid("expected an executable tool program"));
    }
    Ok(())
}
