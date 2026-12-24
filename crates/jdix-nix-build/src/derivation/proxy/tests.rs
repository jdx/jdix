use super::*;
use crate::derivation::Derivation;
use serde_json::{Value, json};

fn refused(name: &str, url: &str, lookup: Lookup) -> Option<String> {
    match check("the.drv", &[(name, url.into())], lookup) {
        Ok(()) => None,
        Err(BuildError::Unsupported(error)) => Some(error),
        Err(error) => panic!("{url}: {error}"),
    }
}

/// An address of this machine other than the loopback ones, if it has any.
fn own_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // This only chooses the route. Nothing is sent.
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().unwrap().ip()).filter(|own| !own.is_loopback())
}

#[test]
fn a_proxy_on_this_machine_is_refused() {
    let mut urls: Vec<String> = [
        "http://127.0.0.1:3128",
        "127.0.0.1:3128",
        "127.0.0.1",
        " HTTP://127.8.9.10:3128/ ",
        "http://localhost:3128",
        "LocalHost.:3128",
        "http://proxy.localhost:3128",
        "http://0.0.0.0:3128",
        "http://[::1]:3128",
        "[::1]",
        "::1",
        "socks5h://[::]:1080",
        "http://[::ffff:127.0.0.1]:3128",
        "http://[::ffff:7f00:1]:3128",
        "http://[::127.0.0.1]:3128",
        "http://127.1:3128",
        "http://0x7f000001:3128",
        "http://2130706433:3128",
        "http:127.0.0.1:3128",
        "http:/localhost:3128",
        "socks5:127.0.0.1",
    ]
    .map(String::from)
    .into();
    if let Some(IpAddr::V4(own)) = own_address() {
        urls.push(format!("http://{own}:3128"));
        urls.push(format!("http://[::ffff:{own}]:3128"));
    }
    for url in urls {
        let error = refused("https_proxy", &url, Lookup::No).expect(&url);
        assert!(error.contains("the proxy in https_proxy"), "{error}");
        assert!(
            error.contains("Builders with network access can't reach this machine"),
            "{error}"
        );
    }
}

#[test]
fn a_proxy_elsewhere_is_not() {
    for url in [
        "",
        "http://192.0.2.1:3128",
        "http://[2001:db8::1]:3128",
        "[2001:db8::1]:3128",
        "http://[::ffff:192.0.2.1]:3128",
        "http://proxy.example:3128",
        "http://localhost.example:3128",
        "http://notlocalhost:3128",
        "http://127.example:3128",
        "http:proxy.example:3128",
        "http:3128",
    ] {
        assert_eq!(refused("http_proxy", url, Lookup::No), None, "{url}");
    }
    // One that can't be looked up is no reason to refuse.
    assert_eq!(
        refused("http_proxy", "http://proxy.invalid:3128", Lookup::Yes),
        None
    );
    assert_eq!(
        refused("no_proxy", "localhost,127.0.0.1", Lookup::Yes),
        None
    );
}

/// Go skips empty entries, and may never need a later one.
#[test]
fn only_the_first_go_proxy_has_to_be_elsewhere() {
    for list in [
        "http://localhost:3000,direct",
        ",http://localhost:3000",
        "|http://localhost:3000",
        " ,| ,http://localhost:3000|https://proxy.example",
    ] {
        assert!(refused("GOPROXY", list, Lookup::No).is_some(), "{list}");
    }
    for list in [
        "https://proxy.example,http://localhost:3000",
        "https://proxy.example|http://localhost:3000",
        ",https://proxy.example,http://localhost:3000",
        "direct",
        "off",
        ",",
    ] {
        assert_eq!(refused("GOPROXY", list, Lookup::No), None, "{list}");
    }
}

#[test]
fn a_name_is_looked_up_once() {
    let found = Mutex::new(BTreeMap::new());
    for here in [false, true] {
        let host = here.to_string();
        assert_eq!(remembered(&found, &host, |_| here), here);
        let again = |_: &str| panic!("looked up again");
        assert_eq!(remembered(&found, &host, again), here);
    }
}

#[test]
fn hosts_are_found_in_every_form() {
    for (url, expected) in [
        ("proxy", "proxy"),
        ("proxy:80", "proxy"),
        ("http://Proxy.Example.:80/", "proxy.example"),
        ("http://[FE80::1%25eth0]:80", "fe80::1"),
        ("fe80::1%eth0", "fe80::1"),
        ("http://user:pass@host:80", "host"),
        ("socks.corp:1080", "socks.corp"),
        ("socks-proxy:1080", "socks-proxy"),
        ("SOCKS5h:proxy:1080", "proxy"),
    ] {
        assert_eq!(host(url), expected, "{url}");
    }
}

/// A fixed output whose derivation is changed by `edit`.
fn fixed(edit: impl FnOnce(&mut Value)) -> Derivation {
    let hash = jdix_store::derivation::FixedHash::Flat([0; 32]);
    let out = jdix_store::identity::FixedOutput::from_hash("source", hash).unwrap();
    let mut drv = json!({
        "version": 4, "name": "source", "system": "x86_64-linux", "builder": "/bin/sh", "args": [],
        "env": { "out": out.path },
        "inputs": { "srcs": [], "drvs": {} },
        "outputs": { "out": { "method": hash.method(), "hash": hash.sri() } },
    });
    edit(&mut drv);
    let name = format!("{}-source.drv", "1".repeat(32));
    Derivation::parse_fixed(&name, &drv.to_string()).unwrap()
}

#[test]
fn every_builder_gets_the_proxies_and_nothing_else() {
    use crate::derivation::PROXY_VARIABLES;
    let all = PROXY_VARIABLES.to_vec();
    assert_eq!(fixed(|_| {}).impure_variables(), all);
    let drv = fixed(|drv| drv["env"]["impureEnvVars"] = json!("HOME TOKEN https_proxy"));
    assert_eq!(drv.impure_variables(), all);
    let drv = fixed(|drv| drv["env"]["impureEnvVars"] = json!("GOPROXY"));
    assert_eq!(drv.impure_variables(), [&all[..], &["GOPROXY"]].concat());
    // A value of the derivation stays, unless it asks for that of the host.
    let without: Vec<_> = all
        .iter()
        .filter(|name| !name.eq_ignore_ascii_case("https_proxy"))
        .copied()
        .collect();
    let edits: [fn(&mut Value); 4] = [
        |drv| drv["env"]["https_proxy"] = json!("http://127.0.0.1:1"),
        |drv| drv["env"]["HTTPS_PROXY"] = json!(""),
        |drv| drv["structuredAttrs"] = json!({ "https_proxy": "x" }),
        |drv| drv["structuredAttrs"] = json!({ "env": { "https_proxy": "x" } }),
    ];
    for edit in edits {
        assert_eq!(fixed(edit).impure_variables(), without);
    }
    let drv = fixed(|drv| {
        drv["env"]["https_proxy"] = json!("");
        drv["env"]["HTTPS_PROXY"] = json!("");
        drv["env"]["impureEnvVars"] = json!("https_proxy");
    });
    assert!(drv.impure_variables().contains(&"https_proxy"));
    assert!(!drv.impure_variables().contains(&"HTTPS_PROXY"));
}

/// Only what the builder gets is looked at.
#[test]
fn a_builder_with_its_own_proxy_may_start() {
    let host = |name: &str| (name == "https_proxy").then(|| "http://127.0.0.1:3128".to_owned());
    let check = |drv: Derivation| drv.check_impure_values(host, Lookup::No);
    assert!(check(fixed(|_| {})).is_err());
    check(fixed(|drv| {
        drv["env"]["https_proxy"] = json!("http://127.0.0.1:8080");
    }))
    .unwrap();
    let secret = |name: &str| (name == "ALL_PROXY").then(|| "http://me:pw@proxy.example".into());
    let error = fixed(|_| {}).check_impure_values(secret, Lookup::No);
    let error = error.unwrap_err().to_string();
    assert!(
        error.contains("a user name or password") && !error.contains("pw"),
        "{error}"
    );
}
