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
