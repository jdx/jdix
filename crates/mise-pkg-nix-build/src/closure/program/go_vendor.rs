//! Run only a signed Go toolchain to produce a pinned vendor directory.

use super::CachedProgram;
use crate::derivation::{host_system, store::private_dir, store::store_name, supplied_nar_hash};
use crate::{BuildError, GoProxyInput, LocalFlake, SandboxError, check_sandbox, sandbox};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::source::nar_from_directory;
use mise_pkg_store::{identity, install_fixed_nar, install_source};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

/// Hard resource limits for an isolated Go vendoring operation.
#[derive(Clone, Copy, Debug)]
pub struct GoVendorLimits {
    /// Time until the sandbox is terminated.
    pub wall_time: Duration,
    /// CPU seconds available to each process.
    pub cpu_seconds: u64,
    /// Virtual address space available to each process.
    pub address_space_bytes: u64,
    /// Maximum size of one file written by the tool.
    pub file_bytes: u64,
    /// Maximum total capacity of the dedicated work tmpfs.
    pub work_bytes: u64,
}

impl Default for GoVendorLimits {
    fn default() -> Self {
        Self {
            wall_time: Duration::from_secs(60),
            cpu_seconds: 45,
            address_space_bytes: 4 << 30,
            file_bytes: 128 << 20,
            work_bytes: 512 << 20,
        }
    }
}

/// Verified bytes for one recursive Go vendor output.
pub struct GoVendorOutput {
    /// The original fixed-output store path.
    pub store_path: String,
    /// Complete canonical NAR of the vendor directory.
    pub nar: Vec<u8>,
}

pub(crate) struct GoVendorEnv<'a> {
    pub(crate) root: &'a Path,
    pub(crate) arch: &'a str,
    pub(crate) cgo: &'a str,
}

impl LocalFlake {
    /// Realize one explicitly selected recursive Go vendor output from an
    /// authenticated flake closure. This supports the ordinary root-module
    /// `go mod vendor` recipe using a source tree carried by the closure.
    ///
    /// Structured attributes are unsupported. The recipe and its native
    /// inputs must be recorded as ordinary environment strings.
    ///
    /// Supply the declared Go toolchain as an authenticated [CachedProgram]
    /// selecting its `bin/go`. The source, proxy input and signed toolchain
    /// are read-only during execution. Use a private store and work directory
    /// under trusted, stable ancestors. Keep the cached program and its
    /// closure immutable throughout the call. The isolated command uses a
    /// local file proxy and runs under Linux Bubblewrap and `prlimit`.
    ///
    /// Pass (store, work) as directories. Provide a dedicated size-limited
    /// Linux tmpfs for work (512 MiB by default, e.g. a private Bubblewrap
    /// `--size 536870912 --tmpfs /work` mount). Its filesystem capacity
    /// bounds all output files together before the NAR is checked.
    ///
    /// The successful NAR matches the derivation's exact output digest and
    /// store path. It can be passed to [Self::plan_with_fixed_nars].
    pub fn vendor_go_modules_trusted(
        &self,
        closure: &FlakeClosure,
        drv: &str,
        toolchain: &CachedProgram,
        proxy: &GoProxyInput,
        directories: (&Path, &Path),
        limits: GoVendorLimits,
    ) -> Result<GoVendorOutput, BuildError> {
        let max_scalar = i64::MAX as u64;
        if limits.wall_time.is_zero()
            || [
                limits.cpu_seconds,
                limits.address_space_bytes,
                limits.file_bytes,
                limits.work_bytes,
            ]
            .into_iter()
            .any(|value| value == 0 || value > max_scalar)
        {
            return Err(BuildError::Invalid("invalid Go vendor limits".into()));
        }
        let (store, work) = directories;
        private_dir(store)?;
        private_dir(work)?;
        let node = closure
            .derivations
            .get(drv)
            .ok_or_else(|| BuildError::Invalid("unknown Go vendor derivation".into()))?;
        let drv_name = store_name(drv)?;
        let output = node.outputs.get("out").ok_or_else(unsupported)?;
        let pin = supplied_nar_hash(drv_name, &node.json.to_string(), output)?;
        let env = &node.json["env"];
        if node.outputs.len() != 1
            || node.json["system"].as_str() != Some(&host_system())
            || !drv_name.ends_with("-go-modules.drv")
            || !matches!(env["modRoot"].as_str(), Some("." | "./"))
            || env["GOOS"].as_str() != Some("linux")
            || !env["buildPhase"].as_str().is_some_and(|phase| {
                phase
                    .lines()
                    .any(|line| line == "go mod vendor" || line.starts_with("go mod vendor "))
            })
            || [
                "proxyVendor",
                "preBuild",
                "postBuild",
                "preInstall",
                "postInstall",
            ]
            .into_iter()
            .any(|key| !matches!(env[key].as_str(), None | Some("")))
        {
            return Err(unsupported());
        }
        let arch = match env["GOARCH"].as_str() {
            Some(value @ ("amd64" | "arm64")) => value,
            _ => return Err(unsupported()),
        };
        let cgo = match env["CGO_ENABLED"].as_str() {
            Some(value @ ("0" | "1")) => value,
            _ => return Err(unsupported()),
        };
        let source = env["src"].as_str().ok_or_else(unsupported)?;
        let source_name = store_name(source)?;
        if !node.json["inputs"]["srcs"]
            .as_array()
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.as_str() == Some(source_name))
            })
        {
            return Err(unsupported());
        }
        let sources = self.plan_sources(closure)?;
        let source_nar = sources.get(source).ok_or_else(unsupported)?;

        let root = toolchain
            .executable
            .parent()
            .and_then(Path::parent)
            .ok_or_else(unsupported)?;
        let root_path = root.to_str().ok_or_else(unsupported)?;
        store_name(root_path)?;
        if !toolchain.executable.ends_with("bin/go")
            || !env["nativeBuildInputs"].as_str().is_some_and(|inputs| {
                inputs
                    .split_ascii_whitespace()
                    .any(|input| input == root_path)
            })
            || !node.json["inputs"]["drvs"]
                .as_object()
                .is_some_and(|inputs| {
                    inputs.iter().any(|(drv, dep)| {
                        closure
                            .derivations
                            .get(&format!("/nix/store/{drv}"))
                            .is_some_and(|input| {
                                dep["outputs"].as_array().is_some_and(|outputs| {
                                    outputs.iter().filter_map(serde_json::Value::as_str).any(
                                        |out| {
                                            input
                                                .outputs
                                                .get(out)
                                                .is_some_and(|path| path == root_path)
                                        },
                                    )
                                })
                            })
                    })
                })
        {
            return Err(BuildError::Invalid(
                "Go toolchain is not a declared input".into(),
            ));
        }

        check_work_volume(work, limits.work_bytes)?;
        check_sandbox()?;
        let source = install_source(store, source, source_nar)?;
        let proxy_path =
            identity::nar("offline-go-proxy", Sha256::digest(proxy.nar()).into(), &[])?;
        let proxy = install_source(store, &proxy_path, proxy.nar())?;
        let output_dir = tempfile::Builder::new()
            .prefix("go-vendor-")
            .tempdir_in(work)?;
        let environment = GoVendorEnv { root, arch, cgo };
        let mut command = sandbox::go_vendor_command(
            &toolchain.executable,
            &toolchain.objects,
            (&source.path, &proxy.path),
            output_dir.path(),
            &environment,
            limits,
        )?;
        let deadline = Instant::now()
            .checked_add(limits.wall_time)
            .ok_or_else(|| BuildError::Invalid("invalid Go vendor wall time".into()))?;
        let child = command.spawn().map_err(SandboxError::Launch)?;
        let status = wait(child, deadline)?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        let vendor = output_dir.path().join("vendor");
        if !fs::symlink_metadata(&vendor)?.is_dir() {
            return Err(BuildError::Output(vendor));
        }
        let nar = nar_from_directory(&vendor, |_| true)?;
        install_fixed_nar(store, output, pin, &nar)?;
        Ok(GoVendorOutput {
            store_path: output.clone(),
            nar,
        })
    }
}

fn check_work_volume(work: &Path, limit: u64) -> Result<(), BuildError> {
    // Linux TMPFS_MAGIC (linux/magic.h). Check the capacity, not free
    // space, which could increase while Go is running. An unlimited tmpfs
    // reports zero blocks.
    let volume = rustix::fs::statfs(work).map_err(io::Error::from)?;
    if volume.f_type != 0x0102_1994
        || volume.f_bsize <= 0
        || volume.f_blocks == 0
        || volume.f_blocks > limit / volume.f_bsize as u64
    {
        return Err(BuildError::Invalid(format!(
            "Go vendor work requires a dedicated tmpfs limited to {limit} bytes or less"
        )));
    }
    Ok(())
}

fn unsupported() -> BuildError {
    BuildError::Unsupported(
        "expected a root-module Go vendor derivation with a verified source".into(),
    )
}

fn wait(mut child: Child, deadline: Instant) -> io::Result<ExitStatus> {
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break io::Error::new(io::ErrorKind::TimedOut, "Go vendoring timed out");
                }
                thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(error) => break error,
        }
    };
    let _ = child.kill();
    child.wait()?;
    Err(result)
}
