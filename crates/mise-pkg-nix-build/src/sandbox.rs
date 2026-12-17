use crate::{BuildError, BuildPlan, StorePlan};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const BWRAP: &str = "/usr/bin/bwrap";

/// Namespaces and mounts shared by every build and by [check_sandbox].
const ISOLATION: [&str; 9] = [
    "--die-with-parent",
    "--new-session",
    "--unshare-all",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxHint {
    /// Docker's default seccomp, AppArmor and `/proc` masking block it.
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
                "Docker's default profiles block the namespaces and mounts it needs. \
                 Start the container with --security-opt seccomp=unconfined \
                 --security-opt apparmor=unconfined --security-opt systempaths=unconfined, \
                 or install from a binary cache instead of building"
            }
            Self::Container => {
                "Container runtimes usually block the namespaces and mounts it needs. \
                 Allow unprivileged user namespaces, mounts and a new /proc in the \
                 container, or install from a binary cache instead of building"
            }
            Self::AppArmor => {
                "This kernel restricts unprivileged user namespaces through AppArmor \
                 (kernel.apparmor_restrict_unprivileged_userns = 1). Allow them for \
                 /usr/bin/bwrap with an AppArmor profile, or install from a binary \
                 cache instead of building"
            }
            Self::UserNamespacesDisabled => {
                "Unprivileged user namespaces are disabled (kernel.unprivileged_userns_clone \
                 or user.max_user_namespaces). Enable them, or install from a binary cache \
                 instead of building"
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
        if exists("/.dockerenv") {
            Self::Docker
        } else if exists("/run/.containerenv") {
            Self::Container
        } else if sysctl("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref()
            == Some("1")
        {
            Self::AppArmor
        } else if sysctl("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
            || sysctl("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
        {
            Self::UserNamespacesDisabled
        } else {
            Self::Unknown
        }
    }
}

/// A path that never exists in the empty sandbox root.
const PROBE: &str = "/mise-pkg-sandbox-probe";

/// Check that Bubblewrap can create the build sandbox on this host.
///
/// Starts Bubblewrap with the same namespaces and mounts as a build, and a
/// program that does not exist in the sandbox. Bubblewrap only tries to run
/// it after the whole sandbox is set up, so its `execvp` failure shows that
/// the setup worked, without depending on any host program. Executable builds
/// run this check before reserving their directory. Call it in advance to
/// choose between building and installing from a binary cache. A success is
/// remembered for the process.
pub fn check_sandbox() -> Result<(), SandboxError> {
    static WORKS: OnceLock<()> = OnceLock::new();
    if WORKS.get().is_none() {
        probe()?;
        let _ = WORKS.set(());
    }
    Ok(())
}

fn probe() -> Result<(), SandboxError> {
    let output = Command::new(BWRAP)
        .env_clear()
        .args(ISOLATION)
        .args(["--remount-ro", "/", "--", PROBE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(SandboxError::Launch)?;
    probe_result(&output.stderr, output.status)
}

fn probe_result(stderr: &[u8], status: std::process::ExitStatus) -> Result<(), SandboxError> {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.starts_with(&format!("bwrap: execvp {PROBE}: ")) {
        return Ok(());
    }
    let mut message: String = stderr
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(1024)
        .collect();
    if message.is_empty() {
        message = format!("bwrap exited with {status}");
    }
    Err(SandboxError::Setup {
        message,
        hint: SandboxHint::detect(),
    })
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
        sandbox.args([
            "--unshare-user",
            "--uid",
            "1000",
            "--gid",
            "100",
            "--hostname",
            "localhost",
        ]);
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

    #[test]
    fn probe_succeeds_only_once_bwrap_reaches_exec() {
        use std::os::unix::process::ExitStatusExt;
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let missing = format!("bwrap: execvp {PROBE}: No such file or directory\n");
        assert!(probe_result(missing.as_bytes(), failed).is_ok());
        let setup = b"bwrap: Can't mount proc on /newroot/proc: Operation not permitted\n";
        match probe_result(setup, failed) {
            Err(SandboxError::Setup { message, .. }) => {
                assert_eq!(
                    message,
                    "bwrap: Can't mount proc on /newroot/proc: Operation not permitted"
                );
            }
            other => panic!("{other:?}"),
        }
        // A program with that name elsewhere does not count.
        let other = b"bwrap: execvp /other: No such file or directory\n";
        assert!(probe_result(other, failed).is_err());
        match probe_result(b"", failed) {
            Err(SandboxError::Setup { message, .. }) => {
                assert!(message.starts_with("bwrap exited with"))
            }
            other => panic!("{other:?}"),
        }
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
        if let Err(error) = check_sandbox() {
            panic!("{error}");
        }
    }
}
