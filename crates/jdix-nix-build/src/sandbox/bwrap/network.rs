//! A network of its own for the builder of a fixed output.
//!
//! Nix lets these builders share the host's network. That would also give them
//! every service on the host's loopback interface and every abstract Unix
//! socket. Here the network namespace is new, as for any other build, and
//! `pasta` from the passt project connects it to the outside: a user-mode
//! network stack that needs no privileges. It attaches from outside the
//! sandbox and ends with the namespace.

use super::view::Holder;
use super::{BuildError, SandboxError, SandboxHint, diagnostic};
use std::ffi::OsString;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HOST_PASTA: &str = "/usr/bin/pasta";

/// Link-local addresses that nothing else on a network answers for. `pasta`
/// forwards name lookups sent to them to the host's own name server, which may
/// be one on the host's loopback interface.
const DNS_V4: &str = "169.254.1.1";
const DNS_V6: &str = "fe80::1:1";

/// How to start `pasta`.
#[derive(Clone, Debug)]
pub(crate) struct NetworkHelper {
    program: PathBuf,
    args: Vec<OsString>,
}

impl NetworkHelper {
    /// nixpkgs' build of passt in cache.nixos.org.
    pub(crate) const PINNED: Option<&'static str> = if cfg!(target_arch = "x86_64") {
        Some("/nix/store/k6swk5h15hxr6jnz0n514dlbwgwvggw1-passt-2026_07_16.090d739")
    } else if cfg!(target_arch = "aarch64") {
        Some("/nix/store/xqm14smmw7l0xnqqvz0rdnqxq2c2nyvq-passt-2026_07_16.090d739")
    } else {
        None
    };

    /// Start `pasta` of the store object at `passt` with the dynamic loader of
    /// the C library among `references`. Neither is at its original store
    /// path, where the program would look for them.
    pub(crate) fn from_store<'a>(
        passt: &Path,
        references: impl IntoIterator<Item = &'a Path>,
    ) -> Option<Self> {
        let loader = match std::env::consts::ARCH {
            "x86_64" => "ld-linux-x86-64.so.2",
            "aarch64" => "ld-linux-aarch64.so.1",
            _ => return None,
        };
        let program = passt.join("bin/pasta");
        let libraries = references
            .into_iter()
            .map(|object| object.join("lib"))
            .find(|lib| lib.join(loader).exists())?;
        program.exists().then(|| Self {
            program: libraries.join(loader),
            args: vec![
                "--argv0".into(),
                "pasta".into(),
                "--library-path".into(),
                libraries.into(),
                program.into(),
            ],
        })
    }

    pub(crate) fn from_host() -> Result<Self, BuildError> {
        if !Path::new(HOST_PASTA).exists() {
            return Err(BuildError::Unsupported(format!(
                "a fixed-output builder needs pasta for its network, which neither the binary \
                 cache nor {HOST_PASTA} has (install passt)"
            )));
        }
        Ok(Self {
            program: HOST_PASTA.into(),
            args: Vec::new(),
        })
    }

    /// Connect the network namespace of `holder`.
    pub(super) fn connect(&self, holder: Holder) -> Result<Network, BuildError> {
        let mut command = Command::new(&self.program);
        command.args(&self.args).args([
            "--config-net",
            // The host's loopback interface has no address in there.
            "--no-map-gw",
            // Forward no port in either direction.
            "--tcp-ports=none",
            "--udp-ports=none",
            "--tcp-ns=none",
            "--udp-ns=none",
            "--quiet",
        ]);
        for server in name_servers() {
            command.args(["--dns-forward", server]);
        }
        // As root it would become `nobody`, who cannot enter the namespace.
        if rustix::process::geteuid().is_root() {
            command.args(["--runas", "0:0"]);
        }
        for (option, entry) in [("--netns", "ns/net"), ("--userns", "ns/user")] {
            command.arg(option).arg(holder.proc(entry));
        }
        command.env_clear().stdin(Stdio::null());
        agent_bridle_fdguard::deny_inherited_fds(&mut command);
        // It continues in the background once the network is ready.
        let output = command.output().map_err(|error| failed(&error))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(failed(&diagnostic(&stderr, "pasta failed")));
        }
        Ok(Network { _holder: holder })
    }
}

fn failed(error: &impl std::fmt::Display) -> BuildError {
    let message = format!("could not give a fixed-output builder a network: {error}");
    SandboxError::Setup {
        hint: SandboxHint::for_failure(&message),
        message,
    }
    .into()
}

/// Keeps a namespace connected. `pasta` ends soon after the process that holds
/// the namespace, which ends with this or with jdix.
pub(crate) struct Network {
    _holder: Holder,
}

/// The name servers of a network that [NetworkHelper::connect] made: one for
/// each address family that the host has a name server for.
pub(crate) fn name_servers() -> Vec<&'static str> {
    servers(&fs::read_to_string("/etc/resolv.conf").unwrap_or_default())
}

fn servers(config: &str) -> Vec<&'static str> {
    let addresses: Vec<IpAddr> = config
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("nameserver"))
        .filter_map(|address| address.split_whitespace().next())
        // An IPv6 address may end in a zone.
        .filter_map(|address| address.split('%').next()?.parse().ok())
        .collect();
    let mut servers = Vec::new();
    // Without any, resolvers ask one on the IPv4 loopback interface.
    if addresses.is_empty() || addresses.iter().any(IpAddr::is_ipv4) {
        servers.push(DNS_V4);
    }
    if addresses.iter().any(IpAddr::is_ipv6) {
        servers.push(DNS_V6);
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_servers_follow_the_families_of_the_host() {
        for (config, expected) in [
            ("", &[DNS_V4][..]),
            ("search example.org\nnameserver 127.0.0.53\n", &[DNS_V4]),
            ("nameserver 2001:db8::1\n", &[DNS_V6]),
            (
                " nameserver fe80::1%eth0\nnameserver 192.0.2.1 # home\n",
                &[DNS_V4, DNS_V6],
            ),
        ] {
            assert_eq!(servers(config), expected, "{config:?}");
        }
    }
}
