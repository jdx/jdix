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
//! [close_off] makes all others local too.

use super::view::Holder;
use super::{BuildError, SandboxError, SandboxHint, diagnostic, shell};
use jdix_core::host_program::{HostProgram, refusals};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const HOST_PASTA: HostProgram =
    HostProgram::new("/usr/bin/pasta", "/run/current-system/sw/bin/pasta");
/// Where distributions have the `ip` of iproute2, besides [IP].
const IPS: [&str; 3] = ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip"];
const IP: HostProgram = HostProgram::new("/bin/ip", "/run/current-system/sw/bin/ip");
const BASH: HostProgram = HostProgram::new("/bin/bash", "/run/current-system/sw/bin/bash");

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
            program: HOST_PASTA.path().into(),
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
        let host = Path::new("/proc/self/net");
        close_off(&holder, &local_addresses(host)?, &broadcasts(host)?)?;
        Ok(Network { _holder: holder })
    }
}

/// Refuse the fixed outputs `builds` if the host lacks one of the others, and
/// name all that is missing.
fn check_needs(builds: &[String], pasta: &Path, device: &Path, ip: bool) -> Result<(), BuildError> {
    let mut needs = Vec::new();
    if !pasta.exists() {
        needs.push(format!(
            "pasta, which neither the binary cache nor {} has (install passt){}",
            HOST_PASTA.path(),
            refusals(&[HOST_PASTA])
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
        needs.push(format!(
            "ip from iproute2, which is not installed here (install the package iproute2, on \
             Fedora iproute){}",
            refusals(&[IP])
        ));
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

/// Keep packets for the ranges of `host`, for `broadcasts` and for multicast
/// groups inside the namespace of `holder`.
///
/// This must hold for every socket. So the routes are local ones and name the
/// interface, unlike an `unreachable` route, which has none. IPv4 multicast
/// and broadcast need no route at all, so a policy covers these: it applies
/// whatever the route is.
fn close_off(
    holder: &Holder,
    host: &BTreeSet<Range>,
    broadcasts: &BTreeSet<Range>,
) -> Result<(), BuildError> {
    let own = local_addresses(&holder.proc("net"))?;
    let device = interface(&fs::read_to_string(holder.proc("net/dev"))?);
    let mut batch = String::new();
    let mut local = |action: &str, range: &str, metric: &str| {
        batch += &format!("route {action} local {range} dev {device} table local{metric}\n");
    };
    for (address, prefix) in host.difference(&own) {
        local("add", &format!("{address}/{prefix}"), "");
    }
    // These have such a route already, but only on the loopback interface.
    if device != "lo" {
        local("append", "127.0.0.0/8", "");
    }
    // Without a route on the interface it has no IPv6.
    let v6 = read_if_exists(&holder.proc("net/ipv6_route"))?;
    if v6
        .lines()
        .any(|route| route.split_whitespace().last() == Some(device.as_str()))
    {
        local("append", "::1/128", "");
        // IPv4 addresses in packets of IPv6.
        local("add", "::ffff:0.0.0.0/96", "");
        // Comes before the kernel's own route, which has metric 256.
        local("add", "ff00::/8", " metric 1");
    }
    // The host can have the last one too, and `ip` refuses a second policy.
    let groups = ["224.0.0.0/4".into(), "255.255.255.255/32".into()];
    let broadcasts = broadcasts
        .iter()
        .map(|(address, prefix)| format!("{address}/{prefix}"));
    for range in broadcasts.chain(groups).collect::<BTreeSet<String>>() {
        batch += &format!("xfrm policy add dst {range} dir out action block\n");
    }
    enable_policies(holder, &device)?;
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
        return Err(ip_failed(program, &stderr));
    }
    written.map_err(|error| failed(&error))?;
    // Another setting could have the same effect as the one above.
    if multicast_leaves(holder)? {
        return Err(failed(&"the kernel does not apply its policies"));
    }
    Ok(())
}

/// Let the policies of [close_off] apply in the namespace of `holder`, which
/// may have taken the opposite from the host.
fn enable_policies(holder: &Holder, device: &str) -> Result<(), BuildError> {
    // Only write what has to change: a container may not allow it. A shell that
    // reads one byte at a time misses the end of the line, so `read` can fail.
    const SCRIPT: &str = r#"for name in all default "$1"; do
  file=/proc/sys/net/ipv4/conf/$name/disable_xfrm
  value=
  read -r value < "$file"
  [ "$value" = 0 ] && continue
  echo 0 > "$file" || exit 1
  value=
  read -r value < "$file"
  [ "$value" = 0 ] || exit 1
done"#;
    let shell = shell().ok_or_else(|| failed(&"this host has no shell"))?;
    let output = run_script(holder, shell, SCRIPT, &[device])?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = diagnostic(&stderr, "it keeps its value");
    Err(failed(&format!(
        "net.ipv4.conf.*.disable_xfrm must be 0: {reason}"
    )))
}

/// Whether a socket in the namespace of `holder` can choose a multicast group
/// as its destination. Nothing is sent. Without a Bash that can open sockets,
/// the answer is no.
fn multicast_leaves(holder: &Holder) -> Result<bool, BuildError> {
    const SCRIPT: &str = "(: > /dev/udp/127.0.0.1/9) || exit 0
(: > /dev/udp/224.0.0.251/9) && exit 9
exit 0";
    let Some(bash) = bash() else {
        return Ok(false);
    };
    let output = run_script(holder, &[bash], SCRIPT, &[])?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(9) => Ok(true),
        _ => Err(failed(&"could not check the kernel's policies")),
    }
}

fn bash() -> Option<&'static str> {
    [BASH.path(), "/usr/bin/bash"]
        .into_iter()
        .find(|bash| Path::new(bash).exists())
}

fn run_script(
    holder: &Holder,
    shell: &[&str],
    script: &str,
    args: &[&str],
) -> Result<Output, BuildError> {
    let (program, options) = shell.split_first().expect("a shell has a program");
    holder
        .enter_network(program)
        .args(options)
        .args(["-c", script, "sh"])
        .args(args)
        .output()
        .map_err(|error| failed(&error))
}

/// Say what to install if that is why `program` failed.
fn ip_failed(program: &str, stderr: &str) -> BuildError {
    let needs = |what: &str| {
        BuildError::Unsupported(format!(
            "a fixed-output builder needs {what} to keep it from this machine's services"
        ))
    };
    if stderr.contains("BusyBox") {
        return needs(&format!(
            "ip from iproute2 (install iproute2; {program} is BusyBox's)"
        ));
    }
    // From the socket that takes the policies.
    if stderr.contains("Protocol not supported") {
        return needs("a kernel with CONFIG_XFRM_USER");
    }
    failed(&diagnostic(stderr, "ip failed"))
}

/// The host's `ip`, if it is the one of iproute2. BusyBox has another one,
/// which lacks options.
pub(super) fn ip() -> Option<&'static str> {
    IPS.into_iter().chain([IP.path()]).find(|ip| {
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

fn read_if_exists(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        text => text,
    }
}

/// The addresses that lead to the host itself in the network that `net` in
/// `/proc` describes, without the loopback ones, which every network has.
fn local_addresses(net: &Path) -> io::Result<BTreeSet<Range>> {
    // Without support for a family there is no such file.
    let mut found = ranges_v4(&read_if_exists(&net.join("fib_trie"))?, "LOCAL");
    found.extend(local_v6(&read_if_exists(&net.join("ipv6_route"))?));
    // A transparent proxy may take every address as local, in a table that
    // applies to some packets only.
    found.retain(|(address, prefix)| !address.is_loopback() && *prefix != 0);
    Ok(found)
}

/// Whether `address` is one that [close_off] keeps out of a builder's reach, as
/// it leads to this machine. False if that can't be told.
pub(crate) fn is_local_address(address: IpAddr) -> bool {
    local_addresses(Path::new("/proc/self/net"))
        .is_ok_and(|own| own.iter().any(|range| contains(range, &address)))
}

/// The IPv4 broadcast addresses of the network that `net` in `/proc` describes.
fn broadcasts(net: &Path) -> io::Result<BTreeSet<Range>> {
    let mut found = ranges_v4(&read_if_exists(&net.join("fib_trie"))?, "BROADCAST");
    found.retain(|(address, _)| !address.is_loopback());
    Ok(found)
}

/// The ranges of `wanted`, a type of route. An address and what it is follow
/// each other: `|-- 192.0.2.1` and then `/32 host LOCAL`.
fn ranges_v4(trie: &str, wanted: &str) -> BTreeSet<Range> {
    let mut found = BTreeSet::new();
    let mut address: Option<Ipv4Addr> = None;
    for line in trie.lines().map(str::trim) {
        if let Some(text) = line.strip_prefix("|-- ") {
            address = text.parse().ok();
        } else if let (Some(address), Some(rest)) = (address, line.strip_prefix('/'))
            && let Some((prefix, kind)) = rest.split_once(' ')
            && kind.split_whitespace().any(|word| word == wanted)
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
/// [close_off] keeps those inside.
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
    use nix::net::if_::if_nametoindex;
    use nix::sys::socket::{setsockopt, sockopt};
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, SocketAddrV6, UdpSocket};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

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
        assert_eq!(ranges_v4(trie, "LOCAL"), BTreeSet::from(expected));
        let expected = [(v4("172.17.255.255"), 32)];
        assert_eq!(ranges_v4(trie, "BROADCAST"), BTreeSet::from(expected));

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

    /// The test runs itself again in the namespace, where it is this.
    const INSIDE: &str = "JDIX_TEST_INSIDE_NETWORK";
    const PORT: u16 = 4000;
    const NEIGHBOR: &str = "192.0.2.1";
    const NEIGHBOR_V6: &str = "2001:db8::1";
    /// Addresses of the machine and groups that it could listen to.
    const CLOSED: [&str; 14] = [
        "172.17.0.1",
        "198.51.100.9",
        "127.0.0.1",
        "172.17.255.255",
        "192.0.2.255",
        "255.255.255.255",
        "224.0.0.1",
        "224.0.0.251",
        "239.1.2.3",
        "fd00:17::1",
        "fe80::17",
        "::1",
        "ff02::fb",
        "ff05::1234",
    ];

    fn range(text: &str, prefix: u8) -> Range {
        (text.parse().unwrap(), prefix)
    }

    #[test]
    fn other_addresses_of_the_host_are_closed_off() {
        if std::env::var_os(INSIDE).is_some() {
            return inside();
        }
        if crate::check_sandbox().is_err() || ip().is_none() {
            return;
        }
        let holder = Holder::start(false, true).unwrap();
        let test = std::env::current_exe().unwrap();
        let mut child = holder
            .enter_network(test.to_str().unwrap())
            .args(["--exact", "--nocapture"])
            .arg(std::thread::current().name().unwrap())
            .env(INSIDE, ip().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(output.any(|line| line.unwrap().ends_with("ready")));
        let host = BTreeSet::from([
            range("172.17.0.1", 32),
            range("192.0.2.2", 32),
            range("198.51.100.0", 24),
            range("fd00:17::1", 128),
            range("fe80::17", 128),
        ]);
        let broadcasts = BTreeSet::from([
            range("172.17.255.255", 32),
            range("192.0.2.255", 32),
            // Some networks are set up with this one.
            range("255.255.255.255", 32),
        ]);
        let bash = bash().is_some();
        assert_eq!(multicast_leaves(&holder).unwrap(), bash);
        close_off(&holder, &host, &broadcasts).unwrap();
        assert!(!multicast_leaves(&holder).unwrap());
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let rest: Vec<String> = output.map(Result::unwrap).collect();
        assert!(child.wait().unwrap().success(), "{rest:#?}");
    }

    /// With the program chosen outside: in there nothing belongs to root, so
    /// one of NixOS would be refused.
    fn run_ip(arguments: &str) {
        let status = Command::new(std::env::var_os(INSIDE).unwrap())
            .args(arguments.split(' '))
            .status()
            .unwrap();
        assert!(status.success(), "ip {arguments}");
    }

    /// Send to each address in every way that needs no privileges, and check
    /// what arrives at the other end of the interface.
    fn inside() {
        let (path, outside) = mpsc::channel();
        let (report, reports) = mpsc::channel();
        let (configure, linked) = mpsc::channel::<()>();
        // In a network of its own: a neighbor that also has the addresses.
        std::thread::spawn(move || {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
            let thread = fs::read_link("/proc/thread-self").unwrap();
            path.send(Path::new("/proc").join(thread).join("ns/net"))
                .unwrap();
            linked.recv().unwrap();
            for address in [
                "192.0.2.1/24 brd +",
                "172.17.0.1/16 brd +",
                "198.51.100.9/32",
                "2001:db8::1/64 nodad",
                "fd00:17::1/64 nodad",
                "fe80::17/64 nodad",
            ] {
                run_ip(&format!("address add {address} dev neighbor"));
            }
            run_ip("link set neighbor up");
            // This one also gets what is sent to IPv4 addresses.
            let socket = UdpSocket::bind(("::", PORT)).unwrap();
            for group in ["224.0.0.251", "239.1.2.3"] {
                let own = NEIGHBOR.parse().unwrap();
                let group = group.parse().unwrap();
                socket.join_multicast_v4(&group, &own).unwrap();
            }
            let index = if_nametoindex("neighbor").unwrap();
            for group in ["ff02::fb", "ff05::1234"] {
                let group = group.parse().unwrap();
                socket.join_multicast_v6(&group, index).unwrap();
            }
            report.send("listening".into()).unwrap();
            let mut buffer = [0; 100];
            while let Ok(length) = socket.recv(&mut buffer) {
                let text = String::from_utf8_lossy(&buffer[..length]).into_owned();
                if report.send(text).is_err() {
                    break;
                }
            }
        });
        let outside = outside.recv().unwrap();
        run_ip(&format!(
            "link add {INTERFACE} type veth peer name neighbor netns {}",
            outside.display()
        ));
        configure.send(()).unwrap();
        for address in ["192.0.2.2/24 brd +", "2001:db8::2/64 nodad"] {
            run_ip(&format!("address add {address} dev {INTERFACE}"));
        }
        run_ip(&format!("link set {INTERFACE} up"));
        run_ip(&format!("route add default via {NEIGHBOR}"));
        run_ip(&format!("route add default via {NEIGHBOR_V6}"));
        assert_eq!(reports.recv().unwrap(), "listening");
        // Until the link is up and its addresses are usable.
        let limit = Instant::now() + Duration::from_secs(20);
        for address in [NEIGHBOR, NEIGHBOR_V6] {
            while !arrives(address, true, &reports) {
                assert!(Instant::now() < limit, "{address}");
            }
        }
        // As if the host had these settings.
        for name in ["all", "default", INTERFACE] {
            fs::write(format!("/proc/sys/net/ipv4/conf/{name}/disable_xfrm"), "1").unwrap();
        }
        println!("\nready");
        io::stdin().read_line(&mut String::new()).unwrap();

        let mut wrong = Vec::new();
        for bound in [false, true] {
            for address in CLOSED {
                if arrives(address, bound, &reports) {
                    wrong.push(format!("{address} is open, bound: {bound}"));
                }
            }
            for address in [NEIGHBOR, NEIGHBOR_V6] {
                if !arrives(address, bound, &reports) {
                    wrong.push(format!("{address} is closed, bound: {bound}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Whether a packet to `address` gets to the neighbor, from a socket that
    /// is `bound` to the interface or not.
    fn arrives(address: &str, bound: bool, reports: &mpsc::Receiver<String>) -> bool {
        let address: IpAddr = address.parse().unwrap();
        let index = if_nametoindex(INTERFACE).unwrap();
        let (any, target): (IpAddr, SocketAddr) = match address {
            IpAddr::V4(v4) => (Ipv4Addr::UNSPECIFIED.into(), (v4, PORT).into()),
            IpAddr::V6(v6) => {
                let scoped = v6.is_unicast_link_local() || v6.is_multicast();
                let scope = if scoped { index } else { 0 };
                let target = SocketAddrV6::new(v6, PORT, 0, scope);
                (Ipv6Addr::UNSPECIFIED.into(), target.into())
            }
        };
        let socket = UdpSocket::bind((any, 0)).unwrap();
        if address.is_ipv4() {
            socket.set_broadcast(true).unwrap();
        }
        if bound {
            setsockopt(&socket, sockopt::BindToDevice, &INTERFACE.into()).unwrap();
        }
        let text = format!("{address} {bound} {:?}", socket.local_addr().unwrap());
        // A refusal is as good as a packet that stays inside.
        let sent = socket.send_to(text.as_bytes(), target).is_ok();
        let limit = Instant::now() + Duration::from_millis(if sent { 300 } else { 0 });
        while let Some(rest) = limit.checked_duration_since(Instant::now()) {
            match reports.recv_timeout(rest) {
                Ok(report) if report == text => return true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        false
    }

    #[test]
    fn what_the_setup_lacks_is_named() {
        for (stderr, expected) in [
            (
                "BusyBox v1.38.0 multi-call binary.",
                "/sbin/ip is BusyBox's",
            ),
            (
                "Cannot open netlink socket: Protocol not supported",
                "CONFIG_XFRM_USER",
            ),
            ("RTNETLINK answers: No such device", "No such device"),
        ] {
            let error = ip_failed("/sbin/ip", stderr).to_string();
            assert!(error.contains(expected), "{error}");
        }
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
