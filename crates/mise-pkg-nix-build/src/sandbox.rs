use crate::{BuildError, BuildPlan, StorePlan};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const BWRAP: &str = "/usr/bin/bwrap";

/// Namespaces and mounts shared by every build and by [check_sandbox]. Like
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

/// Bubblewrap could not provide the isolation an executable build requires.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error(
        "could not launch {BWRAP} for isolated build (install Bubblewrap to build locally): {0}"
    )]
    Launch(#[source] io::Error),
    #[error("Bubblewrap could not create the build sandbox: {message}{hint}")]
    Setup {
        /// Bubblewrap's own diagnostic, or its exit status if it printed none.
        message: String,
        hint: SandboxHint,
    },
}

/// A likely cause of a failed sandbox setup, detected from the host.
///
/// Detection reads marker files and sysctls; it does not establish which
/// control denied the setup. Each hint therefore leads with the binary cache,
/// and presents any change to host or container policy as a trade-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxHint {
    /// Running in Docker, whose default seccomp, AppArmor and `/proc`
    /// masking block Bubblewrap.
    Docker,
    /// Another container runtime, such as Podman.
    Container,
    /// `kernel.apparmor_restrict_unprivileged_userns` is enabled.
    AppArmor,
    /// Unprivileged user namespaces are disabled by a sysctl.
    UserNamespacesDisabled,
    Unknown,
}

impl fmt::Display for SandboxHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Docker => {
                "Install from a binary cache instead of building. This is a Docker \
                 container, and Docker's default seccomp and AppArmor profiles and \
                 masked /proc paths block Bubblewrap. Relaxing them with \
                 --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
                 --security-opt systempaths=unconfined weakens the isolation between \
                 the container and its host"
            }
            Self::Container => {
                "Install from a binary cache instead of building. This is a container, \
                 and its runtime may block the user namespaces, mounts or new /proc \
                 that Bubblewrap needs"
            }
            Self::AppArmor => {
                "Install from a binary cache instead of building. This kernel restricts \
                 unprivileged user namespaces through AppArmor \
                 (kernel.apparmor_restrict_unprivileged_userns = 1). An AppArmor profile \
                 for /usr/bin/bwrap can allow them"
            }
            Self::UserNamespacesDisabled => {
                "Install from a binary cache instead of building. Unprivileged user \
                 namespaces are disabled (kernel.unprivileged_userns_clone or \
                 user.max_user_namespaces), and no container setting changes that"
            }
            Self::Unknown => return Ok(()),
        };
        write!(f, ". {text}")
    }
}

impl SandboxHint {
    fn detect() -> Self {
        Self::classify(
            |path| Path::new(path).exists(),
            |path| fs::read_to_string(path).ok(),
        )
    }

    fn classify(exists: impl Fn(&str) -> bool, read: impl Fn(&str) -> Option<String>) -> Self {
        let sysctl = |path| read(path).map(|value| value.trim().to_owned());
        // A disabled namespace sysctl blocks Bubblewrap whatever the container
        // allows, so it takes precedence over container markers.
        if sysctl("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
            || sysctl("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
        {
            Self::UserNamespacesDisabled
        } else if exists("/.dockerenv") {
            Self::Docker
        } else if exists("/run/.containerenv") {
            Self::Container
        } else if sysctl("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref()
            == Some("1")
        {
            Self::AppArmor
        } else {
            Self::Unknown
        }
    }
}

/// The outcome of a [check_sandbox] that found no reason to refuse a build.
///
/// Both results describe the host, not a particular build. The check never
/// sees a build's staged inputs or private build directory, so a build can
/// still fail with [BuildError::Failed] if the host denies one of those binds.
/// Handle that failure as well when deciding whether to use a binary cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxCheck {
    /// The host's `true` ran inside a sandbox with the namespaces, `/dev`,
    /// `/proc` and read-only root that every build uses, plus read-only
    /// system directories.
    Verified,
    /// The check was inconclusive. It found no Bubblewrap setup failure but
    /// never saw the probe run: no host `true`, it could not run with the
    /// system directories (or those binds were refused), the probe was killed
    /// by a signal, or it could not be started because of a temporary resource
    /// limit, such as running out of file descriptors or memory. This is not
    /// evidence that the sandbox works.
    Unverified,
}

/// Check that Bubblewrap can create the build sandbox on this host.
///
/// Runs the host's `true` with the isolation every build uses, plus
/// read-only system directories. If that fails, a second run requests only
/// the isolation every build uses. A Bubblewrap setup failure there, or any
/// failure to launch Bubblewrap other than a temporary resource limit, is an
/// error. Executable builds run
/// this check before reserving their directory and refuse only on an error.
/// An error means no build can run here, so a caller can go straight to a
/// binary cache. A success is a
/// host-level diagnostic: see [SandboxCheck]. A verified result is
/// remembered for the process.
pub fn check_sandbox() -> Result<SandboxCheck, SandboxError> {
    static VERIFIED: OnceLock<()> = OnceLock::new();
    if VERIFIED.get().is_some() {
        return Ok(SandboxCheck::Verified);
    }
    let check = probe()?;
    if check == SandboxCheck::Verified {
        let _ = VERIFIED.set(());
    }
    Ok(check)
}

/// Bubblewrap exits with status 1 for its own failures, including a failed
/// `execvp` of the command after setup. Any other status comes from the
/// command itself, for example 127 from a dynamic loader.
fn setup_failure(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(1) || stderr.contains("bwrap: execvp ") {
        return None;
    }
    let message: String = stderr
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(1024)
        .collect();
    Some(if message.is_empty() {
        "bwrap exited with status 1".into()
    } else {
        message
    })
}

fn probe() -> Result<SandboxCheck, SandboxError> {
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
            message,
            hint: SandboxHint::detect(),
        }),
        None => Ok(SandboxCheck::Unverified),
    }
}

/// Most launch failures, such as a missing, non-executable, corrupt or
/// wrong-architecture Bubblewrap, would stop every build as well. Only a
/// temporary resource limit, such as running out of file descriptors for the
/// probe's stderr pipe, says nothing about the sandbox.
fn launch_failure(error: io::Error) -> Result<SandboxCheck, SandboxError> {
    // ENFILE and EMFILE have these values on both Linux and macOS.
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    let temporary = matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::OutOfMemory | io::ErrorKind::Interrupted
    ) || matches!(error.raw_os_error(), Some(ENFILE | EMFILE));
    if temporary {
        Ok(SandboxCheck::Unverified)
    } else {
        Err(SandboxError::Launch(error))
    }
}

fn run_probe(system: bool, program: &str) -> io::Result<std::process::Output> {
    let mut command = Command::new(BWRAP);
    command.env_clear().args(ISOLATION);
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

impl BuildPlan {
    pub(super) fn isolate(&self, builder: &Command) -> Result<Command, BuildError> {
        let mut sandbox = Command::new(BWRAP);
        sandbox.env_clear().args(ISOLATION);
        for path in &self.inputs {
            if path.is_symlink() {
                sandbox.arg("--symlink").arg(path.read_link()?).arg(path);
            } else {
                sandbox.arg("--ro-bind").arg(path).arg(path);
            }
        }
        sandbox
            .arg("--bind")
            .arg(&self.directory)
            .arg(&self.directory)
            .args(["--remount-ro", "/", "--chdir"])
            .arg(self.directory.join("work"));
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
}

impl StorePlan {
    /// Mount the closure read-only at its original store paths, over a
    /// writable private `/nix/store` that receives the output. Bubblewrap
    /// creates empty mount points for the objects in that directory.
    pub(super) fn isolate(&self, store: &Path, build: &Path, etc: &Path) -> Command {
        let mut sandbox = Command::new(BWRAP);
        sandbox.env_clear().args(ISOLATION);
        sandbox.arg("--bind").arg(store).arg("/nix/store");
        for (name, object) in &self.closure {
            sandbox
                .arg("--ro-bind")
                .arg(&object.path)
                .arg(format!("/nix/store/{name}"));
        }
        for (target, source) in &self.sandbox_paths {
            sandbox.arg("--ro-bind").arg(source).arg(target);
        }
        sandbox.arg("--bind").arg(build).arg("/build");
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

    #[test]
    fn store_builds_mount_objects_at_their_original_paths() {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let plan = StorePlan {
            id: "fixture".into(),
            directory: "/private/builds/fixture".into(),
            output: "cccccccccccccccccccccccccccccccc-out".into(),
            builder: format!("/nix/store/{name}/bin/sh"),
            args: vec!["-c".into(), "two words".into()],
            env: [("LD_PRELOAD".to_owned(), "inside".to_owned())].into(),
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
        };
        let dir = Path::new("/private/builds/fixture");
        let sandbox = plan.isolate(&dir.join("store"), &dir.join("build"), &dir.join("etc"));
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
        SandboxHint::classify(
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
        for hint in [
            SandboxHint::Docker,
            SandboxHint::Container,
            SandboxHint::AppArmor,
            SandboxHint::UserNamespacesDisabled,
        ] {
            let text = hint.to_string();
            assert!(
                text.starts_with(". Install from a binary cache instead of building."),
                "{text}"
            );
        }
        let plain = SandboxError::Setup {
            message: "bwrap exited with exit status: 1".into(),
            hint: SandboxHint::Unknown,
        };
        assert_eq!(
            plain.to_string(),
            "Bubblewrap could not create the build sandbox: bwrap exited with exit status: 1"
        );
    }

    /// Manual check of this host, for example inside a container:
    /// `cargo test -p mise-pkg-nix-build --lib host_sandbox -- --ignored --nocapture`
    #[test]
    #[ignore = "depends on the host's Bubblewrap and namespace policy"]
    fn host_sandbox_works() {
        match check_sandbox() {
            Ok(SandboxCheck::Verified) => {}
            Ok(SandboxCheck::Unverified) => {
                panic!("not verified: the probe program could not run inside the sandbox")
            }
            Err(error) => panic!("{error}"),
        }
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

    #[test]
    fn only_temporary_launch_failures_are_unverified() {
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut fatal = vec![
            io::Error::from(io::ErrorKind::NotFound),
            io::Error::from(io::ErrorKind::PermissionDenied),
        ];
        // ENOEXEC (corrupt or wrong-architecture binary), ELOOP and ENOTDIR.
        #[cfg(target_os = "linux")]
        fatal.extend([8, 40, 20].map(io::Error::from_raw_os_error));
        for error in fatal {
            assert!(matches!(
                launch_failure(error),
                Err(SandboxError::Launch(_))
            ));
        }
        // ENFILE and EMFILE (same values on Linux and macOS), EAGAIN, ENOMEM
        // and EINTR.
        let temporary = [
            io::Error::from_raw_os_error(23),
            io::Error::from_raw_os_error(24),
            io::Error::from(io::ErrorKind::WouldBlock),
            io::Error::from(io::ErrorKind::OutOfMemory),
            io::Error::from(io::ErrorKind::Interrupted),
        ];
        for error in temporary {
            assert!(matches!(
                launch_failure(error),
                Ok(SandboxCheck::Unverified)
            ));
        }
    }
}
