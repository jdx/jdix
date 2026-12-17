//! Build a trusted Nix package in a private prefix.
//!
//! The caller owns evaluation, verification, relocation (including scripts and
//! symlinks) and publication for pre-evaluated plans. [BuildPlan::from_locked_flake]
//! and [BuildPlan::from_locked_flake_bundle] evaluate pinned inputs in memory.
//! These constructors and [BuildPlan::from_runtime] require the host sandbox:
//! Bubblewrap on Linux, `sandbox-exec` (Seatbelt) on macOS. [check_sandbox]
//! reports whether it works on this host and why not.
//! [BuildPlan::from_json] relies on caller-provided isolation.
//! [FlakeSources::plan_package] inspects a package from pinned input archives
//! offline. Its result cannot be passed to a [BuildPlan]. [FetchedSources]
//! downloads those archives through a caller-supplied transport.
//! Only execute trusted code. The caller owns resource limits.
//!
//! [BuildGraph] schedules a v4 graph directly on Linux or macOS. Supply staged inputs from
//! the same verified graph. Keep their entire closures immutable and live for
//! the lifetime of the output. Return values describe local builds only.
//!
//! This first subset excludes structured attributes, dynamic inputs, fixed and
//! content-addressed outputs, custom sandbox requests and reference checks.
//! The output must be a regular file or directory. The audit rejects dangling
//! links, links outside the output and staged closure, and literal scratch or
//! `/nix/store/` references in regular files. This conservative byte scan can
//! reject harmless strings and cannot discover computed runtime references.

mod derivation;
mod output;
mod paths;
mod runtime;
mod sandbox;
mod sources;

pub use derivation::{BuildCache, BuildGraph, LockedFlake, LockedFlakeBundle, StagedBuilder};
pub use sandbox::{SandboxCheck, SandboxError, SandboxHint, check_sandbox};
pub use sources::{BoundSource, FetchedSources, FlakeSources};

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("invalid or unsupported derivation JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported derivation: {0}")]
    Unsupported(String),
    #[error("invalid build input: {0}")]
    Invalid(String),
    #[error("private build directory already exists: {0}")]
    Occupied(PathBuf),
    #[error("builder failed with {0}")]
    Failed(ExitStatus),
    #[error("invalid private output: {0}")]
    Output(PathBuf),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("private build I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("fetching {url}: {source}")]
    Fetch {
        url: String,
        #[source]
        source: std::io::Error,
    },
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

    /// Run synchronously, inheriting stdout and stderr. The caller must trust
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
        let status = if self.isolated {
            self.isolate(&command)?
                .stdin(Stdio::null())
                .status()
                .map_err(SandboxError::Launch)?
        } else {
            command.stdin(Stdio::null()).status()?
        };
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
