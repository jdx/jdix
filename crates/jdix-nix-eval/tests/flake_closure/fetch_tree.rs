//! Every fixture supplies the entire pinned tree. Only `locked` and
//! `get_flake` use a fetcher.
#[path = "fetch_tree/external.rs"]
mod external;
#[path = "fetch_tree/get_flake.rs"]
mod get_flake;
#[path = "fetch_tree/locked.rs"]
mod locked;
#[path = "fetch_tree/shallow.rs"]
mod shallow;

use super::{Archive, Error, FlakeClosure, Value, archive, closure, github, json, lock};

const REV: &str = "86d69d58eb7b2ebb43f9bf98e972d91ca5b6d0a3";
const HASH: &str = "sha256-aaV2Kpry8ORXeD1WiQK3Qt6utxo+Nfc/s04ELY+PBa0=";
const SOURCE: &str = "/nix/store/8lrhnryk19ngz95vnvv2m61b4jp4spvm-source";
const REQUEST: &str = r#"type = "github"; owner = "example"; repo = "grammars";
    rev = "86d69d58eb7b2ebb43f9bf98e972d91ca5b6d0a3";"#;

fn grammar() -> Archive {
    archive(&[("tree-sitter.json", r#"{"metadata":{"version":"4.2.0"}}"#)])
}

fn node(files: &Archive) -> Value {
    let mut node = github("grammars", &files.hash);
    node["locked"]["rev"] = json!(REV);
    node["flake"] = json!(false);
    node
}

fn resolve(files: &Archive, pin: Value, request: &str) -> Result<FlakeClosure, Error> {
    let flake = r#"{
        inputs.data = { url = "github:example/grammars"; flake = false; };
        outputs = { self, data }: let
            src = builtins.fetchTree { REQUEST };
            file = "${src}/${data.subpath or "."}/tree-sitter.json";
            version = if builtins.pathExists file then
                (builtins.fromJSON (builtins.readFile file)).metadata.version else "0";
        in { packages.x86_64-linux.default =
            assert src == data.sourceInfo;
            assert builtins.getContext src.outPath == { "SOURCE".path = true; };
            derivation {
                name = "grammar-${version}+${src.shortRev}";
                builder = "/ignore"; system = "x86_64-linux";
                inherit src;
                sha = src.narHash;
                commit = src.rev;
                modified = src.lastModifiedDate;
            };
        };
    }"#
    .replace("SOURCE", SOURCE)
    .replace("REQUEST", request);
    let lock = lock(json!({"tree":pin}), json!({"data":"tree"}));
    closure(&flake, &lock, &[("tree", files)], "default")
}

#[test]
fn github_fetch_tree_reuses_the_verified_source_identity_and_context() {
    // Nix 2.36.0, fetchTree of the same synthetic commit via local shallow Git.
    // The derivation consumes only the metadata shared with the GitHub fetcher.
    let files = grammar();
    assert_eq!(files.hash, HASH);
    for request in [
        REQUEST.to_owned(),
        format!(r#"{REQUEST} narHash = "{HASH}";"#),
        // GitHub names ignore ASCII case.
        REQUEST.replace("example", "Example"),
        REQUEST.replace("grammars", "Grammars"),
    ] {
        let found = resolve(&files, node(&files), &request).unwrap();
        assert_eq!(found.sources, [SOURCE.to_owned()].into());
        assert_eq!(
            found.drv_path,
            "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
        );
        assert_eq!(
            found.outputs()["out"],
            "/nix/store/phpc5v00rpybxdzagxgfxajzy9g449dz-grammar-4.2.0+86d69d5"
        );
    }
}

#[test]
fn fetch_tree_never_substitutes_a_different_pin_or_ignores_options() {
    let files = grammar();
    for request in [
        REQUEST.replace("example", "examples"),
        REQUEST.replace("grammars", "other"),
        REQUEST.replace(REV, &REV[..7]),
        REQUEST.replace(REV, super::REV),
        REQUEST.replace("github", "gitlab"),
        REQUEST.replace("\"example\"", r#""${data.outPath}""#),
        format!(r#"{REQUEST} narHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";"#),
        format!(r#"{REQUEST} host = "other.invalid";"#),
        format!(r#"{REQUEST} ref = "main";"#),
        format!("{REQUEST} submodules = true;"),
    ] {
        // A pin the lock lacks would need a fetch, never a substitute.
        let err = resolve(&files, node(&files), &request).unwrap_err();
        assert!(
            err.to_string().contains("fetchTree")
                || matches!(err.root(), Error::FetchUnavailable(_)),
            "{request}: {err}"
        );
    }
    let other = archive(&[("tree-sitter.json", "{}")]);
    assert!(matches!(
        resolve(&other, node(&files), REQUEST),
        Err(Error::Inputs(_))
    ));
}

#[test]
fn inconsistent_candidates_are_never_selected_by_label_or_hash() {
    let files = grammar();
    let flake = r#"{
        inputs.a = { url = "github:example/grammars"; flake = false; };
        inputs.b = { url = "github:example/grammars"; flake = false; };
        outputs = { self, ... }: {
            packages.x86_64-linux.default = derivation {
                name = "two"; builder = "/ignore"; system = "x86_64-linux";
                src = fetchTree { REQUEST narHash = "HASH"; };
            };
        };
    }"#
    .replace("REQUEST", REQUEST)
    .replace("HASH", HASH);
    let run = |second: &Archive, pin: Value| {
        let lock = lock(json!({"a":node(&files),"b":pin}), json!({"a":"a","b":"b"}));
        closure(&flake, &lock, &[("a", &files), ("b", second)], "default")
    };
    run(&files, node(&files)).unwrap();
    let other = archive(&[("tree-sitter.json", "{}")]);
    let mut stale = node(&files);
    stale["locked"]["lastModified"] = json!(123);
    // Nor by the spelling of a name that GitHub reads the same.
    let mut respelled = node(&other);
    respelled["locked"]["owner"] = json!("Example");
    for result in [
        run(&other, node(&other)),
        run(&files, stale),
        run(&other, respelled),
    ] {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("ambiguous builtins.fetchTree")
        );
    }
}

#[test]
fn incomplete_or_inapplicable_github_metadata_does_not_authorize_lookup() {
    let files = grammar();
    let mut missing = node(&files);
    missing["locked"]
        .as_object_mut()
        .unwrap()
        .remove("lastModified");
    let mut count = node(&files);
    count["locked"]["revCount"] = json!(1);
    // The lock fixes the hash but cannot supply sourceInfo, so only a
    // fetch could serve the commit.
    for pin in [missing, count] {
        assert_eq!(
            resolve(&files, pin, REQUEST).unwrap_err().root(),
            &Error::FetchUnavailable(format!("github:example/grammars/{REV}"))
        );
    }
    let mut zero = node(&files);
    zero["locked"]["rev"] = json!("0".repeat(40));
    assert!(resolve(&files, zero, &REQUEST.replace(REV, &"0".repeat(40))).is_err());
}
