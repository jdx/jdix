//! Proxies that a builder with network access can't or doesn't use.
//!
//! Its network leads to none of the addresses of this machine, so a program in
//! it would fail for no visible reason, or wait forever. And some programs
//! ignore proxies. They would connect past the one of the user, or fail where
//! it is the only way out.
use super::Derivation;
use crate::BuildError;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv6Addr, ToSocketAddrs};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

/// How long a name server may take. The build itself has to look up the same
/// name, so this only decides about the message.
const LOOKUP: Duration = Duration::from_secs(5);

/// Programs that download and don't always use a proxy: the name of the package
/// in nixpkgs, and the first and last version that runs behind a logging proxy
/// have shown to use one in [USED]. Any other version counts as ignoring all.
/// There must be no variable or option that changes this, or else a builder
/// should get that instead.
const PROGRAMS: [(&str, Version, Version); 2] = [
    // Of `fetchYarnBerryDeps`. 1.2.3 ignores all.
    ("yarn-berry-3-fetcher", [1, 3, 0], [1, 3, 3]),
    ("yarn-berry-4-fetcher", [1, 3, 0], [1, 3, 3]),
];

type Version = [u32; 3];

/// The variables that such a version uses. The URLs are `https://`, so
/// `http_proxy` alone is not for them.
const USED: [&str; 4] = ["https_proxy", "all_proxy", "HTTPS_PROXY", "ALL_PROXY"];

/// A builder with network access that has one of [PROGRAMS].
#[derive(Debug)]
pub(crate) struct Downloader {
    /// The derivation, for a message.
    drv: String,
    /// The package with its version.
    program: String,
    /// Whether it uses the variables in [USED].
    uses_proxies: bool,
}

impl Downloader {
    pub(super) fn new(drv: &Derivation) -> Option<Self> {
        drv.pin.as_ref()?;
        let drvs = drv.inputs.drvs.keys();
        let names = drvs.map(|input| input.strip_suffix(".drv").unwrap_or(input));
        let names = names.chain(drv.inputs.srcs.iter().map(String::as_str));
        // With several, the one that ignores proxies counts.
        let (uses_proxies, program) = names
            .filter_map(|input| input.rsplit('/').next()?.get(33..))
            .filter_map(|name| Some((uses_proxies(name)?, name)))
            .min()?;
        Some(Self {
            drv: drv.name.clone(),
            program: program.to_owned(),
            uses_proxies,
        })
    }

    /// Fail if the program would go around a proxy of the user, whose variables
    /// `var` reads. What the derivation sets itself makes no difference.
    pub(super) fn check(&self, var: impl Fn(&str) -> Option<String>) -> Result<(), BuildError> {
        let none = |name: &&str| var(name).is_some_and(|hosts| hosts.trim() == "*");
        if ["no_proxy", "NO_PROXY"].iter().any(none) {
            return Ok(());
        }
        let is_set = |name: &&str| var(name).is_some_and(|proxy| !proxy.trim().is_empty());
        let set: Vec<_> = ["http_proxy", "HTTP_PROXY"]
            .into_iter()
            .chain(USED)
            .filter(is_set)
            .collect();
        if set.is_empty() || self.uses_proxies && USED.iter().any(is_set) {
            return Ok(());
        }
        let (drv, program, set) = (&self.drv, &self.program, set.join(", "));
        let (why, instead) = match self.uses_proxies {
            true => ("does not use this variable", "Set https_proxy too, get"),
            false => ("ignores proxies or is not known to use them", "Get"),
        };
        Err(BuildError::Unsupported(format!(
            "{drv}: its own builder downloads with {program}, which {why}, so it could go around \
             your proxy ({set}). {instead} the output from a binary cache, or unset {set} for \
             this run if a direct connection is fine"
        )))
    }
}

/// Whether the package `name`, with its version, uses proxies. None if it is not
/// one of [PROGRAMS].
fn uses_proxies(name: &str) -> Option<bool> {
    PROGRAMS.iter().find_map(|(program, first, last)| {
        let version = name.strip_prefix(program)?;
        let parts = version.strip_prefix('-').unwrap_or_default().split('.');
        let parts: Result<Vec<u32>, _> = parts.map(str::parse).collect();
        let version = parts.ok().and_then(|parts| Version::try_from(parts).ok());
        Some(version.is_some_and(|version| (first..=last).contains(&&version)))
    })
}

/// Whether to look up the names of hosts, which needs the network.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lookup {
    No,
    Yes,
}

/// Fail if a variable of `set`, by name and value, has a proxy on this machine.
pub(super) fn check(drv: &str, set: &[(&str, String)], lookup: Lookup) -> Result<(), BuildError> {
    let mut remote = Vec::new();
    for (name, value) in set {
        let url = match *name {
            // Hosts that need no proxy.
            "no_proxy" | "NO_PROXY" => continue,
            // Go skips empty entries. It asks a later one only if those before
            // it have no answer, so it may need none on this machine. If it
            // does, it reports a refused connection at once and does not hang.
            super::GOPROXY => value
                .split([',', '|'])
                .find(|entry| !entry.trim().is_empty())
                .unwrap_or_default(),
            _ => value,
        };
        let host = host(url);
        if host.is_empty() || remote.contains(&host) {
            continue;
        }
        if is_here(&host, lookup) {
            return Err(BuildError::Unsupported(format!(
                "{drv}: its own builder would use the proxy in {name}, which is on this machine \
                 ({host}). Builders with network access can't reach this machine. Use a proxy on \
                 another host, get the output from a binary cache, or unset {name} if the builder \
                 can do without a proxy"
            )));
        }
        remote.push(host);
    }
    Ok(())
}

/// The host of `url`, which may lack its scheme, in lower case and without the
/// brackets and the zone of an IPv6 address.
fn host(url: &str) -> String {
    let url = url.trim();
    // Some programs also take `http:127.0.0.1`.
    let rest = match url.split_once(':') {
        Some((scheme, rest)) if rest.starts_with("//") || is_scheme(scheme) => {
            rest.trim_start_matches('/')
        }
        _ => url,
    };
    let place = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let place = place.rsplit('@').next().unwrap_or_default();
    let host = match place.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        // More than one colon is an address without its brackets.
        None => match place.split_once(':') {
            Some((host, port)) if !port.contains(':') => host,
            _ => place,
        },
    };
    let host = host.split('%').next().unwrap_or_default();
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

fn is_scheme(text: &str) -> bool {
    let known = [
        "http", "https", "ftp", "socks", "socks4", "socks4a", "socks5", "socks5h",
    ];
    known.iter().any(|scheme| text.eq_ignore_ascii_case(scheme))
}

fn is_here(host: &str, lookup: Lookup) -> bool {
    if let Ok(address) = host.parse::<IpAddr>() {
        return is_own(address);
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // Programs also take `127.1`, `0x7f000001` and the like, which look up as
    // addresses without a name server.
    let number = |part: &str| match part.strip_prefix("0x") {
        Some(digits) => digits.chars().all(|digit| digit.is_ascii_hexdigit()),
        None => !part.is_empty() && part.chars().all(|digit| digit.is_ascii_digit()),
    };
    if lookup == Lookup::No && !host.split('.').all(number) {
        return false;
    }
    static FOUND: Mutex<BTreeMap<String, bool>> = Mutex::new(BTreeMap::new());
    remembered(&FOUND, host, resolves_here)
}

/// The answer for `host`, which is looked up once for all builders of this
/// process: a name server may not answer at all. What a builder can reach does
/// not depend on it.
fn remembered(
    found: &Mutex<BTreeMap<String, bool>>,
    host: &str,
    find: impl FnOnce(&str) -> bool,
) -> bool {
    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(here) = found.get(host) {
        return *here;
    }
    let here = find(host);
    found.insert(host.to_owned(), here);
    here
}

fn resolves_here(host: &str) -> bool {
    let (sender, receiver) = mpsc::channel();
    let name = host.to_owned();
    let started = std::thread::Builder::new()
        .name("jdix-lookup".into())
        .spawn(move || {
            let found = (name.as_str(), 0).to_socket_addrs();
            let _ = sender.send(found.is_ok_and(|mut all| all.any(|found| is_own(found.ip()))));
        });
    started.is_ok() && receiver.recv_timeout(LOOKUP).unwrap_or(false)
}

/// Whether `address` leads to this machine.
fn is_own(address: IpAddr) -> bool {
    let address = match address {
        IpAddr::V6(v6) if v6 != Ipv6Addr::LOCALHOST && !v6.is_unspecified() => {
            // `::ffff:127.0.0.1`, and the older `::127.0.0.1`.
            v6.to_ipv4().map_or(address, IpAddr::V4)
        }
        _ => address,
    };
    address.is_loopback() || address.is_unspecified() || crate::sandbox::is_local_address(address)
}

#[cfg(test)]
mod tests;
