//! A network of its own for the builder of a fixed output.
//!
//! Nix lets these builders share the host's network. That would also give them
//! every service on the host's loopback interface and every abstract Unix
//! socket. Here the network namespace is new, as for any other build, and
//! `pasta` from the passt project connects it to the outside: a user-mode
//! network stack that needs no privileges. It attaches from outside the
//! sandbox and ends with the namespace.
//!
//! `pasta` connects to what the builder asks for from the host, so the host's
//! own addresses would lead to its services. It gives the namespace the
//! addresses of the host's main interface, which are therefore local there, and
//! [close_off] makes all others unreachable.

use super::view::Holder;
use super::{BuildError, SandboxError, SandboxHint, diagnostic};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HOST_PASTA: &str = "/usr/bin/pasta";
/// Where distributions have the `ip` of iproute2.
const IP: [&str; 4] = ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip", "/bin/ip"];

/// The name of the interface that `pasta` makes, whatever the host's is.
const INTERFACE: &str = "eth0";

/// The device that `pasta` makes the interface with.
const DEVICE: &str = "/dev/net/tun";
/// What to do without it. Messages hide a fragment, which can be a secret.
const DEVICE_DOCS: &str = "https://jdix.jdx.dev/guides/ci-and-offline";

/// The store path and NAR hash of the objects that jdix runs `pasta` from. It
/// runs on the host, so a key that the user trusts for packages does not
/// suffice: the contents must be these.
pub(crate) struct Pinned {
    pub(crate) passt: (&'static str, &'static str),
    pub(crate) libc: (&'static str, &'static str),
}

/// How to start `pasta`.
#[derive(Clone, Debug)]
pub(crate) struct NetworkHelper {
    program: PathBuf,
    args: Vec<OsString>,
    /// This only stands in for `pasta` in a test, and needs nothing.
    stand_in: bool,
}

impl NetworkHelper {
    /// nixpkgs' build of passt in cache.nixos.org, and its C library.
    pub(crate) const PINNED: Option<Pinned> = if cfg!(target_arch = "x86_64") {
        Some(Pinned {
            passt: (
                "/nix/store/k6swk5h15hxr6jnz0n514dlbwgwvggw1-passt-2026_07_16.090d739",
                "sha256:1y369dka2qpg9sysba4w45dcl9f4swl94xxzcrb88cydi1n7mh76",
            ),
            libc: (
                "/nix/store/fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79",
                "sha256:17wy79k4d331xkglpfxig5ikm2jxggcf01h2lbjc0af9097c2w9l",
            ),
        })
    } else if cfg!(target_arch = "aarch64") {
        Some(Pinned {
            passt: (
                "/nix/store/xqm14smmw7l0xnqqvz0rdnqxq2c2nyvq-passt-2026_07_16.090d739",
                "sha256:0iq7b2ril7g87vpyml2xi5kn3p7ahp7gxqn29lc3lxk9niaw4ar5",
            ),
            libc: (
                "/nix/store/amkplj84nzrafnrxdczmffbk89pw8h8r-glibc-2.44-79",
                "sha256:1dscwijz5x72lggk6nb2swvs5zww9p6cj33xnlgia1wv1ilh5sfz",
            ),
        })
    } else {
        None
    };

    /// Start `pasta` of the store object at `passt` with the dynamic loader of
    /// the C library at `libc`. Neither is at its original store path, where
    /// the program would look for them.
    pub(crate) fn from_store(passt: &Path, libc: &Path) -> Option<Self> {
        let loader = match std::env::consts::ARCH {
            "x86_64" => "ld-linux-x86-64.so.2",
            "aarch64" => "ld-linux-aarch64.so.1",
            _ => return None,
        };
        let program = passt.join("bin/pasta");
        let libraries = libc.join("lib");
        (program.exists() && libraries.join(loader).exists()).then(|| Self {
            program: libraries.join(loader),
            args: vec![
                "--argv0".into(),
                "pasta".into(),
                "--library-path".into(),
                libraries.into(),
                program.into(),
            ],
            stand_in: false,
        })
    }

    /// The host's own. [Self::check_host] refuses a build if there is none.
    pub(crate) fn from_host() -> Self {
        Self {
            program: HOST_PASTA.into(),
            args: Vec::new(),
            stand_in: false,
        }
    }

    #[cfg(feature = "_test-support")]
    pub(crate) fn standing_in(mut self) -> Self {
        self.stand_in = true;
        self
    }

    /// Refuse the fixed outputs `builds` on a host that can't connect a
    /// builder.
    pub(crate) fn check_host(&self, builds: &[String]) -> Result<(), BuildError> {
        if self.stand_in {
            return Ok(());
        }
        check_needs(builds, &self.program, Path::new(DEVICE), ip().is_some())
    }

    /// Connect the network namespace of `holder`.
    pub(super) fn connect(
        &self,
        holder: Holder,
        servers: &[String],
    ) -> Result<Network, BuildError> {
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
            "--ns-ifname",
            INTERFACE,
            "--quiet",
        ]);
        for server in servers {
            let (server, _) = server.split_once('%').unwrap_or((server, ""));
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
        close_off(&holder, &local_addresses(Path::new("/proc/self/net"))?)?;
        Ok(Network { _holder: holder })
    }
}

/// Refuse the fixed outputs `builds` if the host lacks one of the others, and
/// name all that is missing.
fn check_needs(builds: &[String], pasta: &Path, device: &Path, ip: bool) -> Result<(), BuildError> {
    let mut needs = Vec::new();
    if !pasta.exists() {
        needs.push(format!(
            "pasta, which neither the binary cache nor {HOST_PASTA} has (install passt)"
        ));
    }
    // Opening it changes nothing: an interface takes another call.
    if let Err(error) = fs::File::options().read(true).write(true).open(device) {
        let problem = match error.kind() {
            io::ErrorKind::NotFound => "is missing here".to_owned(),
            _ => format!("can't be opened here ({error})"),
        };
        let device = device.display();
        needs.push(format!(
            "{device}, which {problem} (in Docker or Podman, start the container with --device \
             {device}; elsewhere, load the kernel module tun)"
        ));
    }
    if !ip {
        needs.push(
            "ip from iproute2, which is not installed here (install the package iproute2, on \
             Fedora iproute)"
                .to_owned(),
        );
    }
    if needs.is_empty() {
        return Ok(());
    }
    let mut named = builds[..builds.len().min(3)].join(", ");
    if builds.len() > 3 {
        named += &format!(" and {} more", builds.len() - 3);
    }
    Err(BuildError::Unsupported(format!(
        "not in the binary cache, and built with network access: {named}. For that jdix needs {}. \
         See {DEVICE_DOCS}",
        needs.join(", and ")
    )))
}

/// A range of addresses, by its first one and the length of the prefix.
type Range = (IpAddr, u8);

/// Make the ranges of `host` that are not local in the namespace of `holder`
/// unreachable there.
fn close_off(holder: &Holder, host: &BTreeSet<Range>) -> Result<(), BuildError> {
    let own = local_addresses(&holder.proc("net"))?;
    let device = interface(&fs::read_to_string(holder.proc("net/dev"))?);
    let mut batch = String::new();
    for (address, prefix) in host.difference(&own) {
        match address {
            // A route for these counts only for one interface, and the lookup
            // names it. As an address of that interface it is local instead.
            IpAddr::V6(v6) if v6.is_unicast_link_local() => {
                batch += &format!("address add {address}/128 dev {device} nodad\n");
            }
            _ => batch += &format!("route add unreachable {address}/{prefix}\n"),
        }
    }
    if batch.is_empty() {
        return Ok(());
    }
    let Some(program) = ip() else {
        return Err(BuildError::Unsupported(
            "a fixed-output builder needs ip to keep it from this machine's services \
             (install iproute2)"
                .into(),
        ));
    };
    let mut command = holder.enter_network(program);
    command
        .args(["-batch", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| failed(&error))?;
    // If it ends early, its message says why.
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(batch.as_bytes()),
        None => Ok(()),
    };
    let output = child.wait_with_output().map_err(|error| failed(&error))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(failed(&diagnostic(&stderr, "ip failed")));
    }
    written.map_err(|error| failed(&error))
}

/// The host's `ip`, if it is the one of iproute2. BusyBox has another one,
/// which lacks options.
pub(super) fn ip() -> Option<&'static str> {
    IP.into_iter().find(|ip| {
        Command::new(ip)
            .arg("-V")
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("iproute2"))
    })
}

/// The name of the interface that `pasta` made: the only one besides the
/// loopback interface, or that one if there is no other.
fn interface(dev: &str) -> String {
    dev.lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name.trim())
        .find(|name| *name != "lo")
        .unwrap_or("lo")
        .to_owned()
}

/// The addresses that lead to the host itself in the network that `net` in
/// `/proc` describes, without the loopback ones, which every network has.
fn local_addresses(net: &Path) -> io::Result<BTreeSet<Range>> {
    // Without support for a family there is no such file.
    let read = |name: &str| match fs::read_to_string(net.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        text => text,
    };
    let mut found = local_v4(&read("fib_trie")?);
    found.extend(local_v6(&read("ipv6_route")?));
    // A transparent proxy may take every address as local, in a table that
    // applies to some packets only.
    found.retain(|(address, prefix)| !address.is_loopback() && *prefix != 0);
    Ok(found)
}

/// An address and what it is follow each other: `|-- 192.0.2.1` and then
/// `/32 host LOCAL`.
fn local_v4(trie: &str) -> BTreeSet<Range> {
    let mut found = BTreeSet::new();
    let mut address: Option<Ipv4Addr> = None;
    for line in trie.lines().map(str::trim) {
        if let Some(text) = line.strip_prefix("|-- ") {
            address = text.parse().ok();
        } else if let (Some(address), Some(rest)) = (address, line.strip_prefix('/'))
            && let Some((prefix, kind)) = rest.split_once(' ')
            && kind.split_whitespace().any(|word| word == "LOCAL")
            && let Ok(prefix) = prefix.parse()
        {
            found.insert((address.into(), prefix));
        }
    }
    found
}

/// Each line is a route: the address, its prefix, six other fields, flags and
/// the interface, with numbers in hexadecimal.
fn local_v6(routes: &str) -> BTreeSet<Range> {
    /// `RTF_LOCAL` and `RTF_ANYCAST` of the kernel. A router also answers to
    /// the latter.
    const LOCAL: u32 = 0x8000_0000 | 0x0010_0000;
    routes
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let address = u128::from_str_radix(fields.next()?, 16).ok()?;
            let prefix = u8::from_str_radix(fields.next()?, 16).ok()?;
            let flags = u32::from_str_radix(fields.nth(6)?, 16).ok()?;
            (flags & LOCAL != 0).then(|| (Ipv6Addr::from_bits(address).into(), prefix))
        })
        .collect()
}

/// The namespaces exist by then, so no hint about those fits.
fn failed(error: &impl std::fmt::Display) -> BuildError {
    SandboxError::Setup {
        hint: SandboxHint::Unknown,
        message: format!("could not give a fixed-output builder a network: {error}"),
    }
    .into()
}

/// Keeps a namespace connected. `pasta` ends soon after the process that holds
/// the namespace, which ends with this or with jdix.
pub(crate) struct Network {
    _holder: Holder,
}

/// The name servers for [NetworkHelper::connect]: one for each address family
/// that the host has a name server for.
pub(crate) fn name_servers() -> io::Result<Vec<String>> {
    let config = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    Ok(servers(
        &config,
        &local_addresses(Path::new("/proc/self/net"))?,
    ))
}

/// Link-local addresses that nothing else on a network answers for. `pasta`
/// forwards name lookups sent to them to the host's own name server, which may
/// be one on the host's loopback interface. None is an address of `host`, since
/// [close_off] makes those unreachable.
fn servers(config: &str, host: &BTreeSet<Range>) -> Vec<String> {
    let addresses: Vec<IpAddr> = config
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("nameserver"))
        .filter_map(|address| address.split_whitespace().next())
        // An IPv6 address may end in a zone.
        .filter_map(|address| address.split('%').next()?.parse().ok())
        .collect();
    let free = |address: &IpAddr| !host.iter().any(|range| contains(range, address));
    let mut servers = Vec::new();
    // Without any, resolvers ask one on the IPv4 loopback interface.
    if addresses.is_empty() || addresses.iter().any(IpAddr::is_ipv4) {
        let mut candidates = (1..=254).map(|last| IpAddr::from([169, 254, 1, last]));
        servers.extend(candidates.find(free).map(|address| address.to_string()));
    }
    if addresses.iter().any(IpAddr::is_ipv6) {
        let mut candidates = (1..=254).map(|last| IpAddr::from([0xfe80, 0, 0, 0, 0, 0, 1, last]));
        // Such an address only works with its interface.
        let server = candidates.find(free);
        servers.extend(server.map(|address| format!("{address}%{INTERFACE}")));
    }
    servers
}

fn contains((first, prefix): &Range, address: &IpAddr) -> bool {
    match (first, address) {
        (IpAddr::V4(first), IpAddr::V4(address)) => {
            let host_bits = 32_u32.saturating_sub((*prefix).into());
            (first.to_bits() ^ address.to_bits())
                .checked_shr(host_bits)
                .unwrap_or(0)
                == 0
        }
        (IpAddr::V6(first), IpAddr::V6(address)) => {
            let host_bits = 128_u32.saturating_sub((*prefix).into());
            (first.to_bits() ^ address.to_bits())
                .checked_shr(host_bits)
                .unwrap_or(0)
                == 0
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_that_is_missing_is_named_with_the_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("tun");
        let present = Path::new("/dev/null");
        assert!(check_needs(&["a.drv".into()], present, present, true).is_ok());
        let message = |builds: &[&str], device: &Path, ip| {
            let builds: Vec<String> = builds.iter().map(|&name| name.into()).collect();
            check_needs(&builds, present, device, ip)
                .unwrap_err()
                .to_string()
        };
        let option = format!("--device {}", missing.display());
        let device = message(&["a.drv"], &missing, true);
        assert!(device.contains("network access: a.drv. For"), "{device}");
        assert!(device.contains("is missing here") && device.contains(&option));
        assert!(!device.contains("iproute2"), "{device}");
        let ip = message(&["a.drv"], present, false);
        assert!(ip.contains("iproute2") && !ip.contains("--device"), "{ip}");
        let both = message(&["a", "b", "c", "d", "e"], &missing, false);
        assert!(
            both.contains("iproute2") && both.contains(&option),
            "{both}"
        );
        assert!(both.contains("a, b, c and 2 more"), "{both}");
        let all = check_needs(&["a.drv".into()], &missing, &missing, false).unwrap_err();
        let all = all.to_string();
        assert!(all.contains("install passt") && all.contains("iproute2") && all.contains(&option));
        let closed = message(&["a.drv"], tmp.path(), true);
        assert!(closed.contains("can't be opened here"), "{closed}");
    }

    #[test]
    fn a_failed_connection_has_no_hint_about_namespaces() {
        let error = failed(&"pasta failed").to_string();
        assert!(!error.contains("Bubblewrap needs"), "{error}");
        assert!(!error.contains("unconfined"), "{error}");
    }

    #[test]
    fn local_addresses_come_from_the_tables_of_the_kernel() {
        let trie = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 172.17.0.0/16 2 0 2
        |-- 172.17.0.0
           /16 link UNICAST
        |-- 172.17.0.1
           /32 host LOCAL
        |-- 172.17.255.255
           /32 link BROADCAST
     |-- 198.51.100.0
        /24 host LOCAL
";
        let v4 = |text: &str| IpAddr::V4(text.parse().unwrap());
        let expected = [(v4("172.17.0.1"), 32), (v4("198.51.100.0"), 24)];
        assert_eq!(local_v4(trie), BTreeSet::from(expected));

        let zero = "00000000000000000000000000000000";
        let route = |address: &str, prefix: &str, flags: &str| {
            format!("{address} {prefix} {zero} 00 {zero} 00000000 00000001 00000000 {flags} eth0\n")
        };
        let routes = [
            route("20010db8000000000000000000000001", "80", "80200001"),
            route("20010db8000000000000000000000000", "80", "00300001"),
            route("20010db8000000000000000000000000", "40", "00000001"),
            route("fe800000000000000000000000000001", "80", "80200001"),
        ]
        .concat();
        let v6 = |text: &str| IpAddr::V6(text.parse().unwrap());
        let expected = [
            (v6("2001:db8::1"), 128),
            (v6("2001:db8::"), 128),
            (v6("fe80::1"), 128),
        ];
        assert_eq!(local_v6(&routes), BTreeSet::from(expected));
    }

    #[test]
    fn other_addresses_of_the_host_are_closed_off() {
        if crate::check_sandbox().is_err() || ip().is_none() {
            return;
        }
        let holder = Holder::start(false, true).unwrap();
        let range = |text: &str, prefix| (text.parse::<IpAddr>().unwrap(), prefix);
        let link_local = range("fe80::1234", 128);
        let host = BTreeSet::from([range("172.17.0.1", 32), link_local]);
        close_off(&holder, &host).unwrap();
        let trie = fs::read_to_string(holder.proc("net/fib_trie")).unwrap();
        let (_, kind) = trie.split_once("|-- 172.17.0.1\n").unwrap();
        assert!(
            kind.lines().next().unwrap().contains("UNREACHABLE"),
            "{trie}"
        );
        let own = fs::read_to_string(holder.proc("net/if_inet6")).unwrap();
        assert!(own.contains("fe800000000000000000000000001234"), "{own}");
    }

    #[test]
    fn name_servers_follow_the_families_of_the_host() {
        const V4: &str = "169.254.1.1";
        const V6: &str = "fe80::1:1%eth0";
        for (config, expected) in [
            ("", &[V4][..]),
            ("search example.org\nnameserver 127.0.0.53\n", &[V4]),
            ("nameserver 2001:db8::1\n", &[V6]),
            (
                " nameserver fe80::1%eth0\nnameserver 192.0.2.1 # home\n",
                &[V4, V6],
            ),
        ] {
            assert_eq!(servers(config, &BTreeSet::new()), expected, "{config:?}");
        }
    }

    #[test]
    fn a_name_server_has_no_address_of_the_host() {
        let config = "nameserver 192.0.2.1\nnameserver 2001:db8::1\n";
        let range = |text: &str, prefix| (text.parse::<IpAddr>().unwrap(), prefix);
        let mut host = BTreeSet::from([
            range("169.254.1.1", 32),
            range("169.254.1.2", 31),
            range("192.0.2.7", 32),
            range("fe80::1:1", 128),
        ]);
        assert_eq!(servers(config, &host), ["169.254.1.4", "fe80::1:2%eth0"]);
        host.insert(range("169.254.0.0", 16));
        assert_eq!(servers(config, &host), ["fe80::1:2%eth0"]);
    }
}
