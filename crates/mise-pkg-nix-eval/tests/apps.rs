#![cfg(feature = "verified-sources")]

use mise_pkg_nix_eval::Error;
use mise_pkg_nix_eval::verified::{Installable, ResolvedInstallable, resolve_installable};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const FLAKE: &str = include_str!("fixtures/flake-app/flake.nix");

fn resolve(flake: &str, name: Option<&str>) -> Result<ResolvedInstallable, Error> {
    let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    resolve_installable(
        LOCK,
        &root,
        &BTreeMap::new(),
        "x86_64-linux",
        Installable::App(name),
    )
}

#[test]
fn app_program_and_context_match_nix_2_36() {
    // nix eval .#apps.x86_64-linux.default --json --apply
    // 'a: { inherit (a) program; deps = builtins.getContext a.program; }'
    let app = resolve(FLAKE, None).unwrap();
    assert_eq!(app.closure.attribute, "apps.x86_64-linux.default");
    assert_eq!(
        app.program.as_deref(),
        Some("/nix/store/1cjaqdvyi1v537j5i7mcp005f71snikj-my-tool-3.4/libexec/inspect")
    );
    assert_eq!(
        app.closure.drv_path,
        "/nix/store/xzh1asnivgrmc4db707xfm1syqr1cvnr-my-tool-3.4.drv"
    );
    assert_eq!(app.closure.derivations.len(), 2);
    assert!(
        app.closure
            .derivations
            .contains_key("/nix/store/m7yq389gmprf917fd6zff5smyf6gppy8-sample-data.drv")
    );
    for name in [
        "inspect",
        ".apps.x86_64-linux.inspect",
        r#"."apps".x86_64-linux."inspect""#,
    ] {
        let named = resolve(FLAKE, Some(name)).unwrap();
        assert_eq!(named.closure.attribute, "apps.x86_64-linux.inspect");
        assert_eq!(named.program, app.program);
        assert_eq!(named.closure.to_json(), app.closure.to_json());
    }
}

#[test]
fn package_program_prefers_main_program_then_pname_then_unversioned_name() {
    for (name, bin) in [
        ("main", "chosen"),
        ("custom", "override"),
        ("tool", "my-tool"),
    ] {
        let app = resolve(FLAKE, Some(name)).unwrap();
        assert_eq!(
            app.closure.attribute,
            format!("packages.x86_64-linux.{name}")
        );
        assert_eq!(
            app.program.unwrap(),
            format!("{}/bin/{bin}", app.closure.outputs()["out"])
        );
    }
}

fn select(fields: &str, name: Option<&str>) -> Result<ResolvedInstallable, Error> {
    let flake = format!(
        r#"{{
        outputs = {{ self }}: let
            mk = name: derivation {{ inherit name; system = "x86_64-linux"; builder = "/never-built"; }};
            tool = mk "tool";
            other = mk "other";
            app = {{ type = "app"; program = "${{tool}}/bin/tool"; }};
        in {{ {fields} }};
    }}"#
    );
    resolve(&flake, name)
}

#[test]
fn legacy_app_is_only_a_default_when_no_fragment_was_supplied() {
    let fields = "defaultApp.x86_64-linux = app; packages.x86_64-linux.default = other;";
    assert_eq!(
        select(fields, None).unwrap().closure.attribute,
        "defaultApp.x86_64-linux"
    );
    assert_eq!(
        select(fields, Some("default")).unwrap().closure.attribute,
        "packages.x86_64-linux.default"
    );
    assert_eq!(
        select("legacyPackages.x86_64-linux.tool = tool;", Some("tool"))
            .unwrap()
            .closure
            .attribute,
        "legacyPackages.x86_64-linux.tool"
    );
}

#[test]
fn reject_wrong_types_and_unknown_or_ambiguous_program_roots() {
    for bad in [
        "apps.x86_64-linux.default = tool; packages.x86_64-linux.default = tool;",
        "apps.x86_64-linux.default = throw \"broken\"; packages.x86_64-linux.default = tool;",
        "packages.x86_64-linux.default = app;",
        "packages.x86_64-linux.default = tool // { outPath = other.outPath; };",
        r#"packages.x86_64-linux.default = tool // { outputName = "nonexistent"; };"#,
        r#"packages.x86_64-linux.default = builtins.removeAttrs tool [ "outputName" ];"#,
        "packages.x86_64-linux.default = tool // { meta.mainProgram = \"../escape\"; };",
        "packages.x86_64-linux.default = tool // { meta.mainProgram = null; };",
    ] {
        select(bad, None).unwrap_err();
    }
    for program in [
        "null",
        r#""/bin/sh""#,
        r#""${self}/bin/other""#,
        r#""${tool}suffix/bin/other""#,
        r#""${tool}/../other""#,
        r#""${tool}/bin//test""#,
        r#""${tool}/${other}""#,
        r#""${tool.drvPath}""#,
        r#"builtins.unsafeDiscardStringContext "${tool}/bin/tool""#,
    ] {
        let fields =
            format!(r#"apps.x86_64-linux.default = {{ type = "app"; program = {program}; }};"#);
        assert!(select(&fields, None).is_err(), "{program}");
    }
}

// Nix 2.36 reads name even when mainProgram wins, but a scalar meta
// simply has no mainProgram. Probed with a nonexistent outputName so
// nix run stops before any build or execution.
#[test]
fn package_name_is_required_and_scalar_meta_falls_through() {
    for fields in [
        r#"packages.x86_64-linux.default = tool // { name = throw "name first"; meta.mainProgram = "ok"; };"#,
        r#"packages.x86_64-linux.default = (builtins.removeAttrs tool ["name"]) // { pname = "ok"; };"#,
    ] {
        select(fields, None).unwrap_err();
    }
    let app = select(
        r#"packages.x86_64-linux.default = tool // { meta = 1; pname = "fallback"; };"#,
        None,
    )
    .unwrap();
    assert_eq!(
        app.program.unwrap(),
        format!("{}/bin/fallback", app.closure.outputs()["out"])
    );
}

#[test]
fn package_names_use_the_text_but_never_change_the_program_root() {
    for field in ["meta.mainProgram", "pname", "name"] {
        let fields = format!(
            r#"packages.x86_64-linux.default = tool // {{
            {field} = (builtins.substring 0 0 other.outPath) + "example";
        }};"#
        );
        let app = select(&fields, None).unwrap();
        assert_eq!(
            app.program.unwrap(),
            format!("{}/bin/example", app.closure.outputs()["out"])
        );
        assert_eq!(app.closure.derivations.len(), 1);
        select(&fields.replace("example", "../other"), None).unwrap_err();
    }
}
