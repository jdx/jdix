use crate::{BuildError, BuildPlan};
use jdix_core::printable::{printable_lines, printable_text};
use std::fmt;
use std::io;
use std::process::Command;
use std::sync::OnceLock;

#[cfg(not(target_os = "macos"))]
mod bwrap;
pub(crate) mod snapshot_links;
#[cfg(not(target_os = "macos"))]
use bwrap as backend;
#[cfg(target_os = "macos")]
mod seatbelt;
#[cfg(all(test, target_os = "macos"))]
#[path = "../tests/support/signed.rs"]
mod signed;
#[cfg(target_os = "macos")]
use seatbelt as backend;

use backend::{NAME, launch_advice, launcher_path, update_advice};
#[cfg(target_os = "linux")]
pub(crate) use bwrap::network::{NetworkHelper, is_local_address, name_servers};
#[cfg(target_os = "linux")]
pub(crate) use bwrap::{
    GoVendorMount, ShellData, check_dev_options, check_linux32, files, go_vendor_command, linux32,
    program_command, start_build,
};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use bwrap::{hide_shells, own_umask, setarch};

/// Whether `address` is one of this machine, besides the loopback addresses. A
/// socket can only be bound to such an address.
#[cfg(not(target_os = "linux"))]
pub(crate) fn is_local_address(address: std::net::IpAddr) -> bool {
    !address.is_multicast() && std::net::UdpSocket::bind((address, 0)).is_ok()
}

#[cfg(target_os = "linux")]
pub(crate) enum Workspace<'a> {
    ReadOnly(std::os::fd::OwnedFd),
    Snapshot(&'a jdix_store::source::LargeSource<'a>),
}

/// The host sandbox could not provide the isolation an executable build
/// requires: Bubblewrap on Linux, `sandbox-exec` (Seatbelt) on macOS.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("could not launch {} for isolated build{}: {}", launcher_path(), launch_advice(), printable_lines(&.0.to_string()))]
    Launch(#[source] io::Error),
    /// A development command was started, or may have been: its sandbox
    /// and arguments were ready, and then starting it or waiting for it
    /// failed. Unlike [Self::Launch], it may still be running.
    #[error("could not run or wait for the development command in {}: {}", launcher_path(), printable_lines(&.0.to_string()))]
    Command(#[source] io::Error),
    /// The host's sandbox tool is too old for an option this sandbox needs.
    /// Only Linux reports it.
    #[error(
        "{launcher} is {version}, which lacks {option} (added in Bubblewrap {since}). \
         {update}. Installs from a binary \
         cache need no sandbox",
        launcher = launcher_path(),
        update = update_advice(since),
        version = printable_text(version)
    )]
    Outdated {
        /// `bwrap --version` output, such as `bubblewrap 0.9.0`.
        version: String,
        option: &'static str,
        since: &'static str,
    },
    #[error("{NAME} could not create the build sandbox: {}{hint}", printable_lines(.message))]
    Setup {
        /// The sandbox tool's own diagnostic, or its exit status if it
        /// printed none.
        message: String,
        hint: SandboxHint,
    },
}

/// Where the Linux sandbox requirements and their fixes are documented.
const LINUX_DOCS: &str =
    "https://github.com/jdx/jdix/tree/main/crates/jdix-nix-build#linux-sandbox-requirements";

/// A likely cause of a failed sandbox setup.
///
/// Detection reads Bubblewrap's own message, this process's AppArmor label,
/// sysctls and container markers. Only a namespace limit shows up in
/// Bubblewrap's message; the other hints say where the process runs, not
/// which control denied the setup. Each hint therefore says that binary cache
/// installs need no sandbox, names the change that lets the sandbox start, and
/// presents any change to host or container policy as a trade-off. Every hint describes a
/// Linux host. On macOS the hint is always [SandboxHint::Unknown].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxHint {
    /// Running in Docker, whose default seccomp, AppArmor and `/proc`
    /// masking block Bubblewrap.
    Docker,
    /// Another container runtime, such as Podman.
    Container,
    /// `kernel.apparmor_restrict_unprivileged_userns` is enabled, so
    /// `/usr/bin/bwrap` needs an AppArmor profile that allows user namespaces.
    /// Ubuntu 24.04 ships none. Whether a profile is loaded can't be read
    /// without root, so the hint names both cases.
    AppArmor,
    /// This process already runs in a user namespace that AppArmor restricts,
    /// such as inside another Bubblewrap sandbox on Ubuntu, which cannot
    /// create another.
    Nested,
    /// Creating a namespace hit a limit: unprivileged user namespaces are
    /// disabled by a sysctl, a `user.max_*_namespaces` limit is zero or used
    /// up, the nesting depth is reached, or a parent sandbox
    /// (`bwrap --disable-userns`) allows no more.
    UserNamespacesDisabled,
    /// A seccomp filter refuses `sethostname`, so builds cannot get the
    /// host name `localhost` that Nix gives them.
    Hostname,
    Unknown,
}

impl fmt::Display for SandboxHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Docker => {
                "This is a Docker container, and Docker's default seccomp and \
                 AppArmor profiles and masked /proc paths block Bubblewrap. \
                 Relaxing them with --security-opt seccomp=unconfined --security-opt \
                 apparmor=unconfined --security-opt systempaths=unconfined weakens the \
                 isolation between the container and its host"
            }
            Self::Container => {
                "This is a container, and its runtime may block the user namespaces, \
                 mounts or new /proc that Bubblewrap needs"
            }
            Self::AppArmor => {
                "This kernel restricts unprivileged user namespaces through AppArmor \
                 (kernel.apparmor_restrict_unprivileged_userns = 1), so \
                 /usr/bin/bwrap needs an AppArmor profile that allows them. Ubuntu 25.04 \
                 and later ship one (bwrap-userns-restrict); on Ubuntu 24.04 an \
                 administrator can install an equivalent profile. If such a profile \
                 is loaded, the message above names another cause"
            }
            Self::Nested => {
                "This process already runs in a user namespace that AppArmor \
                 restricts, such as inside another Bubblewrap sandbox, and cannot \
                 create another. Run outside that sandbox"
            }
            Self::UserNamespacesDisabled => {
                "Creating a namespace hit a limit here. Unprivileged user namespaces \
                 may be disabled (kernel.unprivileged_userns_clone = 0 or \
                 user.max_user_namespaces = 0), a user.max_*_namespaces limit such as \
                 max_net_namespaces may be zero or used up, or a parent sandbox \
                 (bwrap --disable-userns) or the nesting depth may allow no more. An \
                 administrator can raise a sysctl; for a parent sandbox, run outside \
                 it or start it without --disable-userns. No container setting \
                 changes that"
            }
            Self::Hostname => {
                "Install from a binary cache instead of building. A seccomp filter \
                 here refuses sethostname, which Bubblewrap needs to give builds the \
                 host name localhost that Nix gives them. Builds run only with that \
                 host name, so outputs match Nix's; the container's seccomp profile \
                 must allow sethostname (the container's own UTS namespace keeps it \
                 from renaming the host)"
            }
            Self::Unknown => return Ok(()),
        };
        write!(
            f,
            ". Installs from a binary cache need no sandbox, but local builds, \
             development shells and sandboxed apps do. {text}. See {LINUX_DOCS}"
        )
    }
}

/// The outcome of a [check_sandbox] that found no reason to refuse a build.
///
/// Both results describe the host, not a particular build. The check never
/// sees a build's staged inputs or private build directory, so a build can
/// still fail with [BuildError::Failed] if the host denies access to one of
/// those. Handle that failure as well when deciding whether to use a binary
/// cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxCheck {
    /// The host's `true` ran inside a sandbox with the isolation every build
    /// uses. On Linux that is the namespaces, `/dev`, `/proc` and read-only
    /// root, plus read-only system directories. On macOS it is the Seatbelt
    /// profile every build starts from, plus permission to run `true`.
    Verified,
    /// The check was inconclusive. It found no sandbox setup failure but
    /// never saw the probe run: no host `true`, it could not run with the
    /// system directories (or those binds were refused), the probe was killed
    /// by a signal, or it could not be started because of a temporary resource
    /// limit, such as running out of file descriptors or memory. This is not
    /// evidence that the sandbox works.
    Unverified,
}

/// Check that the host sandbox can create the build sandbox on this host:
/// Bubblewrap on Linux, `sandbox-exec` on macOS.
///
/// Runs the host's `true` with the isolation every build uses. On Linux it
/// adds read-only system directories, and if that fails, a second run requests
/// only the isolation every build uses. A sandbox setup failure there, or any
/// failure to launch the sandbox tool other than a temporary resource limit,
/// is an error. Executable builds run
/// this check before reserving their directory and refuse only on an error.
/// An error means no build can run here, so a caller can go straight to a
/// binary cache. A kernel that can't load the filter for system calls that
/// Nix refuses to builders is no error: builds then run without that filter.
/// If the user of this process could change kernel settings or the host's device
/// files, as root can, the mounts that prevent this must work too.
/// A success is a host-level diagnostic: see [SandboxCheck]. A verified result
/// is remembered for the process.
pub fn check_sandbox() -> Result<SandboxCheck, SandboxError> {
    static VERIFIED: OnceLock<()> = OnceLock::new();
    if VERIFIED.get().is_some() {
        return Ok(SandboxCheck::Verified);
    }
    let check = backend::probe()?;
    if check == SandboxCheck::Verified {
        let _ = VERIFIED.set(());
    }
    Ok(check)
}

/// Most launch failures, such as a missing, non-executable, corrupt or
/// wrong-architecture sandbox tool, would stop every build as well. Only a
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

/// Keep at most this much of a sandbox tool's diagnostic.
fn diagnostic(stderr: &str, status: &str) -> String {
    let message: String = stderr
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(1024)
        .collect();
    if message.is_empty() {
        status.into()
    } else {
        message
    }
}

impl BuildPlan {
    pub(super) fn isolate(&self, builder: &Command) -> Result<Command, BuildError> {
        backend::isolate(self, builder)
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) use seatbelt::tests::shell as test_shell;
#[cfg(target_os = "macos")]
pub(crate) use seatbelt::{StoreGrants, isolate_command, isolate_store_command, whole_names_fit};
#[cfg(all(test, target_os = "macos"))]
pub(crate) use signed::signed_copy;

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual check of this host, for example inside a container:
    /// `cargo test -p jdix-nix-build --lib host_sandbox -- --ignored --nocapture`
    #[test]
    #[ignore = "depends on the host's sandbox tool and policy"]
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

    #[test]
    fn diagnostics_are_trimmed_and_bounded() {
        assert_eq!(diagnostic(" failed.\n", "status 1"), "failed");
        assert_eq!(diagnostic("", "status 1"), "status 1");
        assert_eq!(diagnostic(&"x".repeat(2000), "").len(), 1024);
    }
}
