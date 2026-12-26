//! Run only a signed Go toolchain to produce a pinned vendor directory.

use super::CachedProgram;
use crate::derivation::store::{private_dir, store_dir, store_name};
use crate::derivation::{host_system, supplied_nar_hash};
use crate::relay::Relay;
use crate::sources::SourceNar;
use crate::{BuildError, GoProxyInput, LocalFlake, SandboxError, check_sandbox, sandbox};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::source::nar_from_directory;
use jdix_store::{identity, install_fixed_nar_verbatim, install_source_verbatim};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

/// Most files and directories of a vendor directory, itself included.
pub(in crate::closure) const MAX_ENTRIES: usize = 400_000;

/// Encode a vendor directory of up to `most` files and directories.
pub(in crate::closure) fn vendor_nar(vendor: &Path, most: usize) -> io::Result<Vec<u8>> {
    let mut entries = 1;
    let nar = nar_from_directory(vendor, |_| {
        entries += 1;
        entries <= most
    })?;
    if entries > most {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Go vendor directory has more than {most} files and directories"),
        ));
    }
    Ok(nar)
}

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
    /// Maximum total capacity of the dedicated output tmpfs, rounded down
    /// to whole system pages. Must be at least one page.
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
    /// Pass (store, work) as private directories. Only the launcher writes
    /// its status file under work. Bubblewrap creates a dedicated tmpfs
    /// inside the sandbox for all output files together (512 MiB by default).
    /// Linux must allow opening the child's output through /proc/PID/root.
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
        let empty = BTreeMap::new();
        self.vendor_go_modules_trusted_with_sources(
            (closure, drv),
            toolchain,
            proxy,
            directories,
            limits,
            &empty,
        )
    }

    pub(in crate::closure) fn vendor_go_modules_trusted_with_sources(
        &self,
        (closure, drv): (&FlakeClosure, &str),
        toolchain: &CachedProgram,
        proxy: &GoProxyInput,
        directories: (&Path, &Path),
        limits: GoVendorLimits,
        extra_sources: &BTreeMap<String, SourceNar<'_>>,
    ) -> Result<GoVendorOutput, BuildError> {
        let toolchain = &toolchain.0;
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
        // A private store, or the system store.
        store_dir(store)?;
        private_dir(work)?;
        crate::closure::validate_imported_outputs(&closure.imported_outputs)?;
        for object in &toolchain.objects {
            if let Some(expected) = closure.imported_outputs.get(&object.store_path)
                && &object.nar_hash != expected
            {
                return Err(BuildError::Invalid(format!(
                    "Go toolchain closure has NAR hash {} for generated import {}, expected {expected}",
                    object.nar_hash, object.store_path
                )));
            }
        }
        let VendorRecipe {
            source,
            source_nar,
            output,
            pin,
            environment,
        } = self.vendor_recipe_with_sources(closure, drv, &toolchain.executable, extra_sources)?;
        check_sandbox()?;
        let source = source_nar.install(store, source, false)?;
        let proxy_path =
            identity::nar("offline-go-proxy", Sha256::digest(proxy.nar()).into(), &[])?;
        let proxy = install_source_verbatim(store, &proxy_path, proxy.nar())?;
        let (command, mount) = sandbox::go_vendor_command(
            &toolchain.executable,
            &toolchain.objects,
            (&source.path, &proxy.path),
            work,
            &environment,
            limits,
        )?;
        let deadline = Instant::now()
            .checked_add(limits.wall_time)
            .ok_or_else(|| BuildError::Invalid("invalid Go vendor wall time".into()))?;
        let volume = run(command, mount, deadline)?;
        let vendor = Path::new(&format!("/proc/self/fd/{}", volume.as_raw_fd())).join("vendor");
        if !fs::symlink_metadata(&vendor)?.is_dir() {
            return Err(BuildError::Output(vendor));
        }
        let nar = vendor_nar(&vendor, MAX_ENTRIES)?;
        install_fixed_nar_verbatim(store, output, pin, &nar)?;
        Ok(GoVendorOutput {
            store_path: output.to_owned(),
            nar,
        })
    }

    pub(in crate::closure) fn vendor_recipe_with_sources<'a>(
        &'a self,
        closure: &'a FlakeClosure,
        drv: &str,
        executable: &'a Path,
        extra_sources: &BTreeMap<String, SourceNar<'a>>,
    ) -> Result<VendorRecipe<'a>, BuildError> {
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
        let source_nar = sources
            .get(source)
            .map(|nar| SourceNar::from(*nar))
            .or_else(|| extra_sources.get(source).copied())
            .ok_or_else(unsupported)?;

        let root = executable
            .parent()
            .and_then(Path::parent)
            .ok_or_else(unsupported)?;
        let root_path = root.to_str().ok_or_else(unsupported)?;
        store_name(root_path)?;
        if !executable.ends_with("bin/go")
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

        Ok(VendorRecipe {
            source,
            source_nar,
            output,
            pin,
            environment: GoVendorEnv { root, arch, cgo },
        })
    }
}

pub(in crate::closure) struct VendorRecipe<'a> {
    pub(in crate::closure) source: &'a str,
    pub(in crate::closure) source_nar: SourceNar<'a>,
    pub(in crate::closure) output: &'a str,
    pin: jdix_store::derivation::FixedHash,
    environment: GoVendorEnv<'a>,
}

fn unsupported() -> BuildError {
    BuildError::Unsupported(
        "expected a root-module Go vendor derivation with a verified source".into(),
    )
}

/// Run the vendor command and return its output directory.
fn run(
    mut command: Command,
    mount: sandbox::GoVendorMount,
    deadline: Instant,
) -> Result<fs::File, BuildError> {
    let mut relay = Relay::new()?;
    command
        .stdout(relay.to(io::stdout())?)
        .stderr(relay.to(io::stderr())?);
    let child = command.spawn().map_err(SandboxError::Launch)?;
    drop(command);
    let output = wait(child, mount, deadline);
    // Time for the last lines, also after the deadline.
    relay.finish_by(deadline.max(Instant::now() + Duration::from_secs(1)));
    output
}

fn wait(
    mut child: Child,
    mut mount: sandbox::GoVendorMount,
    deadline: Instant,
) -> Result<fs::File, BuildError> {
    use rustix::process::{Pid, Signal, kill_process_group};

    let mut output = None;
    let result = (|| loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Go vendoring timed out").into());
        }
        if output.is_none()
            && let Some(volume) = mount.try_open()?
        {
            if Instant::now() >= deadline {
                continue;
            }
            mount.release()?;
            output = Some(volume);
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    })();
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            // Before exec, the namespace child can still be blocked on the
            // release pipe without a parent-death signal. Closing the writer
            // would release it. Kill the group while the monitor is unreaped.
            let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
            let _ = child.kill();
            child.wait()?;
            return Err(error);
        }
    };
    if !status.success() {
        return Err(BuildError::Failed(status));
    }
    output.ok_or_else(|| BuildError::Invalid("missing vendor output mount".into()))
}

#[cfg(test)]
#[test]
fn the_vendor_command_gets_no_terminal() {
    use crate::test_support::terminal;
    if crate::check_sandbox().is_err() {
        return;
    }
    let tool = tempfile::tempdir().unwrap();
    let probe = tool.path().join("probe");
    if !terminal::compile_probe(&probe) {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let store_path = "/nix/store/11111111111111111111111111111111-probe";
        let object = crate::LocalObject {
            store_path: store_path.into(),
            nar_hash: format!("sha256:{}", "0".repeat(52)),
            path: tool.path().into(),
            references: Default::default(),
        };
        let root = Path::new(store_path);
        let limits = GoVendorLimits::default();
        let (command, mount) = sandbox::go_vendor_command(
            &root.join("probe"),
            &[object],
            (dirs[0].path(), dirs[0].path()),
            dirs[1].path(),
            &GoVendorEnv {
                root,
                arch: "amd64",
                cgo: "0",
            },
            limits,
        )
        .unwrap();
        run(command, mount, Instant::now() + limits.wall_time).unwrap();
        return;
    };
    terminal::check(&shown, 1);
}

#[test]
#[ignore = "requires Linux Bubblewrap"]
fn timeout_before_release_does_not_start_the_vendor_command() {
    use std::process::Stdio;

    let input = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (mut command, mount) = sandbox::go_vendor_command(
        Path::new("/missing-go"),
        &[],
        (input.path(), input.path()),
        work.path(),
        &GoVendorEnv {
            root: Path::new("/tool"),
            arch: "amd64",
            cgo: "0",
        },
        GoVendorLimits::default(),
    )
    .unwrap();
    // A child released by EOF would attempt exec and report the missing binary.
    let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
    drop(command);
    let stderr = child.stderr.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while mount.try_open().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let result = wait(child, mount, Instant::now());
    assert!(matches!(result, Err(BuildError::Io(err)) if err.kind() == io::ErrorKind::TimedOut));
    let message = io::read_to_string(stderr).unwrap();
    assert!(!message.contains("missing-go"), "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vendor_directory_with_too_many_entries_is_refused() {
        let vendor = crate::test_support::temp_dir();
        fs::create_dir(vendor.path().join("m")).unwrap();
        fs::write(vendor.path().join("m/a.go"), "package m").unwrap();
        fs::write(vendor.path().join("modules.txt"), "").unwrap();
        let all = nar_from_directory(vendor.path(), |_| true).unwrap();
        assert_eq!(vendor_nar(vendor.path(), 4).unwrap(), all);
        for most in [1, 3] {
            let error = vendor_nar(vendor.path(), most).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        }
    }
}
