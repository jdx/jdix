//! Build a trusted Nix package in a private prefix.
//!
//! `StorePlan::from_runtime` and [BuildGraph] mount verified, unrelocated
//! [LocalObject]s read-only at their original `/nix/store` paths inside Linux
//! Bubblewrap, as Nix's sandbox does. Builders keep their real store paths in
//! shebangs, rpaths and wrappers, and create every output at its original
//! path. The executor maps those paths to a private build directory, scans
//! each output for references like Nix, including references between
//! outputs, and rejects cycles between outputs. Like Nix, a store path whose
//! hash names no input or output is text, in the environment as in outputs.
//! It is never mounted or added to a closure, and [StoreOutput::dangling]
//! lists it. A different name with an input's hash part references that input,
//! as in Nix, and is listed there too, because no object has that path.
//! [StoreOutput::relocate] then copies one output and its
//! runtime closure into a private prefix with `jdix_relocate`, which
//! points such text at paths that never exist. macOS
//! has no `/nix/store` without root, so there each build runs under Seatbelt
//! in a relocated copy of its closure in a private store directory exactly as
//! long as `/nix/store`, keeping every `<hash>-<name>`, and its outputs are
//! restored to their original paths before the same audit. Text naming a
//! store path outside the closure moves with that directory, where nothing
//! exists, and is restored with the rest.
//!
//! [BuildPlan] and [RelocatedBuildGraph] are the older mode for self-contained
//! builders. Their inputs are relocated before the build and mounted at their
//! private paths, and the audit rejects any literal scratch or `/nix/store/`
//! reference. The caller owns evaluation, verification, relocation (including
//! scripts and symlinks) and publication for pre-evaluated plans.
//! [BuildPlan::from_locked_flake] and [BuildPlan::from_locked_flake_bundle]
//! evaluate pinned inputs in memory. These constructors, `BuildPlan::from_runtime`
//! and [RelocatedBuildGraph] require the host sandbox: Bubblewrap on Linux,
//! `sandbox-exec` (Seatbelt) on macOS.
//! [BuildPlan::from_json] relies on caller-provided isolation.
//!
//! [check_sandbox] reports whether the host sandbox works and why not.
//! [FetchedSources] downloads pinned flake inputs through a caller-supplied
//! transport, and [FetchedSources::closure] evaluates a package from them
//! offline into the complete derivation closure that [BuildGraph] schedules.
//! [FlakeSources] checks the declarations of smaller input sets.
//! On Linux and macOS, `FlakeLocker` creates and updates a flake's
//! `flake.lock` through the same kind of transport, and `prefetch_flake`
//! resolves one flake reference.
//! [ClosurePlan] installs what a binary cache has from such a closure,
//! fetches uncached fixed outputs, builds the rest as a [BuildGraph] and
//! relocates the package.
//! Only execute trusted code. The caller owns resource limits. Keep input
//! objects immutable and live for the lifetime of the output.
//!
//! [RelocatedBuildGraph] schedules a v4 graph on Linux or macOS from staged,
//! pre-relocated inputs of the same verified graph. Return values describe
//! local builds only.
//!
//! [BuildGraph::execute_trusted_with_fetcher] realizes fixed-output
//! derivations without running their builders: from a binary cache, or by
//! downloading nixpkgs' `fetchurl` and `fetchzip` sources through a [Fetcher]
//! and checking the pinned hash. Builds otherwise exclude dynamic inputs,
//! fixed and content-addressed outputs and custom sandbox requests.
//! Store-path builds support input-addressed derivations with several
//! outputs, and structured attributes as Nix 2.36 does: the builder gets
//! `.attrs.json` and `.attrs.sh` instead of environment variables. They enforce
//! `outputChecks`, except `maxClosureSize`, which is unsupported, and the
//! reference constraints of ordinary derivations, such as `allowedReferences`.
//! Pre-relocated builds support only a single output `out` and reject structured
//! attributes and reference constraints. Outputs must be a regular file or
//! directory. The byte scans cannot discover computed runtime references.

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod activation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod capture_cache;
// Shared with jdix-flake, no public API.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[doc(hidden)]
pub mod checkout;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod closure;
mod derivation;
mod go_settings;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod local;
mod output;
mod paths;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod relay;
mod runtime;
mod sandbox;
mod sources;
#[cfg(test)]
mod test_support;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use closure::SubstitutionReceipt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use closure::{DerivationImports, LocalBuildReceipt, LocalPackage, RecordedPlan};
#[cfg(target_os = "linux")]
pub use closure::{GoVendorInput, GoVendorPackage};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use local::{LocalFlake, TracedResolution};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use sources::ShallowGitSources;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use closure::{
    BuildDirs, CachedOutput, CheckedObjects, ClosureOptions, ClosurePlan, ClosureReport,
    EarlierBuilds, FetchedOutput, FinishedBuilds, FixedOutputNars, LocalBuild, Origin, PlanOptions,
    SystemReport,
};
#[cfg(target_os = "linux")]
pub use closure::{
    CachedProgram, CachedProgramReceipt, GoVendorLimits, GoVendorOutput, SandboxedProgram,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use closure::{DevShellInputs, DevShellReceipt, dev_shell_inputs};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use derivation::AppProgram;
/// Only for jdix-flake's test that compares it with its own lists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[doc(hidden)]
pub use derivation::DEV_SHELL_SANDBOX_ONLY;
#[cfg(target_os = "linux")]
pub use derivation::DevShellLibraries;
pub use derivation::PublicGoProxy;
#[cfg(target_os = "macos")]
pub use derivation::stop_builds;
pub use derivation::{
    BuildCache, BuildGraph, Fetcher, LocalObject, LockedFlake, LockedFlakeBundle, MaxJobs,
    RelocatedBuildCache, RelocatedBuildGraph, StagedBuilder, StoreInputs, StoreOutput,
    StoreOutputs, StorePlan,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use derivation::{
    DataVariables, DevEnvironment, DevShellEnv, DevShellLaunch, DevShellOutput, DevShellPlan,
    DevShellProgram, HookExports, ShellVariable,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use derivation::{GoProxyInput, GoProxyLimits, GoProxyRequest};
pub use go_settings::{GoRefusal, GoSettings};
pub use jdix_nix_eval::Suggestion;
pub use jdix_nix_eval::locked_inputs::{
    FetchPin, Location as FetchLocation, ReplacedInput, SeparateInput, nixos_release_path,
    replaced_input_warnings, replaced_inputs, separate_input_warning,
};
pub use jdix_nix_eval::verified::{
    ClosureProfile, EvaluationStep, FetchTree, FetchedArchive, FlakeClosure, ImportedOutput,
    Installable, LocalGitRevision, LockedFetch, LockedFetcher, ResolvedInstallable,
};
pub use sandbox::{SandboxCheck, SandboxError, SandboxHint, check_sandbox};
pub use sources::{
    BoundSource, DamagedEntry, FetchedSources, FlakeSources, GitSourceInfo, LockedFetchPolicy,
    LockedFetches, MissingPaths, Request, SourceCache,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use sources::{
    FetchedFlake, FlakeLocker, KeptSource, LockChange, LockOutcome, LockTarget, Prefetched,
    ReferenceCache, RemoteFlake, fetch_flake, fetch_flake_with, locked_flake_url, prefetch_flake,
    reference_parameters,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use sources::{ShallowGitCache, ShallowGitPolicy, ShallowGitResolution};

use jdix_core::printable;
use jdix_core::redact::{self, Redacted};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

/// Cleanup failed after attempting a development command. Inspect the
/// captured result before retrying a command that may have completed.
#[cfg(target_os = "macos")]
#[derive(thiserror::Error)]
#[error("could not remove development shell directory {}: {}", shown_path(.directory), printable_text(&.source.to_string()))]
pub struct DevShellCleanup {
    pub directory: PathBuf,
    pub outcome: std::io::Result<std::process::Output>,
    #[source]
    pub source: std::io::Error,
}

// Captured output can contain private data. Keep it out of error logs.
#[cfg(target_os = "macos")]
impl std::fmt::Debug for DevShellCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevShellCleanup")
            .field("directory", &self.directory)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Failure to remove the private input copy after attempting a Linux
/// snapshot command. Check `outcome` before retrying a command.
#[cfg(target_os = "linux")]
#[derive(Debug, thiserror::Error)]
#[error("development command outcome {outcome:?}, could not remove snapshot {directory}: {source}")]
pub struct SnapshotCleanup {
    pub directory: PathBuf,
    /// Whether the command was started. When it was not, `outcome` is the
    /// error that kept it from starting.
    pub started: bool,
    pub outcome: std::io::Result<ExitStatus>,
    #[source]
    pub source: std::io::Error,
}

#[cfg(target_os = "linux")]
impl From<SnapshotCleanup> for BuildError {
    fn from(error: SnapshotCleanup) -> Self {
        Self::Io(std::io::Error::new(error.source.kind(), error))
    }
}

#[cfg(target_os = "linux")]
impl BuildError {
    /// Inspect the command result when snapshot cleanup failed. This is
    /// carried by [BuildError::Io] so existing exhaustive matches still work.
    pub fn snapshot_cleanup(&self) -> Option<&SnapshotCleanup> {
        let Self::Io(error) = self else { return None };
        error.get_ref()?.downcast_ref()
    }
}

impl BuildError {
    /// Whether a development command may have started before this error:
    /// starting it or waiting for it failed ([SandboxError::Command]), or
    /// removing its scratch or snapshot failed after it was started. Any other error
    /// from running a development shell's command was raised before the
    /// command started, so a caller can undo what it prepared for it, such
    /// as a marker that the command is running.
    pub fn may_have_launched(&self) -> bool {
        #[cfg(target_os = "macos")]
        if matches!(self, Self::DevShellCleanup(_)) {
            return true;
        }
        #[cfg(target_os = "linux")]
        if let Some(cleanup) = self.snapshot_cleanup() {
            return cleanup.started;
        }
        matches!(self, Self::Sandbox(SandboxError::Command(_)))
    }

    /// Whether the setup of a development shell may have started before this error of a
    /// capture with [DevShellPlan::capture_env_reused] or another `capture_env*` method: it failed,
    /// or left something that can't be captured. Another capture of the same shell would then
    /// most likely fail the same way. Any other error is from before, except for a rare one
    /// of the system while setup runs ([SandboxError::Launch] on Linux), so a capture with the
    /// inputs in another place can work. Errors of other methods that record a shell, such as
    /// `environment_trusted`, aren't covered.
    ///
    /// Too many or too long arguments for the sandbox count as started where they are a
    /// [SandboxError::Command]: with `DevShellPlan::capture_env` on Linux, and on macOS.
    /// Setup that Bubblewrap or `sandbox-exec` couldn't start inside of the sandbox counts as
    /// started, as it looks the same.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn may_have_started_setup(&self) -> bool {
        self.may_have_launched() || derivation::is_after_setup_started(self)
    }
}

/// How the message of a failed setup of a development shell starts. Its end is from the shell.
const SETUP_FAILED: &str = "development shell setup failed (";

/// The message of [BuildError::Unsupported] or [BuildError::Invalid]. They also carry
/// the errors about a flake's lock and inputs, where no derivation is involved,
/// because a new variant would break callers that match all of them.
///
/// Such a message quotes names, URLs and other text that a downloaded flake chooses, so
/// this one place escapes its control characters. Only an evaluation error and the output
/// of a development shell's setup keep their lines.
struct Message<'a> {
    text: &'a str,
    /// What comes before a message about a derivation.
    derivation: &'static str,
    /// What comes before a message about an input.
    input: &'static str,
}

impl<'a> Message<'a> {
    fn new(text: &'a str, derivation: &'static str, input: &'static str) -> Self {
        Self {
            text,
            derivation,
            input,
        }
    }
}

impl std::fmt::Display for Message<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = Redacted(self.text);
        // jdix's own words that such a message starts with. Text from a flake only
        // comes after them, or it could choose the prefix.
        let starts = |words: &[&str]| words.iter().any(|word| self.text.starts_with(word));
        // Their text has [evaluation_text](sources), which chose the line breaks.
        let lines = || printable::printable_lines(&text.to_string());
        if starts(&[
            "flake.lock: checking flake inputs: ",
            "flake declarations: ",
        ]) {
            return f.write_str(&lines());
        }
        if starts(&["flake.nix: error: "]) {
            return write!(f, "{}{}", self.input, lines());
        }
        if starts(&[
            "flake package: ",
            "flake dev shell: ",
            "flake app: ",
            "flake installable: ",
        ]) {
            return write!(f, "{}{}", self.derivation, lines());
        }
        // The end of what setup printed.
        if starts(&[SETUP_FAILED]) {
            return write!(f, "{}{}", self.derivation, lines());
        }
        let prefix = if starts(&[
            "flake.lock",
            "the new flake.lock",
            "a writable copy of more than 512 ",
            "the package has no program to run: ",
            "the package's program is a link to a missing file: ",
        ]) {
            ""
        } else if starts(&[
            "input '",
            "flake reference '",
            "flake.nix: ",
            "source node ",
            "cached source node ",
            "missing source node ",
            "substituted source node ",
            "cannot lock the dirty Git tree ",
        ]) {
            self.input
        } else {
            self.derivation
        };
        write!(f, "{prefix}{}", shown(text))
    }
}

/// Text from a derivation or about it, on one line and without what may be a secret.
fn shown(text: impl std::fmt::Display) -> String {
    printable::printable_text(&Redacted(text).to_string())
}

/// A path on one line. Its URLs, if any, are part of its name.
fn shown_path(path: &std::path::Path) -> String {
    printable::printable_text(&path.to_string_lossy())
}

/// `text` with control characters and text direction marks as escapes, so that
/// they cannot change what a terminal shows.
pub fn printable_text(text: &str) -> String {
    printable::printable_text(text)
}

/// An error of this crate. Its texts can quote URLs from a flake, a lockfile or
/// a server, so both `Display` and `Debug` leave out what may be a secret in one.
#[derive(thiserror::Error)]
pub enum BuildError {
    #[cfg(target_os = "macos")]
    #[error(transparent)]
    DevShellCleanup(Box<DevShellCleanup>),
    #[error("invalid or unsupported derivation JSON: {}", shown(.0))]
    Json(#[from] serde_json::Error),
    #[error("invalid or unsupported derivation JSON in {}: {}", printable_text(.drv), shown(.source))]
    DerivationJson {
        drv: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{}", Message::new(.0, "unsupported derivation: ", "not supported: "))]
    Unsupported(String),
    /// Evaluation failed. The evaluator's error is kept as it is, so a
    /// caller can match [jdix_nix_eval::Error::MissingAttribute].
    #[error(transparent)]
    Eval(jdix_nix_eval::Error),
    #[error("{}", Message::new(.0, "invalid build input: ", ""))]
    Invalid(String),
    #[error("private build directory already exists: {}", shown_path(.0))]
    Occupied(PathBuf),
    #[error("builder failed with {0}")]
    Failed(ExitStatus),
    #[error("invalid private output: {}", shown_path(.0))]
    Output(PathBuf),
    #[error("output {} references {}, which relocation cannot map", shown_path(.output), printable_text(.reference))]
    Reference { output: PathBuf, reference: String },
    /// Like Nix, outputs of one derivation may refer to each other only
    /// without a cycle.
    #[error("cycle detected in the references of output {} from output {}", printable_text(.output), printable_text(.from))]
    OutputCycle { output: String, from: String },
    #[error("output {} is not allowed to refer to {}", printable_text(.output), printable_text(&.paths.join(", ")))]
    Disallowed { output: String, paths: Vec<String> },
    #[error("output {} is too large at {size} bytes; the limit is {limit} bytes", printable_text(.output))]
    TooLarge {
        output: String,
        size: u64,
        limit: u64,
    },
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("private build I/O: {}", shown(.0))]
    Io(#[from] std::io::Error),
    #[error("fixed-output derivation {}: {}", printable_text(.drv), shown(.reason))]
    Fixed { drv: String, reason: String },
    #[error("binary cache: {}", shown(.0))]
    Cache(#[from] jdix_store::Error),
    #[error("fetching {}: {}", printable_text(&redact::url(.url)), shown(.source))]
    Fetch {
        url: String,
        #[source]
        source: std::io::Error,
    },
}

impl BuildError {
    /// The text inside of an `Unsupported` or `Invalid` error about a source, on one
    /// line and safe to print. The text itself can have anything from a flake, a lock
    /// or a server in it.
    pub(crate) fn reason(&self) -> Option<String> {
        match self {
            Self::Unsupported(text) | Self::Invalid(text) => Some(shown(text)),
            _ => None,
        }
    }

    /// A failed request for `url`, without what may be a secret in it.
    pub(crate) fn fetch(url: &str, source: std::io::Error) -> Self {
        Self::Fetch {
            url: redact::url(url),
            source: redact::error(source),
        }
    }
}

/// The error inside of an [io::Error](std::io::Error) that says that restoring from a
/// [LocalBuildReceipt] would have to download a file, which it never does.
///
/// It is in the `source` of [BuildError::Fetch] if the receipt lacks what the cache says
/// of an object, and in the one of [jdix_store::Error::Store] in [BuildError::Cache] if the
/// object at its `path` has to be installed again. Mostly that is gone, but look whether it
/// is if a damaged one is something else to you. The output of a local build that is gone
/// has another error, a [BuildError::Io] of the kind `NotFound`.
///
/// ```
/// use jdix_nix_build::MissingOfflineInput;
///
/// let error = std::io::Error::from(MissingOfflineInput::new("abc.narinfo"));
/// let missing = MissingOfflineInput::of(&error).unwrap();
/// assert_eq!(missing.key, "abc.narinfo");
/// assert_eq!(error.to_string(), "missing offline input abc.narinfo");
/// ```
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
// Callers may know this error by its text, so it can't change in 1.x.
#[error("missing offline input {key}")]
#[non_exhaustive]
pub struct MissingOfflineInput {
    /// What a binary cache calls the file: `<hash>.narinfo`, or the `URL` of an archive.
    pub key: String,
}

impl MissingOfflineInput {
    pub fn new(key: impl Into<String>) -> Self {
        Self { key: key.into() }
    }

    /// The one that `error` was made from, if any. An `error` that only has the same text
    /// is not one.
    pub fn of(error: &std::io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

/// Of the kind [Other](std::io::ErrorKind::Other).
impl From<MissingOfflineInput> for std::io::Error {
    fn from(missing: MissingOfflineInput) -> Self {
        Self::other(missing)
    }
}

impl std::fmt::Debug for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tuple = |f: &mut std::fmt::Formatter<'_>, name: &str, field: &dyn std::fmt::Debug| {
            f.debug_tuple(name).field(&Redacted(field)).finish()
        };
        match self {
            #[cfg(target_os = "macos")]
            Self::DevShellCleanup(cleanup) => tuple(f, "DevShellCleanup", cleanup),
            Self::Json(error) => tuple(f, "Json", error),
            Self::DerivationJson { drv, source } => f
                .debug_struct("DerivationJson")
                .field("drv", drv)
                .field("source", &Redacted(source))
                .finish(),
            Self::Unsupported(reason) => tuple(f, "Unsupported", reason),
            Self::Eval(error) => tuple(f, "Eval", error),
            Self::Invalid(reason) => tuple(f, "Invalid", reason),
            Self::Occupied(path) => tuple(f, "Occupied", path),
            Self::Failed(status) => tuple(f, "Failed", status),
            Self::Output(path) => tuple(f, "Output", path),
            Self::Reference { output, reference } => f
                .debug_struct("Reference")
                .field("output", output)
                .field("reference", reference)
                .finish(),
            Self::OutputCycle { output, from } => f
                .debug_struct("OutputCycle")
                .field("output", output)
                .field("from", from)
                .finish(),
            Self::Disallowed { output, paths } => f
                .debug_struct("Disallowed")
                .field("output", output)
                .field("paths", paths)
                .finish(),
            Self::TooLarge {
                output,
                size,
                limit,
            } => f
                .debug_struct("TooLarge")
                .field("output", output)
                .field("size", size)
                .field("limit", limit)
                .finish(),
            Self::Sandbox(error) => tuple(f, "Sandbox", error),
            Self::Io(error) => tuple(f, "Io", error),
            Self::Fixed { drv, reason } => f
                .debug_struct("Fixed")
                .field("drv", drv)
                .field("reason", &Redacted(reason))
                .finish(),
            Self::Cache(error) => tuple(f, "Cache", error),
            Self::Fetch { url, source } => f
                .debug_struct("Fetch")
                .field("url", &redact::url(url))
                .field("source", &Redacted(source))
                .finish(),
        }
    }
}

/// Identifies the input edge in the official derivation. Use the base names
/// exactly as shown under `inputs.srcs` and `inputs.drvs`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Input {
    Source(String),
    Output { drv: String, output: String },
}

/// Caller-verified binding of one direct input. The derivation does not itself
/// contain the mapping from input derivations to their resolved store paths.
#[derive(Debug, Clone, Serialize)]
pub struct StagedInput {
    pub input: Input,
    /// Original store base name, including its full Nix hash.
    pub store_name: String,
    /// Existing absolute path below the private store.
    pub path: PathBuf,
    /// Other verified object roots in this input's transitive closure. Include
    /// every object needed to follow builder and output symlinks. Never add
    /// the entire store. These paths must also be covered by the receipt.
    pub closure: BTreeSet<PathBuf>,
    /// SHA-256 of the private staging receipt, covering immutable content,
    /// transitive dependencies, their locations and the relocation policy.
    pub receipt_sha256: [u8; 32],
}

/// A local recipe, specific to an absolute store location. No portable lock data.
#[derive(Debug)]
pub struct BuildPlan {
    id: String,
    isolated: bool,
    directory: PathBuf,
    builder: PathBuf,
    builder_sha256: Option<[u8; 32]>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    inputs: Vec<PathBuf>,
}

/// A successfully built local artifact. Neither digest is an upstream NAR hash.
#[derive(Debug)]
pub struct BuiltOutput {
    pub path: PathBuf,
    pub recipe_id: String,
    pub tree_sha256: [u8; 32],
}

impl BuildPlan {
    /// SHA-256 over the executor policy, private prefix, staged bindings and
    /// the recipe for this input format (v4 derivation or pinned flake).
    pub fn recipe_id(&self) -> &str {
        &self.id
    }

    /// The builder writes directly to this final path so embedded paths survive.
    /// Existence alone never indicates a successful build.
    pub fn output_path(&self) -> PathBuf {
        self.directory.join("out")
    }

    /// Run synchronously and copy what the builder prints to stdout and
    /// stderr. It never gets these streams themselves. The caller must trust
    /// the entire plan, isolate the process as required and prevent concurrent
    /// modification of the store. Builders must wait for their children.
    ///
    /// An existing directory (including an interrupted build) is never reused
    /// or deleted. Only publish the returned artifact after success.
    pub fn execute_trusted(self) -> Result<BuiltOutput, BuildError> {
        if let Some(expected) = self.builder_sha256 {
            self.verify_builder(expected)?;
        }
        if self.isolated {
            check_sandbox()?;
        }
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = self.run();
        if result.is_err() {
            // Only clean a reservation this invocation created. A cleanup
            // failure leaves the directory occupied, never a cache hit.
            let _ = fs::remove_dir_all(&self.directory);
        }
        result
    }

    fn run(&self) -> Result<BuiltOutput, BuildError> {
        let work = self.directory.join("work");
        fs::create_dir(&work)?;
        let mut command = Command::new(&self.builder);
        command
            .args(&self.args)
            .current_dir(&work)
            .env_clear()
            .envs(&self.env)
            .env("HOME", "/homeless-shelter")
            .env("PATH", "/path-not-set")
            .env("NIX_BUILD_CORES", "1")
            .env("NIX_STORE", self.directory.parent().unwrap());
        for name in ["PWD", "NIX_BUILD_TOP", "TMP", "TEMP", "TMPDIR", "TEMPDIR"] {
            command.env(name, &work);
        }
        let mut command = if self.isolated {
            self.isolate(&command)?
        } else {
            command
        };
        command.stdin(Stdio::null());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let status = {
            let mut relay = relay::Relay::new()?;
            command
                .stdout(relay.to(std::io::stdout())?)
                .stderr(relay.to(std::io::stderr())?);
            command.status()
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let status = command.status();
        let status = status.map_err(|error| {
            if self.isolated {
                BuildError::from(SandboxError::Launch(error))
            } else {
                error.into()
            }
        })?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        fs::remove_dir_all(&work)?;
        let path = self.output_path();
        let tree_sha256 = output::digest(&path, &self.inputs)?;
        Ok(BuiltOutput {
            path,
            recipe_id: self.id.clone(),
            tree_sha256,
        })
    }
}

#[cfg(test)]
mod secret_tests {
    use super::{BuildError, SandboxError};
    use std::io;

    #[test]
    fn no_error_shows_the_secret_in_a_url() {
        let url = "https://user:SECRET@h.example/x?token=SECRET";
        let text = || format!("the replacement {url} is not in src");
        let io = || io::Error::other(text());
        let json = || serde_json::from_str::<bool>(&format!("{url:?}")).unwrap_err();
        for error in [
            BuildError::Json(json()),
            BuildError::DerivationJson {
                drv: "x.drv".into(),
                source: json(),
            },
            BuildError::Unsupported(text()),
            BuildError::Invalid(text()),
            BuildError::Sandbox(SandboxError::Launch(io::ErrorKind::Other.into())),
            BuildError::Io(io()),
            BuildError::Fixed {
                drv: "x.drv".into(),
                reason: text(),
            },
            BuildError::Cache(jdix_store::Error::Fetch {
                key: "x.narinfo".into(),
                source: io(),
            }),
            BuildError::Fetch {
                url: url.into(),
                source: io(),
            },
            BuildError::fetch(url, io()),
        ] {
            let shown = format!("{error} {error:?} {error:#?}");
            assert!(!shown.contains("SECRET"), "{shown}");
            assert!(
                shown.contains("https://***@h.example/x") || shown.contains("Sandbox"),
                "{shown}"
            );
        }
    }

    #[test]
    fn errors_without_a_secret_keep_their_form() {
        let error = BuildError::Unsupported("a \"b\"".into());
        assert_eq!(format!("{error:?}"), r#"Unsupported("a \"b\"")"#);
        let source = io::Error::new(io::ErrorKind::TimedOut, "late");
        let error = BuildError::fetch("https://h.example/x", source);
        assert_eq!(error.to_string(), "fetching https://h.example/x: late");
    }
}

#[cfg(test)]
mod printable_tests {
    use super::BuildError;
    use std::io;

    const NAME: &str = "a\u{1b}[2J\nerror: \u{202e}b'";
    const SHOWN: &str = r"a\u{1b}[2J\u{a}error: \u{202e}b'";

    #[test]
    fn no_text_of_a_derivation_controls_the_terminal() {
        let name = || NAME.to_owned();
        let io = || io::Error::other(NAME);
        let json = || <serde_json::Error as serde::de::Error>::custom(NAME);
        let cases = [
            (BuildError::Json(json()), 1),
            (
                BuildError::DerivationJson {
                    drv: name(),
                    source: json(),
                },
                2,
            ),
            (BuildError::Unsupported(name()), 1),
            (BuildError::Invalid(format!("bad store name {NAME}")), 1),
            (BuildError::Occupied(NAME.into()), 1),
            (BuildError::Output(NAME.into()), 1),
            (
                BuildError::Reference {
                    output: NAME.into(),
                    reference: name(),
                },
                2,
            ),
            (
                BuildError::OutputCycle {
                    output: name(),
                    from: name(),
                },
                2,
            ),
            (
                BuildError::Disallowed {
                    output: name(),
                    paths: vec![name(), name()],
                },
                3,
            ),
            (
                BuildError::TooLarge {
                    output: name(),
                    size: 2,
                    limit: 1,
                },
                1,
            ),
            (BuildError::Io(io()), 1),
            (
                BuildError::Fixed {
                    drv: name(),
                    reason: name(),
                },
                2,
            ),
            (
                BuildError::Cache(jdix_store::Error::Fetch {
                    key: name(),
                    source: io(),
                }),
                2,
            ),
        ];
        for (error, names) in cases {
            let text = error.to_string();
            assert_eq!(text.matches(SHOWN).count(), names, "{text:?}");
            assert_eq!(super::printable_text(&text), text);
        }
    }

    #[test]
    fn what_a_sandbox_tool_printed_keeps_its_lines() {
        use super::{SandboxError, SandboxHint};
        let (raw, shown) = ("one\n\u{1b}[2J\u{202e}two", "one\n\\u{1b}[2J\\u{202e}two");
        let setup = |message: &str| SandboxError::Setup {
            message: message.into(),
            hint: SandboxHint::Unknown,
        };
        for (error, same) in [
            (setup(raw), setup(shown)),
            (
                SandboxError::Launch(io::Error::other(raw)),
                SandboxError::Launch(io::Error::other(shown)),
            ),
            (
                SandboxError::Command(io::Error::other(raw)),
                SandboxError::Command(io::Error::other(shown)),
            ),
        ] {
            let text = BuildError::from(error).to_string();
            assert!(text.contains(shown), "{text:?}");
            assert_eq!(text, same.to_string());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_cleanup_shows_its_directory_on_one_line() {
        let error = BuildError::DevShellCleanup(Box::new(super::DevShellCleanup {
            directory: NAME.into(),
            outcome: Err(io::Error::other("x")),
            source: io::Error::other(NAME),
        }));
        let text = format!("could not remove development shell directory {SHOWN}: {SHOWN}");
        assert_eq!(error.to_string(), text);
    }

    #[test]
    fn what_a_setup_printed_keeps_its_lines() {
        let start = "development shell setup failed (exit status: 1): ";
        let error = BuildError::Invalid(format!("{start}one\n\ttwo\r\n\u{1b}[2J\u{202e}three"));
        let shown = "one\n\ttwo\r\n\\u{1b}[2J\\u{202e}three";
        let expected = format!("invalid build input: {start}{shown}");
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn ordinary_names_stay_as_they_are() {
        let error = BuildError::Disallowed {
            output: "out".into(),
            paths: vec!["/nix/store/a".into(), "é \"b\"".into()],
        };
        let text = r#"output out is not allowed to refer to /nix/store/a, é "b""#;
        assert_eq!(error.to_string(), text);
        let error = BuildError::Occupied("/s/é b".into());
        let text = "private build directory already exists: /s/é b";
        assert_eq!(error.to_string(), text);
    }
}

#[cfg(test)]
mod launch_tests {
    use super::{BuildError, SandboxError};
    use std::io::ErrorKind;

    #[test]
    fn only_errors_once_a_command_runs_may_have_launched() {
        let started = BuildError::from(SandboxError::Command(ErrorKind::Other.into()));
        assert!(started.may_have_launched());
        // A sandbox tool that fails its probe, or any check before the
        // command, never started it.
        let probe = BuildError::from(SandboxError::Launch(ErrorKind::NotFound.into()));
        assert!(!probe.may_have_launched());
        assert!(!BuildError::Invalid("expected a development command".into()).may_have_launched());
        #[cfg(target_os = "linux")]
        {
            let cleanup = |started| {
                BuildError::from(super::SnapshotCleanup {
                    directory: "/snapshot".into(),
                    started,
                    outcome: Err(ErrorKind::Other.into()),
                    source: ErrorKind::Other.into(),
                })
            };
            assert!(cleanup(true).may_have_launched());
            // Bubblewrap's recheck refused the command, and the staged
            // snapshot could not be removed: nothing started.
            assert!(!cleanup(false).may_have_launched());
        }
    }
}
