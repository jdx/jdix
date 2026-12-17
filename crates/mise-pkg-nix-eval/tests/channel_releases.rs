use mise_pkg_nix_eval::locked_inputs::{Forge, Location, fetch_pins, reconcile};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const CHANNEL: &str = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";
const RELEASE: &str =
    "https://releases.nixos.org/nixos/unstable/nixos-26.11pre1234.0123456789ab/nixexprs.tar.xz";

fn lock(channel: &str, release: &str) -> Value {
    json!({"version":7,"root":"root","nodes":{
        "root":{"inputs":{"pkgs":"source"}},
        "source":{
            "original":{"type":"tarball","url":channel},
            "locked":{"type":"tarball","url":release,"rev":REV,"lastModified":123,
                "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}
        }
    }})
}

fn flake(url: &str) -> String {
    format!(r#"{{ inputs.pkgs.url = "{url}"; outputs = {{ self, pkgs }}: {{}}; }}"#)
}

#[test]
fn channel_declarations_match_only_the_corresponding_release() {
    let nixpkgs = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
    let release =
        "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1234.0123456789ab/nixexprs.tar.zst";
    for (channel, url) in [(CHANNEL, RELEASE), (nixpkgs, release)] {
        let text = lock(channel, url).to_string();
        let graph = reconcile(&flake(channel), &text).unwrap();
        let pin = graph.nodes["source"].source.as_ref().unwrap();
        assert_eq!(pin.forge, Forge::NixosReleases);
        assert_eq!(format!("https://releases.nixos.org/{}", pin.repo), url);
        assert_eq!(pin.rev, REV);
        assert_eq!(pin.last_modified, Some(123));
        assert_eq!(
            fetch_pins(&text).unwrap()["source"].location,
            Location::Tarball { url: url.into() }
        );
        assert!(reconcile(&flake(url), &text).is_err());
    }
    for wrong in [
        nixpkgs.to_string(),
        CHANNEL.replace(".xz", ".zst"),
        CHANNEL.replace("channels.", "other."),
    ] {
        assert!(reconcile(&flake(&wrong), &lock(&wrong, RELEASE).to_string()).is_err());
    }
}

#[test]
fn an_indirect_nixpkgs_channel_must_match_the_lock() {
    let mut data = lock(CHANNEL, &RELEASE.replace(".xz", ".zst"));
    data["nodes"]["source"]["original"] =
        json!({"type":"indirect","id":"nixpkgs","ref":"nixos-unstable"});
    let source = flake("nixpkgs/nixos-unstable");
    reconcile(&source, &data.to_string()).unwrap();
    for (key, value) in [("id", "other"), ("ref", "nixpkgs-unstable"), ("dir", "lib")] {
        let mut bad = data.clone();
        bad["nodes"]["source"]["original"][key] = json!(value);
        assert!(reconcile(&source, &bad.to_string()).is_err());
    }
}

#[test]
fn reject_ambiguous_locations_or_weakened_pins() {
    for url in [
        RELEASE.replace("https:", "http:"),
        RELEASE.replace("nixos.org/", "nixos.org.invalid/"),
        RELEASE.replace("nixos.org/", "nixos.org@other.invalid/"),
        RELEASE.replace("unstable/", "unstable/../"),
        RELEASE.replace("pre1234", "pre1%2f"),
        RELEASE.replace("1234.", &format!("{}.", "1".repeat(4096))),
        RELEASE.replace("0123456789ab", "0123456789ac"),
        RELEASE.replace("0123456789ab", "0123456"),
        format!("{RELEASE}?dir=lib"),
    ] {
        assert!(
            reconcile(&flake(CHANNEL), &lock(CHANNEL, &url).to_string()).is_err(),
            "{url}"
        );
    }
    for (section, key, value) in [
        ("locked", "rev", json!("0123456789ab")),
        ("locked", "narHash", json!("sha256-bad")),
        ("locked", "lastModified", json!(-1)),
        ("locked", "lastModified", json!(u64::MAX)),
        ("locked", "revCount", json!(23)),
        ("locked", "dir", json!("lib")),
        ("locked", "unpack", json!(false)),
        ("original", "host", json!("other.invalid")),
    ] {
        let mut data = lock(CHANNEL, RELEASE);
        data["nodes"]["source"][section][key] = value;
        assert!(
            reconcile(&flake(CHANNEL), &data.to_string()).is_err(),
            "{key}"
        );
    }
}
