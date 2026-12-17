use crate::{BuildError, BuildPlan};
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

/// The outcome of a [check_sandbox] that found no reason to refuse a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxCheck {
    /// The probe ran inside a sandbox with the same namespaces and mounts.
    Verified,
    /// Bubblewrap is installed, but the probe could not run: no host `true`,
    /// or it could not execute inside the sandbox. The sandbox was not shown
    /// to be unavailable. A build still fails closed if it is.
    Unverified,
}

/// Check that Bubblewrap can create the build sandbox on this host.
///
/// Runs the host's `true` with the same namespaces and mounts as a build,
/// plus read-only system directories. Executable builds run this check before
/// reserving their directory and refuse only on an error. Call it in advance
/// to choose between building and installing from a binary cache.
/// A verified result is remembered for the process.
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
/// probe program itself, for example 127 from a dynamic loader.
fn classify_probe(code: Option<i32>, stderr: &str) -> Result<SandboxCheck, String> {
    match code {
        Some(0) => Ok(SandboxCheck::Verified),
        Some(1) if !stderr.contains("bwrap: execvp ") => {
            let message: String = stderr
                .trim()
                .trim_end_matches('.')
                .chars()
                .take(1024)
                .collect();
            Err(if message.is_empty() {
                "bwrap exited with status 1".into()
            } else {
                message
            })
        }
        _ => Ok(SandboxCheck::Unverified),
    }
}

fn probe() -> Result<SandboxCheck, SandboxError> {
    let Some(program) = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
    else {
        // Still report a missing Bubblewrap, which needs no probe program.
        return match fs::metadata(BWRAP) {
            Ok(_) => Ok(SandboxCheck::Unverified),
            Err(error) => Err(SandboxError::Launch(error)),
        };
    };
    let mut command = Command::new(BWRAP);
    command.env_clear().args(ISOLATION);
    for dir in ["/usr", "/bin", "/lib", "/lib64"] {
        command.args(["--ro-bind-try", dir, dir]);
    }
    let output = command
        .args(["--remount-ro", "/", "--", program])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(SandboxError::Launch)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_probe(output.status.code(), &stderr).map_err(|message| SandboxError::Setup {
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
        assert_eq!(classify_probe(Some(0), ""), Ok(SandboxCheck::Verified));
        assert_eq!(
            classify_probe(
                Some(1),
                "bwrap: Can't mount proc on /newroot/proc: Operation not permitted\n"
            ),
            Err("bwrap: Can't mount proc on /newroot/proc: Operation not permitted".into())
        );
        assert_eq!(
            classify_probe(
                Some(1),
                "bwrap: No permissions to create a new namespace, likely because ...."
            ),
            Err("bwrap: No permissions to create a new namespace, likely because ".into())
        );
        assert_eq!(
            classify_probe(Some(1), ""),
            Err("bwrap exited with status 1".into())
        );
        // The sandbox was set up, but the probe program could not run in it.
        assert_eq!(
            classify_probe(
                Some(1),
                "bwrap: execvp /usr/bin/true: No such file or directory\n"
            ),
            Ok(SandboxCheck::Unverified)
        );
        assert_eq!(
            classify_probe(Some(127), "true: error while loading shared libraries\n"),
            Ok(SandboxCheck::Unverified)
        );
        assert_eq!(classify_probe(None, ""), Ok(SandboxCheck::Unverified));
    }
}
