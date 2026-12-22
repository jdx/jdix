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
        source.replace("follows = \"systems\"", "follows = \"lib\""),
    ] {
        assert!(
            matches!(reconcile(&wrong, &lock), Err(Error::DeclarationMismatch(_))),
            "{wrong}"
        );
    }
    // The lock's flag wins over the declared one.
    let graph = reconcile(&source.replace("flake = false;", ""), &lock).unwrap();
    assert!(!graph.nodes["systems"].flake);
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

#[test]
fn structured_gitlab_ref_requires_the_exact_original_and_a_locked_revision() {
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    for section in ["original", "locked"] {
        node[section]["type"] = json!("gitlab");
    }
    node["original"]["ref"] = json!("main");
    let source =
        flake(r#"lib = { type = "gitlab"; owner = "tools"; repo = "helpers"; ref = "main"; };"#);
    let raw = lock.to_string();
    assert_eq!(reconcile(&source, &raw).unwrap(), resolve(&raw).unwrap());
    for invalid in [
        source.replace("main", "other"),
        source.replace("ref =", "rev ="),
        flake(r#"lib.url = "gitlab:tools/helpers/main";"#),
        flake(r#"lib.url = "gitlab:tools/helpers?ref=main";"#),
    ] {
        assert!(reconcile(&invalid, &raw).is_err(), "{invalid}");
    }
    for (section, key, value) in [
        ("original", "rev", json!(REV)),
        ("locked", "rev", json!("0".repeat(40))),
        ("locked", "narHash", json!("invalid")),
    ] {
        let mut wrong = lock.clone();
        wrong["nodes"]["helpers_2"][section][key] = value;
        assert!(reconcile(&source, &wrong.to_string()).is_err());
    }
    for name in ["HEAD", "deadbeef", "a..b", "ref?dir=other"] {
        assert!(reconcile(&source.replace("main", name), &raw.replace("main", name)).is_err());
    }
}

#[test]
fn structured_sourcehut_inputs_match_exact_fields() {
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    for section in ["original", "locked"] {
        node[section]["type"] = json!("sourcehut");
        node[section]["owner"] = json!("~tools");
        node[section]["dir"] = json!("pkgs/tools");
    }
    node["original"]["ref"] = json!("main");
    let source = flake(
        r#"lib = { type = "sourcehut"; owner = "~tools"; repo = "helpers"; ref = "main"; dir = "pkgs/tools"; };"#,
    );
    let raw = lock.to_string();
    assert_eq!(reconcile(&source, &raw).unwrap(), resolve(&raw).unwrap());
    for wrong in [
        source.replace("~tools", "tools"),
        source.replace("main", "other"),
        source.replace("pkgs/tools", "other"),
        source.replace("ref =", "rev ="),
    ] {
        assert!(reconcile(&wrong, &raw).is_err(), "{wrong}");
    }
}
