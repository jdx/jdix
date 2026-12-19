//! Bubblewrap isolation for Linux builds.

#[cfg(target_os = "linux")]
use super::Workspace;
#[cfg(target_os = "linux")]
mod snapshot;
use super::{SandboxCheck, SandboxError, SandboxHint, diagnostic, launch_failure};
use crate::{BuildError, BuildPlan, StorePlan};
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) const LAUNCHER: &str = "/usr/bin/bwrap";
pub(super) const NAME: &str = "Bubblewrap";
pub(super) const LAUNCH_ADVICE: &str = " (install Bubblewrap to build locally)";

/// Namespaces and mounts shared by every build and by [super::check_sandbox]. Like
/// Nix's sandbox, every build runs in a new user namespace as uid 1000 and
/// gid 100 with the host name `localhost`, so the check requests them too.
const ISOLATION: [&str; 16] = [
    "--die-with-parent",
    "--new-session",
    "--unshare-all",
    "--unshare-user",
    "--uid",
    "1000",
    "--gid",
    "100",
    "--hostname",
    "localhost",
    "--cap-drop",
    "ALL",
    "--dev",
    "/dev",
    "--proc",
    "/proc",
];

impl SandboxHint {
    /// The hint for a setup failure: its own message first, then the host.
    fn for_failure(message: &str) -> Self {
        if message.contains("Can't set hostname") {
            Self::Hostname
        } else {
            Self::detect(message)
        }
    }

    fn detect(stderr: &str) -> Self {
        Self::classify(
            stderr,
            |path| Path::new(path).exists(),
            |path| fs::read_to_string(path).ok(),
        )
    }

    /// Classify a setup failure from Bubblewrap's message, this process's
    /// AppArmor label, sysctls and container markers.
    fn classify(
        stderr: &str,
        exists: impl Fn(&str) -> bool,
        read: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let sysctl = |path| read(path).map(|value| value.trim().to_owned());
        // AppArmor labels a process that runs in a user namespace it
        // restricted, including every process inside a Bubblewrap sandbox on
        // Ubuntu: "unprivileged_userns (enforce)" or
        // "bwrap//&unpriv_bwrap (enforce)". Match those profile names, not a
        // substring, so another profile with a similar name isn't taken for
        // them. Profile names may contain spaces, so drop only the final
        // " (mode)".
        let nested = sysctl("/proc/self/attr/apparmor/current").is_some_and(|label| {
            let stack = match label.strip_suffix(')') {
                Some(rest) => rest
                    .rsplit_once(" (")
                    .map_or(label.as_str(), |(stack, _)| stack),
                None => label.as_str(),
            };
            stack
                .split("//&")
                .any(|profile| matches!(profile, "unprivileged_userns" | "unpriv_bwrap"))
        });
        // Bubblewrap reports ENOSPC from clone(2) this way: one of the
        // namespace limits it needs (user, mount, pid, net, ipc, uts or
        // cgroup) is zero or used up here, the nesting depth is reached, or a
        // parent sandbox (bwrap --disable-userns, a nested container) allows
        // no more.
        let exhausted = stderr.contains("max_*_namespaces exceeded");
        // A disabled namespace sysctl blocks Bubblewrap whatever the container
        // allows, so it takes precedence over container markers.
        if exhausted
            || sysctl("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
            || sysctl("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
        {
            Self::UserNamespacesDisabled
        } else if exists("/.dockerenv") {
            Self::Docker
        } else if exists("/run/.containerenv") {
            Self::Container
        } else if nested {
            Self::Nested
        } else if sysctl("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref()
            == Some("1")
        {
            Self::AppArmor
        } else {
            Self::Unknown
        }
    }
}

/// Bubblewrap exits with status 1 for its own failures, including a failed
/// `execvp` of the command after setup. Any other status comes from the
/// command itself, for example 127 from a dynamic loader.
fn setup_failure(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(1) || stderr.contains("bwrap: execvp ") {
        return None;
    }
    Some(diagnostic(stderr, "bwrap exited with status 1"))
}

pub(super) fn probe() -> Result<SandboxCheck, SandboxError> {
    let host_true = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).is_file());
    if let Some(program) = host_true
        && let Ok(output) = run_probe(true, program)
        && output.status.success()
    {
        return Ok(SandboxCheck::Verified);
    }
    // Nothing is mounted at this path, so a working sandbox reaches a failed
    // `execvp`. Only a failure before that point refuses a build.
    let output = match run_probe(false, "/usr/bin/true") {
        Ok(output) => output,
        Err(error) => return launch_failure(error),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    match setup_failure(output.status.code(), &stderr) {
        Some(message) => Err(SandboxError::Setup {
            hint: SandboxHint::for_failure(&message),
            message,
        }),
        None => Ok(SandboxCheck::Unverified),
    }
}

fn sandbox_command() -> Command {
    guarded_sandbox(Command::new(LAUNCHER))
}

fn guarded_sandbox(mut command: Command) -> Command {
    command.env_clear().args(ISOLATION);
    // Mark ambient descriptors before adding any explicit mount mappings.
    #[cfg(target_os = "linux")]
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    command
}

fn run_probe(system: bool, program: &str) -> io::Result<std::process::Output> {
    let mut command = sandbox_command();
    if system {
        for dir in ["/usr", "/bin", "/lib", "/lib64"] {
            command.args(["--ro-bind-try", dir, dir]);
        }
    }
    command
        .args(["--remount-ro", "/", "--", program])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
}

pub(super) fn isolate(plan: &BuildPlan, builder: &Command) -> Result<Command, BuildError> {
    let mut sandbox = sandbox_command();
    for path in &plan.inputs {
        if path.is_symlink() {
            sandbox.arg("--symlink").arg(path.read_link()?).arg(path);
        } else {
            sandbox.arg("--ro-bind").arg(path).arg(path);
        }
    }
    sandbox
        .arg("--bind")
        .arg(&plan.directory)
        .arg(&plan.directory)
        .args(["--remount-ro", "/", "--chdir"])
        .arg(plan.directory.join("work"));
    // Apply derivation variables only inside the sandbox. In particular,
    // loader settings must never reach the host's Bubblewrap executable.
    for (key, value) in builder.get_envs() {
        if let Some(value) = value {
            sandbox.arg("--setenv").arg(key).arg(value);
        }
    }
    sandbox
        .arg("--")
        .arg(builder.get_program())
        .args(builder.get_args());
    Ok(sandbox)
}

#[cfg(target_os = "linux")]
pub(crate) fn program_command(
    executable: &Path,
    objects: &[crate::LocalObject],
) -> Result<Command, BuildError> {
    let mut sandbox = sandbox_command();
    sandbox.args([
        "--clearenv",
        "--remount-ro",
        "/proc",
        "--dir",
        "/nix/store",
        "--size",
        "67108864",
        "--tmpfs",
        "/tmp",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "TMPDIR",
        "/tmp",
    ]);
    mount_verified_objects(&mut sandbox, objects)?;
    sandbox
        .args(["--remount-ro", "/", "--chdir", "/tmp", "--"])
        .arg(executable);
    Ok(sandbox)
}

#[cfg(target_os = "linux")]
fn mount_verified_objects(
    sandbox: &mut Command,
    objects: &[crate::LocalObject],
) -> Result<(), BuildError> {
    for entry in objects {
        let meta = entry.path.symlink_metadata()?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(BuildError::Invalid(format!(
                "expected a regular store object at {}",
                entry.path.display()
            )));
        }
        sandbox
            .arg("--ro-bind")
            .arg(&entry.path)
            .arg(&entry.store_path);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn vendor_tmpfs_size(limit: u64) -> Result<u64, BuildError> {
    // Linux rounds size up to a page, and a zero size removes the limit.
    let page = rustix::param::page_size() as u64;
    if limit < page {
        return Err(BuildError::Invalid(format!(
            "Go vendor tmpfs requires at least one page ({page} bytes)"
        )));
    }
    Ok(limit - limit % page)
}

#[cfg(target_os = "linux")]
pub(crate) fn go_vendor_command(
    executable: &Path,
    objects: &[crate::LocalObject],
    inputs: (&Path, &Path),
    work: &Path,
    env: &crate::closure::GoVendorEnv<'_>,
    limits: crate::GoVendorLimits,
) -> Result<(Command, GoVendorMount), BuildError> {
    use command_fds::{CommandFdExt, FdMapping};
    use std::os::unix::process::CommandExt;

    let (source, proxy) = inputs;
    let capacity = vendor_tmpfs_size(limits.work_bytes)?;
    let status = tempfile::NamedTempFile::new_in(work)?;
    let marker = Path::new("/output").join(status.path().file_name().unwrap());
    let (reader, release) = io::pipe()?;
    let mut limited = Command::new("/usr/bin/prlimit");
    limited
        .process_group(0)
        .arg(format!("--as={}", limits.address_space_bytes))
        .arg(format!("--cpu={}", limits.cpu_seconds))
        .arg(format!("--fsize={}", limits.file_bytes))
        .args(["--core=0", "--", LAUNCHER]);
    let mut sandbox = guarded_sandbox(limited);
    sandbox.args([
        "--clearenv",
        "--disable-userns",
        "--remount-ro",
        "/proc",
        "--dir",
        "/nix/store",
        "--size",
        "536870912",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/tmp/home",
    ]);
    for (key, value) in [
        ("HOME", "/tmp/home"),
        ("TMPDIR", "/tmp"),
        ("GOPATH", "/tmp/gopath"),
        ("GOMODCACHE", "/tmp/modcache"),
        ("GOCACHE", "/tmp/gocache"),
        ("GOPROXY", "file:///proxy"),
        ("GOSUMDB", "off"),
        ("GOVCS", "*:off"),
        ("GOTOOLCHAIN", "local"),
        ("GOENV", "off"),
        ("GO111MODULE", "on"),
        ("GOWORK", "off"),
        ("GOOS", "linux"),
        ("GOARCH", env.arch),
        ("CGO_ENABLED", env.cgo),
        ("GOMAXPROCS", "2"),
    ] {
        sandbox.args(["--setenv", key, value]);
    }
    sandbox
        .args(["--setenv", "GOROOT"])
        .arg(env.root.join("share/go"))
        .args(["--setenv", "PATH"])
        .arg(env.root.join("bin"));
    mount_verified_objects(&mut sandbox, objects)?;
    sandbox
        .arg("--ro-bind")
        .arg(source)
        .arg("/project")
        .arg("--ro-bind")
        .arg(proxy)
        .arg("/proxy")
        .arg("--size")
        .arg(capacity.to_string())
        .args(["--tmpfs", "/output", "--dir"])
        .arg(&marker)
        .args(["--info-fd", "3", "--block-fd", "4"])
        .args(["--remount-ro", "/", "--chdir", "/project", "--"])
        .arg(executable)
        .args(["mod", "vendor", "-o", "/output/vendor"])
        .stdin(Stdio::null());
    sandbox
        .fd_mappings(vec![
            FdMapping {
                parent_fd: status.as_file().try_clone()?.into(),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: reader.into(),
                child_fd: 4,
            },
        ])
        .map_err(io::Error::other)?;
    Ok((
        sandbox,
        GoVendorMount {
            status,
            release,
            limit: capacity,
        },
    ))
}

/// Pin the sandbox's output filesystem before letting Go run. A directory
/// descriptor keeps it readable even after the mount namespace disappears.
#[cfg(target_os = "linux")]
pub(crate) struct GoVendorMount {
    status: tempfile::NamedTempFile,
    release: io::PipeWriter,
    limit: u64,
}

#[cfg(target_os = "linux")]
impl GoVendorMount {
    pub(crate) fn try_open(&self) -> Result<Option<fs::File>, BuildError> {
        use std::os::unix::fs::FileExt;

        #[derive(serde::Deserialize)]
        struct Status {
            #[serde(rename = "child-pid")]
            pid: u32,
        }
        // Bubblewrap writes the PID before switching roots. Wait for the
        // unique marker created on the new tmpfs, under the same deadline.
        let mut buf = [0; 4096];
        let n = self.status.as_file().read_at(&mut buf, 0)?;
        let status: Status = match serde_json::from_slice(&buf[..n]) {
            Ok(status) => status,
            Err(e) if e.is_eof() && n < buf.len() => return Ok(None),
            Err(_) => return Err(BuildError::Invalid("invalid Bubblewrap status".into())),
        };
        let path = Path::new(&format!("/proc/{}/root", status.pid)).join("output");
        let marker = path.join(self.status.path().file_name().unwrap());
        if !marker.try_exists()? {
            return Ok(None);
        }
        let output = fs::File::open(path)?;
        let volume = rustix::fs::fstatfs(&output).map_err(io::Error::from)?;
        // Linux TMPFS_MAGIC. Zero blocks indicates an unlimited tmpfs.
        if volume.f_type != 0x0102_1994
            || volume.f_bsize <= 0
            || volume.f_blocks == 0
            || volume.f_blocks > self.limit / volume.f_bsize as u64
        {
            return Err(BuildError::Invalid(
                "invalid Go vendor tmpfs capacity".into(),
            ));
        }
        Ok(Some(output))
    }

    pub(crate) fn release(&mut self) -> io::Result<()> {
        use std::io::Write;
        self.release.write_all(&[1])
    }
}

#[cfg(target_os = "linux")]
fn dev_file(child_fd: i32, contents: &[u8], terminate: bool) -> io::Result<command_fds::FdMapping> {
    use rustix::fs::{MemfdFlags, memfd_create};
    use std::io::{Seek, Write};

    let fd = memfd_create(c"mise-develop", MemfdFlags::CLOEXEC).map_err(io::Error::from)?;
    let mut body = fs::File::from(fd);
    body.write_all(contents)?;
    if terminate {
        body.write_all(&[0])?;
    }
    body.rewind()?;
    Ok(command_fds::FdMapping {
        parent_fd: body.into(),
        child_fd,
    })
}

impl StorePlan {
    /// Mount the closure read-only at its original store paths, over a
    /// writable private `/nix/store` that receives the output. Bubblewrap
    /// creates empty mount points for the objects in that directory.
    pub(crate) fn isolate(
        &self,
        store: &Path,
        build: &Path,
        etc: &Path,
    ) -> Result<Command, BuildError> {
        let mut sandbox = sandbox_command();
        sandbox.arg("--bind").arg(store).arg("/nix/store");
        self.mount_inputs(&mut sandbox);
        sandbox.arg("--bind").arg(build).arg("/build");
        Ok(self.command(sandbox, etc))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn dev_command(
        &self,
        etc: &Path,
        checkout: Option<Workspace<'_>>,
        hook: Option<&str>,
        libraries: Option<&crate::DevShellLibraries>,
    ) -> Result<(Command, Option<snapshot::Lower>), BuildError> {
        use command_fds::{CommandFdExt, FdMapping};
        let mut sandbox = sandbox_command();
        sandbox.args(["--tmpfs", "/build", "--dir", "/nix/store"]);
        self.mount_inputs(&mut sandbox);
        let mut mappings = Vec::new();
        if let Some(code) = hook {
            // Hook and library mounts are mutually exclusive.
            mappings.push(dev_file(4, code.as_bytes(), true)?);
            sandbox.args(["--ro-bind-data", "4", "/mise-shell-hook"]);
        }
        // Copy into the sandbox's fresh tmpfs before setup. Only the
        // hashed names and descriptor numbers appear in launcher argv.
        for (index, (name, text)) in self.build_files.iter().enumerate() {
            let fd = i32::try_from(index + 5)
                .map_err(|_| BuildError::Unsupported("too many development files".into()))?;
            mappings.push(dev_file(fd, text.as_bytes(), false)?);
            sandbox.args(["--file", &fd.to_string(), &format!("/build/{name}")]);
        }
        let mut lower = None;
        match checkout {
            Some(Workspace::ReadOnly(root)) => {
                mappings.push(FdMapping {
                    parent_fd: root,
                    child_fd: 3,
                });
                sandbox.args(["--ro-bind-fd", "3", "/workspace"]);
                if let Some(group) = libraries {
                    group
                        .mounts
                        .attach(&self.closure, &mut sandbox, &mut mappings)?;
                }
            }
            // Skip the root. Keep the descriptor path for small snapshots
            // even on systems without unprivileged OverlayFS.
            Some(Workspace::Snapshot(source)) if source.entries().nth(512 + 1).is_some() => {
                lower = Some(snapshot::overlay(source, &mut sandbox)?);
            }
            Some(Workspace::Snapshot(source)) => {
                snapshot::mount(source, self.build_files.len(), &mut sandbox, &mut mappings)?;
            }
            None => {}
        }
        if !mappings.is_empty() {
            sandbox.fd_mappings(mappings).map_err(io::Error::other)?;
        }
        Ok((self.command(sandbox, etc), lower))
    }

    fn mount_inputs(&self, sandbox: &mut Command) {
        for (name, object) in &self.closure {
            sandbox
                .arg("--ro-bind")
                .arg(&object.path)
                .arg(format!("/nix/store/{name}"));
        }
        for (target, source) in &self.sandbox_paths {
            sandbox.arg("--ro-bind").arg(source).arg(target);
        }
    }

    fn command(&self, mut sandbox: Command, etc: &Path) -> Command {
        for file in ["passwd", "group", "hosts"] {
            sandbox
                .arg("--ro-bind")
                .arg(etc.join(file))
                .arg(format!("/etc/{file}"));
        }
        sandbox.args(["--remount-ro", "/", "--chdir", "/build"]);
        for (key, value) in &self.env {
            sandbox.arg("--setenv").arg(key).arg(value);
        }
        sandbox.arg("--").arg(&self.builder).args(&self.args);
        sandbox
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn vendor_output_fits_the_requested_byte_limit() {
        let page = rustix::param::page_size() as u64;
        assert!(vendor_tmpfs_size(page - 1).is_err());
        assert_eq!(vendor_tmpfs_size(page).unwrap(), page);
        assert_eq!(vendor_tmpfs_size(2 * page - 1).unwrap(), page);
    }

    #[test]
    fn environment_is_forwarded_only_to_the_inner_process() {
        let plan = BuildPlan {
            id: "fixture".into(),
            isolated: true,
            directory: "/private/build".into(),
            builder: "/private/tool/bin/build".into(),
            builder_sha256: None,
            args: vec!["--bind".into(), "two words".into()],
            env: Default::default(),
            inputs: vec!["/private/tool".into()],
        };
        let mut builder = Command::new(&plan.builder);
        builder
            .env_clear()
            .env("LD_PRELOAD", "inside")
            .args(&plan.args);
        let sandbox = plan.isolate(&builder).unwrap();
        assert_eq!(sandbox.get_program(), "/usr/bin/bwrap");
        assert_eq!(sandbox.get_envs().count(), 0);
        let args: Vec<_> = sandbox.get_args().map(|s| s.to_str().unwrap()).collect();
        // The probe checks exactly the namespaces and mounts builds request.
        assert!(args.starts_with(&ISOLATION));
        assert!(args.contains(&"--unshare-all"));
        // Builds and the check request a user namespace explicitly, so a
        // setuid Bubblewrap cannot silently skip it.
        assert!(args.contains(&"--unshare-user"));
        for expected in [
            ["--uid", "1000"],
            ["--gid", "100"],
            ["--hostname", "localhost"],
        ] {
            assert!(args.windows(2).any(|a| a == expected), "{expected:?}");
        }
        assert!(
            args.windows(3)
                .any(|a| a == ["--ro-bind", "/private/tool", "/private/tool"])
        );
        assert!(args.ends_with(&[
            "--setenv",
            "LD_PRELOAD",
            "inside",
            "--",
            "/private/tool/bin/build",
            "--bind",
            "two words"
        ]));
    }

    fn store_plan(name: &str) -> StorePlan {
        StorePlan {
            id: "fixture".into(),
            directory: "/private/builds/fixture".into(),
            outputs: [("out".into(), "cccccccccccccccccccccccccccccccc-out".into())].into(),
            builder: format!("/nix/store/{name}/bin/sh"),
            args: vec!["-c".into(), "two words".into()],
            env: [("LD_PRELOAD".to_owned(), "inside".to_owned())].into(),
            build_files: Vec::new(),
            build_paths: Default::default(),
            checks: Default::default(),
            closure: [(
                name.to_owned(),
                crate::LocalObject {
                    store_path: format!("/nix/store/{name}"),
                    nar_hash: String::new(),
                    path: "/private/objects/tool".into(),
                    references: Default::default(),
                },
            )]
            .into(),
            sandbox_paths: vec![("/bin/sh".into(), "/private/objects/tool/bin/sh".into())],
            kept: Default::default(),
            kept_closure: Default::default(),
            configd: false,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_explicit_hook_calls_mount_code_and_keep_it_off_argv() {
        let plan = store_plan("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool");
        for hook in [None, Some("echo private-hook-marker")] {
            let (command, _lower) = plan
                .dev_command(Path::new("/etc"), None, hook, None)
                .unwrap();
            assert_eq!(command.get_envs().count(), 0);
            assert!(
                !command
                    .get_args()
                    .any(|arg| arg.to_string_lossy().contains("private-hook-marker"))
            );
            assert_eq!(
                command.get_args().any(|arg| arg == "--ro-bind-data"),
                hook.is_some()
            );
        }
    }

    #[test]
    fn store_builds_mount_objects_at_their_original_paths() {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let plan = store_plan(name);
        let dir = Path::new("/private/builds/fixture");
        let sandbox = plan
            .isolate(&dir.join("store"), &dir.join("build"), &dir.join("etc"))
            .unwrap();
        assert_eq!(sandbox.get_envs().count(), 0);
        let args: Vec<_> = sandbox.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.starts_with(&ISOLATION));
        let tool = format!("/nix/store/{name}");
        for expected in [
            ["--uid", "1000", "--gid"].as_slice(),
            &["--gid", "100", "--hostname", "localhost"],
            &["--bind", "/private/builds/fixture/store", "/nix/store"],
            &["--ro-bind", "/private/objects/tool", &tool],
            &["--ro-bind", "/private/objects/tool/bin/sh", "/bin/sh"],
            &["--bind", "/private/builds/fixture/build", "/build"],
            &[
                "--ro-bind",
                "/private/builds/fixture/etc/passwd",
                "/etc/passwd",
            ],
            &["--remount-ro", "/", "--chdir", "/build"],
        ] {
            assert!(
                args.windows(expected.len()).any(|w| w == expected),
                "{expected:?}"
            );
        }
        // The writable store comes first so objects mount on top of it.
        let position = |needle: &str| args.iter().position(|a| *a == needle).unwrap();
        assert!(position("/nix/store") < position(&tool));
        let builder = format!("/nix/store/{name}/bin/sh");
        assert!(args.ends_with(&[
            "--setenv",
            "LD_PRELOAD",
            "inside",
            "--",
            &builder,
            "-c",
            "two words"
        ]));
    }

    fn classify(files: &[(&str, &str)]) -> SandboxHint {
        classify_failure("", files)
    }

    fn classify_failure(stderr: &str, files: &[(&str, &str)]) -> SandboxHint {
        SandboxHint::classify(
            stderr,
            |path| files.iter().any(|(p, _)| *p == path),
            |path| {
                files
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, v)| (*v).into())
            },
        )
    }

    #[test]
    fn hints_name_the_detected_restriction() {
        let apparmor = (
            "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "1\n",
        );
        assert_eq!(classify(&[]), SandboxHint::Unknown);
        assert_eq!(
            classify(&[("/.dockerenv", ""), apparmor]),
            SandboxHint::Docker
        );
        assert_eq!(
            classify(&[("/run/.containerenv", ""), apparmor]),
            SandboxHint::Container
        );
        assert_eq!(classify(&[apparmor]), SandboxHint::AppArmor);
        assert_eq!(
            classify(&[(
                "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
                "0\n"
            )]),
            SandboxHint::Unknown
        );
        assert_eq!(
            classify(&[("/proc/sys/kernel/unprivileged_userns_clone", "0\n")]),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify(&[("/proc/sys/user/max_user_namespaces", "0\n")]),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify(&[("/proc/sys/user/max_user_namespaces", "63000\n")]),
            SandboxHint::Unknown
        );
        // Relaxing Docker's profiles cannot lift a disabled sysctl.
        assert_eq!(
            classify(&[
                ("/.dockerenv", ""),
                ("/proc/sys/user/max_user_namespaces", "0\n")
            ]),
            SandboxHint::UserNamespacesDisabled
        );
    }

    /// Messages and labels recorded with Bubblewrap 0.11.1 on Ubuntu 26.04
    /// (Linux 7.0) by tools/linux-sandbox-matrix.sh.
    #[test]
    fn hints_use_bubblewrap_messages_and_apparmor_labels() {
        let apparmor = (
            "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "1\n",
        );
        let label = "/proc/self/attr/apparmor/current";
        // Inside `bwrap --disable-userns`, the sysctl this process reads is
        // not zero, but clone(2) fails with ENOSPC.
        let enospc = "bwrap: Creating new namespace failed: nesting depth or \
                      /proc/sys/user/max_*_namespaces exceeded (ENOSPC)";
        assert_eq!(
            classify_failure(
                enospc,
                &[("/proc/sys/user/max_user_namespaces", "2147483647\n")]
            ),
            SandboxHint::UserNamespacesDisabled
        );
        assert_eq!(
            classify_failure(enospc, &[("/.dockerenv", "")]),
            SandboxHint::UserNamespacesDisabled
        );
        // A bwrap without an AppArmor profile, started by an unconfined
        // process: the namespace is created without capabilities.
        let unprofiled = "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted";
        assert_eq!(
            classify_failure(unprofiled, &[apparmor, (label, "unconfined\n")]),
            SandboxHint::AppArmor
        );
        // A bwrap inside a Bubblewrap sandbox on Ubuntu.
        let nested = "bwrap: No permissions to create a new namespace, likely because \
                      the kernel does not allow non-privileged user namespaces.";
        for current in [
            "bwrap//&unpriv_bwrap (enforce)\n",
            "unprivileged_userns (enforce)\n",
            "unpriv_bwrap (enforce)\n",
            "custom profile//&unpriv_bwrap (enforce)\n",
        ] {
            assert_eq!(
                classify_failure(nested, &[apparmor, (label, current)]),
                SandboxHint::Nested,
                "{current}"
            );
        }
        // Another profile whose name only contains "unpriv" is not one of
        // them, so the kernel's restriction is the hint.
        for current in [
            "unpriv-dev (enforce)\n",
            "my_unprivileged_userns (complain)\n",
            "unpriv_bwrap helper (enforce)\n",
        ] {
            assert_eq!(
                classify_failure(nested, &[apparmor, (label, current)]),
                SandboxHint::AppArmor,
                "{current}"
            );
        }
        // Container markers still win: the runtime's policy comes first.
        assert_eq!(
            classify_failure(
                nested,
                &[
                    ("/.dockerenv", ""),
                    (label, "unprivileged_userns (enforce)\n")
                ]
            ),
            SandboxHint::Docker
        );
    }

    #[test]
    fn setup_errors_include_bwrap_output_and_hint() {
        let error = SandboxError::Setup {
            message: "bwrap: Can't mount proc on /newroot/proc: Operation not permitted".into(),
            hint: SandboxHint::Docker,
        };
        let text = BuildError::from(error).to_string();
        assert!(text.starts_with("Bubblewrap could not create the build sandbox: bwrap: Can't"));
        for flag in [
            "seccomp=unconfined",
            "apparmor=unconfined",
            "systempaths=unconfined",
        ] {
            assert!(text.contains(flag), "{text}");
        }
        let hostname = SandboxError::Setup {
            message: "bwrap: Can't set hostname to localhost: Operation not permitted".into(),
            hint: SandboxHint::for_failure(
                "bwrap: Can't set hostname to localhost: Operation not permitted",
            ),
        };
        let text = hostname.to_string();
        assert!(
            text.contains("seccomp filter here refuses sethostname"),
            "{text}"
        );
        assert!(text.contains("must allow sethostname"), "{text}");
        for hint in [
            SandboxHint::Docker,
            SandboxHint::Container,
            SandboxHint::AppArmor,
            SandboxHint::Nested,
            SandboxHint::UserNamespacesDisabled,
            SandboxHint::Hostname,
        ] {
            let text = hint.to_string();
            assert!(
                text.starts_with(". Installs from a binary cache need no sandbox, "),
                "{text}"
            );
            assert!(
                text.ends_with("/crates/mise-pkg-nix-build#linux-sandbox-requirements"),
                "{text}"
            );
        }
        assert!(SandboxHint::AppArmor.to_string().contains("Ubuntu 24.04"));
        let plain = SandboxError::Setup {
            message: "bwrap exited with exit status: 1".into(),
            hint: SandboxHint::Unknown,
        };
        assert_eq!(
            plain.to_string(),
            "Bubblewrap could not create the build sandbox: bwrap exited with exit status: 1"
        );
        assert!(
            SandboxError::Launch(io::ErrorKind::NotFound.into())
                .to_string()
                .starts_with(
                    "could not launch /usr/bin/bwrap for isolated build \
                     (install Bubblewrap to build locally): "
                )
        );
    }

    #[test]
    fn only_bwrap_setup_failures_refuse_builds() {
        assert_eq!(
            setup_failure(
                Some(1),
                "bwrap: Can't mount proc on /newroot/proc: Operation not permitted\n"
            ),
            Some("bwrap: Can't mount proc on /newroot/proc: Operation not permitted".into())
        );
        assert_eq!(
            setup_failure(Some(1), ""),
            Some("bwrap exited with status 1".into())
        );
        // The sandbox was set up, but the command could not run in it.
        assert_eq!(
            setup_failure(
                Some(1),
                "bwrap: execvp /usr/bin/true: No such file or directory\n"
            ),
            None
        );
        assert_eq!(setup_failure(Some(0), ""), None);
        assert_eq!(
            setup_failure(Some(127), "true: error while loading shared libraries\n"),
            None
        );
        assert_eq!(setup_failure(None, ""), None);
    }
}
