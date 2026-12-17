use super::digest;
use super::fixture::{self, directory, file, from_entries};
use mise_pkg_nix_build::{BuildError, FlakeSources, LockedFlakeBundle};
use serde_json::json;
use std::collections::BTreeMap;

const PIN: &str = "sha256-TjcPwjMj0x5aK2IvT12TxtGkCmBVHkQgOo4OCM+vgSo=";
const CHILD: &[u8] = br#"{
    inputs.data = { url = "github:team/mono?dir=pkg-data"; flake = false; };
    outputs = inputs: { name = import ./name.nix; };
}"#;

fn monorepo() -> Vec<u8> {
    from_entries(&[
        (
            b"pkg",
            directory(&[
                (b"Cargo.toml", file(b"sibling")),
                (b"flake.nix", file(CHILD)),
                (b"name.nix", file(br#""child""#)),
            ]),
        ),
        (b"pkg-data", directory(&[(b"name.nix", file(br#""raw""#))])),
    ])
}

// Input names and lock labels deliberately collide. The same archive
// supplies both the flake and the raw tree followed through its input.
fn lock() -> String {
    let node = |repo: &str, dir: &str, pin: &str| {
        json!({
            "original":{"type":"github","owner":"team","repo":repo,"dir":dir},
            "locked":{"type":"github","owner":"team","repo":repo,"dir":dir,
                      "rev":"a".repeat(40),"narHash":pin}
        })
    };
    let mut child = node("mono", "pkg", PIN);
    child["inputs"] = json!({"data":"leaf"});
    let mut raw = node("mono", "pkg-data", PIN);
    raw["flake"] = json!(false);
    let mut unused = node("other", "sub", fixture::PIN);
    unused["flake"] = json!(false);
    json!({"root":"top","version":7,"nodes":{
        "top":{"inputs":{"app":"unused","unused":"app","assets":["app","data"]}},
        "unused":child,"leaf":raw,"app":unused
    }})
    .to_string()
}

fn archives<'a>(mono: &'a [u8], other: &'a [u8]) -> BTreeMap<String, &'a [u8]> {
    BTreeMap::from([
        ("unused".into(), mono),
        ("leaf".into(), mono),
        ("app".into(), other),
    ])
}

#[test]
fn named_package_follows_a_raw_input_without_merging_equal_pins() {
    let mono = monorepo();
    let other = fixture::archive();
    let lock = lock();
    let sources = FlakeSources::verify(&lock, digest(&lock), &archives(&mono, &other)).unwrap();
    let flake = r#"{
        inputs.app.url = "github:team/mono?dir=pkg";
        inputs.assets.follows = "app/data";
        inputs.unused = { url = "github:team/other?dir=sub"; flake = false; };
        outputs = inputs: {
            packages.x86_64-linux.probe = builtins.derivation {
                name = builtins.readFile (inputs.assets + "/Cargo.toml");
                builder = "/never/run";
                system = "x86_64-linux";
                args = [];
            };
            packages.x86_64-linux.default = throw "wrong package";
            packages.x86_64-linux.cli = builtins.derivation {
                name = "cli";
                builder = "/never/run";
                system = "x86_64-linux";
                args = [ (import ./name.nix) inputs.app.name (import (inputs.assets + "/name.nix")) ];
            };
        };
    }"#;
    let root = BTreeMap::from([
        ("flake.nix".into(), flake.to_owned()),
        ("name.nix".into(), r#""root""#.into()),
        ("Cargo.toml".into(), "root".into()),
    ]);
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    let plan = sources
        .plan_package(&root, pin, "x86_64-linux", "cli")
        .unwrap();
    assert_eq!(plan.name, "cli");
    assert_eq!(plan.args, ["root", "child", "raw"]);
    let missing = sources
        .plan_package(&root, pin, "x86_64-linux", "absent")
        .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains(r#"missing attribute "absent""#),
        "{missing}"
    );

    // Cargo.toml exists in the root, sibling and crate working directory.
    // The raw input should resolve it only inside pkg-data.
    let err = sources
        .plan_package(&root, pin, "x86_64-linux", "probe")
        .unwrap_err();
    assert!(
        err.to_string().contains("missing source file") && err.to_string().contains("Cargo.toml"),
        "{err}"
    );
}

#[test]
fn checks_unused_archive_even_when_input_names_are_valid_labels() {
    let mono = monorepo();
    let lock = lock();
    let changed = fixture::linked_flake();
    // linked_flake changes bytes outside the unused node's selected sub/.
    let check = |bindings: &BTreeMap<String, &[u8]>| {
        let result = FlakeSources::verify(&lock, digest(&lock), bindings);
        assert!(
            matches!(result, Err(BuildError::Invalid(s)) if s.contains("app") && s.contains("SHA-256"))
        );
    };
    check(&archives(&mono, &changed));
    let other = fixture::archive();
    let mut bindings = archives(&mono, &other);
    bindings.insert("app".into(), &mono);
    bindings.insert("unused".into(), &other);
    check(&bindings);
}
