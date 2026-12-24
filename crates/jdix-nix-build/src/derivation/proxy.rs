//! Proxies on this machine, which a builder with network access can't reach.
//!
//! Its network leads to none of the addresses of this machine, so a program in
//! it would fail for no visible reason, or wait forever.
use crate::BuildError;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv6Addr, ToSocketAddrs};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

/// How long a name server may take. The build itself has to look up the same
/// name, so this only decides about the message.
const LOOKUP: Duration = Duration::from_secs(5);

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
