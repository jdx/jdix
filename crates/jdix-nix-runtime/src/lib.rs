//! Evaluate a locked, self-contained flake with an explicitly trusted Nix CLI.
//!
//! The caller supplies a local source snapshot, including any inputs. Nix copies
//! the snapshot into a disposable store, so keep credentials and unrelated files
//! outside it. No Git filtering is applied. A plan describes what Nix would build.
//! Its paths refer to the logical store, and the builder and its arguments are
//! untrusted data. They must never be run as a side effect of planning.
//!
//! # Private provisioning
//!
//! Linux x86-64 and AArch64 callers can use `NixRuntime::provision_linux`
//! to install and reuse a verified private runtime. The caller provides the
//! archive transport. No installer runs and no system store is needed.
//! Darwin still requires a separately trusted executable and dependencies.

#[cfg(unix)]
mod capture;
mod plan;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod provision;
mod sandbox;

pub use plan::{DerivationClosure, DerivationPlan};
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

/// An existing official Nix executable. The caller authenticates the binary and
/// its dependencies and keeps them in a trusted location for the runtime's lifetime.
pub struct NixRuntime {
    executable: PathBuf,
    #[cfg(target_os = "linux")]
    runtime_store: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    cleanup: sandbox::Cleanup,
}

impl NixRuntime {
    /// Require an absolute executable path to avoid PATH lookup and shell invocation.
    pub fn new(executable: impl AsRef<Path>) -> io::Result<Self> {
        let executable = executable.as_ref();
        if !executable.is_absolute() || !executable.metadata()?.is_file() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "expected an absolute Nix executable path",
            ));
        }
        Ok(Self {
            executable: executable.to_owned(),
            #[cfg(target_os = "linux")]
            runtime_store: None,
            #[cfg(target_os = "macos")]
            cleanup: sandbox::Cleanup::default(),
        })
    }

    /// Mount the verified runtime dependencies from an unpacked official
    /// Linux release at /nix/store, read-only inside the namespace. This lets
    /// the executable find its dynamic loader on a machine without system Nix.
    #[cfg(target_os = "linux")]
    pub fn with_linux_store(mut self, store: &Path) -> io::Result<Self> {
        if !store.is_absolute() || !store.metadata()?.is_dir() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "expected an absolute runtime store directory",
            ));
        }
        self.runtime_store = Some(store.to_owned());
        Ok(self)
    }

    /// Wait for pending macOS store cleanup and retry failed removals.
    /// Failures identify the affected directory and remain pending for retry.
    /// Drop makes a final best-effort attempt. Call this before shutdown to
    /// handle failures explicitly, independently of later planning requests.
    #[cfg(target_os = "macos")]
    /// Exclusive access keeps this drain separate from live evaluations.
    pub fn finish_cleanup(&mut self) -> io::Result<()> {
        self.cleanup.finish()
    }

    /// Resolve one `packages.<system>.<package>` derivation. Both components
    /// must be simple attribute names. Select `default` explicitly when desired.
    ///
    /// Uses Bubblewrap on Linux and sandbox-exec on macOS. Missing isolation,
    /// inputs, stale locks, import from derivation, and unsupported JSON fail
    /// the request. The Nix process has a two-minute deadline and a
    /// 16 MiB limit per output stream. Hosts accepting untrusted sources must
    /// also supervise memory, CPU and scratch space. On macOS, timeout
    /// cleanup runs in the background. Call `finish_cleanup` to check the result.
    /// If the host is killed,
    /// private macOS `mise-pkg-nix-*` directories may survive in /private/tmp.
    /// Only reclaim a directory once its owner and job termination are known.
    /// Tested with the version 4 format from Nix 2.35 and 2.36.
    pub fn plan(&self, source: &Path, system: &str, package: &str) -> io::Result<DerivationPlan> {
        let source = checked_source(source, system, package)?;
        let stdout = sandbox::evaluate(self, &source, system, package, false)?;
        DerivationPlan::parse(&stdout, system)
    }

    /// Resolve the same derivation as [Self::plan] together with every
    /// derivation in its build closure, using `nix derivation show --recursive`.
    /// The same isolation, limits and failure conditions apply. Intended for
    /// comparing evaluators: the closure is untrusted data and grants no
    /// authority to build or fetch anything.
    pub fn plan_closure(
        &self,
        source: &Path,
        system: &str,
        package: &str,
    ) -> io::Result<DerivationClosure> {
        let source = checked_source(source, system, package)?;
        let stdout = sandbox::evaluate(self, &source, system, package, true)?;
        DerivationClosure::parse(&stdout, system)
    }
}

fn checked_source(source: &Path, system: &str, package: &str) -> io::Result<PathBuf> {
    for component in [system, package] {
        if component.is_empty()
            || !component
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid Nix system or package attribute",
            ));
        }
    }
    let source = source.canonicalize()?;
    for name in ["flake.nix", "flake.lock"] {
        if !source.join(name).symlink_metadata()?.is_file() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("expected a regular {name} file"),
            ));
        }
    }
    Ok(source)
}

// --offline alone still permits Nix fetchers to access the network. Production
// callers must place this command inside the platform sandbox.
#[cfg(unix)]
fn run_nix(
    mut command: Command,
    work: &Path,
    system: &str,
    package: &str,
    recursive: bool,
) -> io::Result<Vec<u8>> {
    command
        .env_clear()
        .env("HOME", work)
        .env("TMPDIR", work)
        .env("NIX_CONF_DIR", work.join("empty"))
        .env("NIX_USER_CONF_FILES", work.join("empty/nix.conf"))
        .env("XDG_CONFIG_DIRS", work.join("empty"))
        .env("NIX_REMOTE", work.join("root"))
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "derivation",
            "show",
            "--offline",
            "--pure-eval",
            "--no-accept-flake-config",
            "--no-use-registries",
            // Adding --no-write-lock-file permits in-memory lock changes on Nix 2.36.
            "--no-update-lock-file",
            "--no-eval-cache",
            "--no-substitute",
            "--option",
            "substituters",
            "",
            "--option",
            "builders",
            "",
            "--option",
            "max-jobs",
            "0",
            "--option",
            "allow-import-from-derivation",
            "false",
        ])
        .args(recursive.then_some("--recursive"))
        .arg(format!("path:.#.packages.{system}.{package}"));
    // The sandbox gets only the descriptors it needs.
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    let output = capture::run(
        command,
        std::time::Duration::from_secs(120),
        16 * 1024 * 1024,
    )?;
    if !output.status.success() {
        return Err(Error::other(format!(
            "Nix planning failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

#[cfg(all(test, unix))]
mod tests;
