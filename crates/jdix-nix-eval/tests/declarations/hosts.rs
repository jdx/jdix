//! GitLab inputs on another host. Stock Nix 2.36.0 keeps the lock for every
//! spelling accepted here, and replaces it when the host differs or is omitted.
use super::{Error, REV, flake, json, lock, reconcile, resolve};
use jdix_nix_eval::locked_inputs::Forge;
use serde_json::Value;

const HOST: &str = "gitlab.example.org";

fn hosted(original: Value) -> Value {
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    for section in ["original", "locked"] {
        node[section]["type"] = json!("gitlab");
        node[section]["host"] = json!(HOST);
    }
    for (key, value) in original.as_object().unwrap() {
        node["original"][key] = value.clone();
        if key == "dir" {
            node["locked"][key] = value.clone();
        }
    }
    lock
}

fn accepts(inputs: &str, lock: &Value) -> bool {
    reconcile(&flake(inputs), &lock.to_string()).is_ok()
}

fn url(query: &str) -> String {
    format!(r#"lib.url = "gitlab:tools/helpers{query}";"#)
}

#[test]
fn gitlab_urls_name_the_locked_host() {
    let plain = hosted(json!({}));
    let raw = plain.to_string();
    let graph = reconcile(&flake(&url("?host=gitlab.example.org")), &raw).unwrap();
    assert_eq!(graph, resolve(&raw).unwrap());
    let source = graph.nodes["helpers_2"].source.as_ref().unwrap();
    assert_eq!(source.forge, Forge::Gitlab);
    assert_eq!(source.host.as_deref(), Some(HOST));
    assert_eq!(source.rev, REV);
    assert!(accepts(
        r#"lib = { type = "gitlab"; host = "gitlab.example.org"; owner = "tools"; repo = "helpers"; };"#,
        &plain
    ));
    for (original, queries) in [
        (
            json!({"ref":"main"}),
            vec![
                "/main?host=gitlab.example.org".to_owned(),
                "?host=gitlab.example.org&ref=main".into(),
                "?ref=main&host=gitlab.example.org".into(),
            ],
        ),
        (
            json!({"rev":REV}),
            vec![
                format!("/{REV}?host=gitlab.example.org"),
                format!("?host=gitlab.example.org&rev={REV}"),
            ],
        ),
        (
            json!({"dir":"sub"}),
            vec![
                "?host=gitlab.example.org&dir=sub".into(),
                "?dir=sub&host=gitlab.example.org".into(),
            ],
        ),
    ] {
        let lock = hosted(original);
        for query in queries {
            assert!(accepts(&url(&query), &lock), "{query}");
        }
        assert!(!accepts(&url("?host=gitlab.example.org"), &lock));
    }
}

#[test]
fn empty_path_components_do_not_hide_the_host() {
    let plain = hosted(json!({}));
    let named = hosted(json!({"ref": "main"}));
    let declared = |locator: &str| format!(r#"lib.url = "gitlab:{locator}";"#);
    for path in ["/tools/helpers", "tools//helpers/", "///tools/helpers"] {
        let path = format!("{path}?host={HOST}");
        assert!(accepts(&declared(&path), &plain), "{path}");
        assert!(!accepts(&declared(&path), &named), "{path}");
    }
    let named_path = format!("/tools/helpers//main?host={HOST}");
    assert!(accepts(&declared(&named_path), &named));
    for wrong in [
        "/tools/helpers".to_owned(),
        "/tools/helpers?host=other.example.org".into(),
        format!("//{HOST}/tools/helpers"),
        format!("//tools/helpers?host={HOST}"),
        format!("/tools/other?host={HOST}"),
    ] {
        assert!(!accepts(&declared(&wrong), &plain), "{wrong}");
    }
}

#[test]
fn another_or_omitted_host_does_not_match_the_lock() {
    let plain = hosted(json!({}));
    for query in [
        "",
        "?host=",
        "?host=gitlab.com",
        "?host=other.example.org",
        "?host=GitLab.example.org",
        "?host=gitlab.example.org&ref=main",
        "?host=gitlab.example.org&dir=sub",
        "/main?host=gitlab.example.org",
        "/main/x?host=gitlab.example.org",
        // Nix accepts these two spellings. They stay unsupported.
        "?host=gitlab%2Eexample.org",
        "?host=gitlab.example.org&host=gitlab.example.org",
        "?host=other.example.org&host=gitlab.example.org",
        "?host=gitlab.example.org&token=x",
        "?host=gitlab.example.org&",
        "?host=gitlab.example.org#x",
    ] {
        assert_eq!(
            reconcile(&flake(&url(query)), &plain.to_string()),
            Err(Error::DeclarationMismatch("lib".into())),
            "{query}"
        );
    }
    for inputs in [
        r#"lib = { type = "gitlab"; owner = "tools"; repo = "helpers"; };"#,
        r#"lib = { type = "gitlab"; host = "other.example.org"; owner = "tools"; repo = "helpers"; };"#,
        r#"lib.url = "gitlab:other/helpers?host=gitlab.example.org";"#,
        r#"lib.url = "gitlab:tools/other?host=gitlab.example.org";"#,
        r#"lib.url = "gitlab:tools?host=gitlab.example.org";"#,
        r#"lib.url = "github:tools/helpers?host=gitlab.example.org";"#,
        r#"lib = { url = "gitlab:tools/helpers?host=gitlab.example.org"; host = "gitlab.example.org"; };"#,
    ] {
        assert!(!accepts(inputs, &plain), "{inputs}");
    }

    // An explicit default host is a different declaration from none.
    let mut default = plain.clone();
    for section in ["original", "locked"] {
        default["nodes"]["helpers_2"][section]["host"] = json!("gitlab.com");
    }
    assert!(accepts(&url("?host=gitlab.com"), &default));
    assert!(!accepts(&url(""), &default));
    let mut omitted = plain.clone();
    for section in ["original", "locked"] {
        let attrs = &mut omitted["nodes"]["helpers_2"][section];
        attrs.as_object_mut().unwrap().remove("host");
    }
    assert!(accepts(&url(""), &omitted));
    assert!(!accepts(&url("?host=gitlab.com"), &omitted));
}

#[test]
fn the_locked_host_must_be_valid_and_equal_the_original() {
    // Nix fetches from the locked host and does not compare it with the
    // original. Refuse a lock whose two sections disagree.
    let declared = url("?host=gitlab.example.org");
    for section in ["original", "locked"] {
        let mut lock = hosted(json!({}));
        lock["nodes"]["helpers_2"][section]["host"] = json!("other.example.org");
        assert!(!accepts(&declared, &lock), "{section}");
        let attrs = lock["nodes"]["helpers_2"][section].as_object_mut().unwrap();
        attrs.remove("host");
        assert!(!accepts(&declared, &lock), "{section}");
    }
    for host in [
        json!(""),
        json!("user@example.org"),
        json!("example.org/path"),
        json!("example.org:8443"),
        json!("example.org?x"),
        json!("../x"),
        json!("Example.org"),
        json!(1),
    ] {
        let mut lock = hosted(json!({}));
        for section in ["original", "locked"] {
            lock["nodes"]["helpers_2"][section]["host"] = host.clone();
        }
        assert_eq!(
            resolve(&lock.to_string()),
            Err(Error::InvalidSource("helpers_2".into())),
            "{host}"
        );
    }
    // Other forges stay on their default host.
    for forge in ["github", "sourcehut"] {
        let mut lock = hosted(json!({}));
        for section in ["original", "locked"] {
            let attrs = &mut lock["nodes"]["helpers_2"][section];
            attrs["type"] = json!(forge);
            attrs["owner"] = json!(if forge == "github" { "tools" } else { "~tools" });
        }
        assert_eq!(
            resolve(&lock.to_string()),
            Err(Error::UnsupportedSource("helpers_2".into()))
        );
    }
    let mut lock = hosted(json!({}));
    lock["nodes"]["helpers_2"]["locked"]["narHash"] = json!("sha256-bad");
    assert!(!accepts(&declared, &lock));
}
