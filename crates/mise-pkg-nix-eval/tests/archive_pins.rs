use mise_pkg_nix_eval::locked_inputs::reconcile;
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH: &str = "sha256-NB5oMeGIWt0KOJHHbV/SfRqHjI6D/OQWHUj80Iz8glA=";
const URL: &str =
    "https://github.com/demo/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";
const HUB: &str = "https://api.flakehub.com/f/pinned/DeterminateSystems/nixpkgs-weekly/0.1.123%2Brev-0123456789abcdef0123456789abcdef01234567/01a1e7ff-6305-7ad2-bb1f-9855526cb446/source.tar.gz";

fn accepts(original: Value, locked: Value) -> bool {
    let decl = original["url"]
        .as_str()
        .map(|url| format!(r#"inputs.nixpkgs.url = "{url}";"#))
        .unwrap_or_default();
    let flake = format!("{{ {decl} outputs = {{ self, nixpkgs }}: {{}}; }}");
    let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{"original":original,"locked":locked}}});
    reconcile(&flake, &lock.to_string()).is_ok()
}

#[test]
fn github_archives_require_an_exact_original_and_commit() {
    let original = |url: &str| json!({"type":"tarball","url":url});
    let locked = |url: &str| json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":0});
    assert!(accepts(original(URL), locked(URL)));
    assert!(!accepts(
        original(&URL.replace("demo", "other")),
        locked(URL)
    ));
    for url in [
        URL.replace("github.com", "github.com@other.org"),
        URL.replace("demo", ".."),
        URL.replace("lib", "../lib"),
        URL.replace(REV, "main"),
        URL.replace(REV, &"0".repeat(40)),
        format!("{URL}?foo"),
    ] {
        assert!(!accepts(original(&url), locked(&url)), "{url}");
    }
}

#[test]
fn indirect_archive_checks_embedded_metadata() {
    let original = json!({"type":"indirect","id":"nixpkgs"});
    let locked = json!({"type":"tarball","url":HUB,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":123});
    assert!(accepts(original.clone(), locked.clone()));
    for (field, value) in [
        ("url", json!(HUB.replace("6305", "../."))),
        ("revCount", json!(124)),
        ("rev", json!("1".repeat(40))),
        ("submodules", json!(true)),
        ("lastModified", json!(-1)),
        ("narHash", json!("bad")),
    ] {
        let mut bad = locked.clone();
        bad[field] = value;
        assert!(!accepts(original.clone(), bad), "{field}");
    }
    assert!(!accepts(json!({"type":"indirect","id":"other"}), locked));
}

#[cfg(feature = "verified-sources")]
#[test]
fn cache_only_pins_require_the_nixpkgs_registry_entry() {
    let locked = json!({"type":"path","path":"/nix/store/mwh7s9s7dvpagmjyzjshi6b09lrny18z-source","narHash":HASH,"lastModified":0});
    let original = json!({"type":"indirect","id":"nixpkgs"});
    assert!(accepts(original.clone(), locked.clone()));
    assert!(!accepts(
        json!({"type":"indirect","id":"other"}),
        locked.clone()
    ));
    for (field, value) in [
        ("rev", json!("0".repeat(40))),
        ("dir", json!("sub")),
        ("lastModified", json!(-1)),
        (
            "narHash",
            json!("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ),
    ] {
        let mut bad = locked.clone();
        bad[field] = value;
        assert!(!accepts(original.clone(), bad), "{field}");
    }
}

#[test]
fn flakehub_releases_match_their_declared_version_range() {
    // Lock shapes Nix 2.36 writes for FlakeHub inputs. The version range
    // in the original resolved to the locked release once, as in Nix.
    let crane = "https://api.flakehub.com/f/pinned/ipetkov/crane/0.24.0/01a024fa-8efd-7f73-ab14-d020d0f08bde/source.tar.gz";
    let compat = format!(
        "https://api.flakehub.com/f/pinned/edolstra/flake-compat/1.1.0/01948eb7-9cba-704f-bbf3-3fa956735b52/source.tar.gz?rev={REV}&revCount=69"
    );
    let fenix = format!(
        "https://api.flakehub.com/f/pinned/nix-community/fenix/0.1.2184%2Brev-{REV}/019550c8-7792-7766-8dd2-80fad5595f70/source.tar.gz"
    );
    let original = |url: &str| json!({"type":"tarball","url":url});
    let locked = |url: &str| json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":69});
    for (declared, url) in [
        ("https://flakehub.com/f/ipetkov/crane/0", crane),
        (
            "https://flakehub.com/f/edolstra/flake-compat/1.tar.gz",
            &compat,
        ),
        ("https://flakehub.com/f/nix-community/fenix/0.1", &fenix),
        ("https://flakehub.com/f/nix-community/fenix/*", &fenix),
        ("https://flakehub.com/f/ipetkov/crane/=0.24.0", crane),
        ("https://flakehub.com/f/ipetkov/crane/~0.24", crane),
        ("https://flakehub.com/f/ipetkov/crane/^0.24", crane),
    ] {
        assert!(accepts(original(declared), locked(url)), "{url}");
    }
    // The versioned key omits the query, which rev and revCount record.
    let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{
        "original":original("https://flakehub.com/f/edolstra/flake-compat/1.tar.gz"),
        "locked":locked(&compat)}}});
    let flake = r#"{ inputs.nixpkgs.url = "https://flakehub.com/f/edolstra/flake-compat/1.tar.gz"; outputs = { self, nixpkgs }: {}; }"#;
    let graph = reconcile(flake, &lock.to_string()).unwrap();
    let pin = graph.nodes["src"].source.as_ref().unwrap();
    assert_eq!(
        (pin.owner.as_str(), pin.repo.as_str(), pin.rev_count),
        (
            "edolstra",
            "flake-compat/1.1.0/01948eb7-9cba-704f-bbf3-3fa956735b52/source.tar.gz",
            Some(69)
        )
    );
    for declared in [
        "https://flakehub.com/f/other/crane/0",
        "https://flakehub.com/f/ipetkov/other/0",
        "https://flakehub.com/f/ipetkov/crane/0/x",
        "https://flakehub.com/f/ipetkov/crane/",
        "https://flakehub.com/f/ipetkov/crane/0?x=1",
        "https://api.flakehub.com/f/ipetkov/crane/0",
    ] {
        assert!(!accepts(original(declared), locked(crane)), "{declared}");
    }
    let declared = "https://flakehub.com/f/ipetkov/crane/0";
    for url in [
        crane.replace("0.24.0", &format!("0.24.0%2Brev-{}", "1".repeat(40))),
        crane.replace("0.24.0", "0.24.0%2F"),
        crane.replace("0.24.0", "."),
        crane.replace("0.24.0", ".."),
        crane.replace("0.24.0", "0..24"),
        crane.replace("0.24.0", "0.24."),
        crane.replace("0.24.0", "v0.24.0"),
        crane.replace("ipetkov", "ip%2Fetkov"),
        crane.replace("8efd", "../."),
        crane.replace("source.tar.gz", "other.tar.gz"),
        format!("{crane}/extra"),
        format!("{crane}?rev={REV}&revCount=70"),
        format!("{crane}?rev={}&revCount=69", "1".repeat(40)),
        format!("{crane}?foo"),
    ] {
        assert!(!accepts(original(declared), locked(&url)), "{url}");
    }
    // Only FlakeHub's weekly nixpkgs answers a bare `nixpkgs`.
    assert!(!accepts(
        json!({"type":"indirect","id":"nixpkgs"}),
        locked(crane)
    ));
    let weekly = HUB.replace("0.1.123", "0.1.69");
    assert!(accepts(
        json!({"type":"indirect","id":"nixpkgs"}),
        locked(&weekly)
    ));
}
