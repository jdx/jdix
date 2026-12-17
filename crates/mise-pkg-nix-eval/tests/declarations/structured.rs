use super::{Error, REV, flake, json, lock, reconcile, resolve};

#[test]
fn structured_forge_inputs_keep_flags_and_child_overrides() {
    let mut lock = lock();
    lock["nodes"]["helpers_2"]["original"]["ref"] = json!("nixpkgs-unstable");
    lock["nodes"]["helpers_2"]["inputs"] = json!({"systems":["systems"]});
    lock["nodes"]["app"]["inputs"]["systems"] = json!("systems");
    lock["nodes"]["systems"] = super::pin();
    let systems = &mut lock["nodes"]["systems"];
    systems["flake"] = json!(false);
    for key in ["original", "locked"] {
        systems[key]["type"] = json!("gitlab");
        systems[key]["rev"] = json!(REV);
        systems[key]["dir"] = json!("pkgs/tools");
    }
    let source = flake(&format!(
        r#"
        lib = {{
            type = "github"; owner = "tools"; repo = "helpers";
            ref = "nixpkgs-unstable";
            inputs.systems.follows = "systems";
        }};
        systems = {{
            type = "gitlab"; owner = "tools"; repo = "helpers";
            rev = "{REV}"; dir = "pkgs/tools"; flake = false;
        }};
    "#
    ));
    let lock = lock.to_string();
    assert_eq!(reconcile(&source, &lock).unwrap(), resolve(&lock).unwrap());
    for wrong in [
        source.replace("nixpkgs-unstable", "nixos-unstable"),
        source.replace("ref =", "rev ="),
        source.replace(REV, &"a".repeat(40)),
        source.replace("pkgs/tools", "other"),
        source.replace("flake = false;", ""),
        source.replace("follows = \"systems\"", "follows = \"lib\""),
    ] {
        assert!(
            matches!(reconcile(&wrong, &lock), Err(Error::DeclarationMismatch(_))),
            "{wrong}"
        );
    }
}

#[test]
fn structured_inputs_require_a_complete_literal_match() {
    let lock = lock().to_string();
    let source = flake(r#"lib = { type = "github"; owner = "tools"; repo = "helpers"; };"#);
    reconcile(&source, &lock).unwrap();
    for wrong in [
        source.replace("github", "gitlab"),
        source.replace("tools", "Tools"),
        source.replace("helpers", "other"),
        source.replace(r#"owner = "tools";"#, ""),
        source.replace(r#""tools""#, r#""${"tools"}""#),
        source.replace(r#""tools""#, r#"(throw "do not evaluate")"#),
        source.replace("type =", "ref = \"main\"; type ="),
        source.replace("type =", "url = \"github:tools/helpers\"; type ="),
        source.replace("type =", "host = \"example.org\"; type ="),
        source.replace("type =", "follows = \"lib\"; type ="),
    ] {
        assert!(reconcile(&wrong, &lock).is_err(), "{wrong}");
    }
}
