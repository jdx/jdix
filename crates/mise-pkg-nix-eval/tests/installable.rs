#![cfg(feature = "verified-sources")]

use mise_pkg_nix_eval::Error;
use mise_pkg_nix_eval::verified::{FlakeClosure, Installable, flake_closure, installable_closure};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const SYSTEM: &str = "x86_64-linux";
const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const FLAKE: &str = include_str!("fixtures/dev-shell/flake.nix");

fn evaluate(flake: &str, target: Installable<'_>) -> Result<FlakeClosure, Error> {
    let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let inputs = BTreeMap::new();
    let result = installable_closure(LOCK, &root, &inputs, SYSTEM, target);
    if let Installable::Package(name) = target {
        assert_eq!(result, flake_closure(LOCK, &root, &inputs, SYSTEM, name));
    }
    result
}

#[test]
fn default_and_named_shells_match_the_nix_2_36_build_graph() {
    // nix derivation show --recursive path:...#devShells.x86_64-linux.default
    let default = evaluate(FLAKE, Installable::DevShell(None)).unwrap();
    assert_eq!(default.attribute, "devShells.x86_64-linux.default");
    assert_eq!(
        default.drv_path,
        "/nix/store/ph2nkd4j4fy4gc8xgnv04skr79ql2z09-tool-shell.drv"
    );
    assert_eq!(
        default.outputs()["out"],
        "/nix/store/1cf0f46nsn56a3m4w0lrnf1qyyaigwj7-tool-shell"
    );
    let env = &default.derivations[&default.drv_path].json["env"];
    assert_eq!(env["shellHook"], "echo inert-hook-data");
    let tool = evaluate(FLAKE, Installable::Package("default")).unwrap();
    assert_eq!(
        tool.drv_path,
        "/nix/store/zqgmczhzas1k3vr53kfs75m5j98jh5v3-local-tool.drv"
    );
    assert_eq!(env["nativeBuildInputs"], tool.outputs()["out"]);
    assert_eq!(default.derivations.len(), 2);
    assert_eq!(
        default.derivations[&tool.drv_path],
        tool.derivations[&tool.drv_path]
    );
    let named = evaluate(FLAKE, Installable::DevShell(Some("tools"))).unwrap();
    assert_eq!(named.attribute, "devShells.x86_64-linux.tools");
    assert_eq!(named.drv_path, default.drv_path);
    assert_eq!(named.to_json(), default.to_json());
}

fn select(fields: &str, name: Option<&str>) -> Result<String, Error> {
    let flake = format!(
        r#"{{
        outputs = {{self}}: let
            d = derivation {{ name = "test"; system = "{SYSTEM}"; builder = "/never-built"; }};
        in {{ {fields} }};
    }}"#
    );
    evaluate(&flake, Installable::DevShell(name)).map(|c| c.attribute)
}

// Probed with 'nix develop' on isolated, throw-only outputs in Nix 2.36.
#[test]
fn default_search_differs_from_explicit_default() {
    let fields = r#"
        devShell.x86_64-linux = d;
        packages.x86_64-linux.default = d;
        defaultPackage.x86_64-linux = throw "unselected";
    "#;
    for omitted in [None, Some("")] {
        assert_eq!(select(fields, omitted).unwrap(), "devShell.x86_64-linux");
    }
    assert_eq!(
        select(fields, Some("default")).unwrap(),
        "packages.x86_64-linux.default"
    );
    let legacy = "legacyPackages.x86_64-linux.default = d;";
    assert!(select(legacy, None).is_err());
    assert_eq!(
        select(legacy, Some("default")).unwrap(),
        "legacyPackages.x86_64-linux.default"
    );
    assert_eq!(
        select("defaultPackage.x86_64-linux = d;", None).unwrap(),
        "defaultPackage.x86_64-linux"
    );
}

#[test]
fn traverse_named_paths_in_outputs_only() {
    let fields = r#"
        devShells.x86_64-linux = 1;
        packages.x86_64-linux.tools.dev = d;
        legacyPackages.x86_64-linux.tools.dev = throw "unselected";
        tools.dev = d;
    "#;
    assert_eq!(
        select(fields, Some("tools.dev")).unwrap(),
        "packages.x86_64-linux.tools.dev"
    );
    assert_eq!(select(fields, Some(".tools.dev")).unwrap(), "tools.dev");
    assert_eq!(
        select("tools.dev = d;", Some("tools.dev")).unwrap(),
        "tools.dev"
    );
    assert!(select(fields, Some(".outputs.tools.dev")).is_err());
    assert_eq!(
        select("outputs.demo = d;", Some(".outputs.demo")).unwrap(),
        "outputs.demo"
    );
}

#[test]
fn errors_in_a_found_path_do_not_fall_back() {
    for bad in [
        "devShells = throw \"broken\";",
        "devShells.x86_64-linux.default = {}.missing;",
        "devShells.x86_64-linux.default = null;",
        "devShells.x86_64-linux.default = {type = \"app\";};",
        "devShells.x86_64-linux.default = {type = \"derivation\"; drvPath = \"fake\";};",
    ] {
        let fields = format!("{bad} packages.x86_64-linux.default = d;");
        select(&fields, None).unwrap_err();
    }
    let missing = select("", Some("nope")).unwrap_err().to_string();
    assert!(missing.contains("devShells.x86_64-linux.nope"));
    assert!(missing.contains("legacyPackages.x86_64-linux.nope"));
}

#[test]
fn reject_unsupported_paths_without_guessing() {
    for path in ["foo..bar", ".", "foo^out", "\"foo.bar\"", &"x".repeat(4097)] {
        assert!(matches!(
            select("", Some(path)),
            Err(Error::Unsupported("flake attribute path"))
        ));
    }
}
