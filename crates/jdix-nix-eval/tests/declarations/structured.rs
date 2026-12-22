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
fn gitlab_url_refs_match_the_exact_original_and_never_a_revision() {
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    for section in ["original", "locked"] {
        node[section]["type"] = json!("gitlab");
    }
    let url = |suffix: &str| flake(&format!(r#"lib.url = "gitlab:tools/helpers{suffix}";"#));
    let plain = lock.to_string();
    // GitLab abbreviates a commit to eight digits.
    for name in ["main", "v1.2.3", "24.05", &REV[..8], &REV[..12], &REV[..39]] {
        lock["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        let raw = lock.to_string();
        for suffix in [format!("/{name}"), format!("?ref={name}")] {
            let source = url(&suffix);
            assert_eq!(reconcile(&source, &raw).unwrap(), resolve(&raw).unwrap());
            assert!(reconcile(&source, &plain).is_err());
            assert!(reconcile(&source.replace("gitlab", "github"), &raw).is_err());
            assert!(reconcile(&source.replace("tools/", "other/"), &raw).is_err());
        }
        for suffix in [
            "",
            "/other",
            "?ref=other",
            &format!("/{REV}"),
            &format!("?rev={name}"),
            &format!("/{name}?ref={name}"),
            &format!("?ref={name}&ref={name}"),
            &format!("/{name}/extra"),
            &format!("/{name}?dir=sub"),
        ] {
            assert_eq!(
                reconcile(&url(suffix), &raw),
                Err(Error::DeclarationMismatch("lib".into())),
                "{suffix}"
            );
        }
    }
    // An abbreviated commit must begin the locked revision, and equal the ref.
    for name in [
        "HEAD",
        "deadbeef",
        &REV[..7],
        &REV[1..9],
        &REV[..8].to_uppercase(),
        REV,
    ] {
        lock["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        for suffix in [format!("/{name}"), format!("?ref={name}")] {
            assert!(
                reconcile(&url(&suffix), &lock.to_string()).is_err(),
                "{suffix}"
            );
        }
    }
    let original = |key: &str, value: &str| {
        let mut lock: serde_json::Value = serde_json::from_str(&plain).unwrap();
        lock["nodes"]["helpers_2"]["original"][key] = json!(value);
        lock.to_string()
    };
    let short = &REV[..8];
    assert!(reconcile(&url(&format!("/{}", &REV[..9])), &original("ref", short)).is_err());
    assert!(reconcile(&url(&format!("/{REV}")), &original("ref", short)).is_err());
    assert!(reconcile(&url(&format!("/{short}")), &original("rev", REV)).is_err());
    // A subdirectory stays part of the declaration.
    let node = &mut lock["nodes"]["helpers_2"];
    node["original"]["ref"] = json!("main");
    for section in ["original", "locked"] {
        node[section]["dir"] = json!("sub");
    }
    let raw = lock.to_string();
    assert!(reconcile(&url("/main?dir=sub"), &raw).is_ok());
    for suffix in ["/main", "/main?dir=other", "?ref=main"] {
        assert!(reconcile(&url(suffix), &raw).is_err(), "{suffix}");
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
