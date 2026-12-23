//! The `parent` of a relative input that comes from a dependency's own lock. It is
//! an input path from the root of the lock that has it, as recorded from Nix 2.36.0
//! with the same flakes.

use super::*;
use jdix_nix_eval::locked_inputs::resolve;
use serde_json::json;

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn relative_node(path: &str, parent: &[&str]) -> Value {
    let pin = json!({ "type": "path", "path": path });
    json!({ "original": pin, "locked": pin, "parent": parent })
}

fn lock(nodes: Value) -> String {
    json!({ "nodes": nodes, "root": "root", "version": 7 }).to_string()
}

const SUB: &str = r#"inputs.sub = { type = "path"; path = "./sub"; };"#;

// `dep` has the relative flake `sub`, which has the relative flake `b`.
fn serve_dep(fake: &mut Fake) {
    let mut sub = relative_node("./sub", &[]);
    sub["inputs"] = json!({ "b": "b" });
    let lock = lock(json!({
        "root": { "inputs": { "sub": "sub" } },
        "sub": sub,
        "b": relative_node("../b", &["sub"]),
    }));
    fake.github(
        "o",
        "dep",
        REV_A,
        &[
            ("flake.nix", flake(SUB).as_bytes()),
            ("flake.lock", lock.as_bytes()),
        ],
    );
}

// The entry at an input path, and the entry that evaluation takes as the flake that
// names its relative path.
fn parent(text: &str, path: &str) -> (Value, String) {
    let nodes = &json(text)["nodes"];
    let mut label = "root";
    for name in path.split('/') {
        label = nodes[label]["inputs"][name].as_str().unwrap();
    }
    let graph = resolve(text).unwrap();
    let place = graph.nodes[label].relative.as_ref().unwrap();
    (nodes[label]["parent"].clone(), place.parent.clone())
}

#[test]
fn a_parent_from_a_dependencys_lock_starts_at_the_root() {
    let mut fake = Fake::default();
    serve_dep(&mut fake);
    let url = format!("github:o/dep/{REV_A}");
    // Both inputs have the same source, but not the same flakes above them.
    let root = flake(&format!(
        r#"inputs.one.url = "{url}"; inputs.two.url = "{url}";"#
    ));
    let new = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    for (path, recorded, label) in [
        ("one/sub", json!(["one"]), "one"),
        ("one/sub/b", json!(["one", "sub"]), "sub"),
        ("two/sub", json!(["two"]), "two"),
        ("two/sub/b", json!(["two", "sub"]), "sub_2"),
    ] {
        assert_eq!(
            parent(new.lock(), path),
            (recorded, label.to_owned()),
            "{path}"
        );
    }
    // A lock that already has them is kept as it is.
    let kept = FlakeLocker::new(&root, Some(new.lock()))
        .resolve(offline)
        .unwrap();
    assert!(!kept.should_write());
}

// The flake with the relative input is itself only in the lock of a dependency. Nix
// 2.36.0 fails to write this lock, but evaluates it.
#[test]
fn a_parent_two_locks_down_starts_at_the_root() {
    let mut fake = Fake::default();
    let e = json!({ "type": "github", "owner": "o", "repo": "e", "rev": REV_C });
    let mut locked = e.clone();
    locked["narHash"] = format!("sha256-{}=", "A".repeat(43)).into();
    let text = lock(json!({
        "root": { "inputs": { "e": "e" } },
        "e": { "original": e, "locked": locked, "inputs": { "sub": "sub" } },
        "sub": relative_node("./sub", &["e"]),
    }));
    let own = flake(&format!(r#"inputs.e.url = "github:o/e/{REV_C}";"#));
    fake.github(
        "o",
        "dep",
        REV_A,
        &[
            ("flake.nix", own.as_bytes()),
            ("flake.lock", text.as_bytes()),
        ],
    );
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let new = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(
        parent(new.lock(), "dep/e/sub"),
        (json!(["dep", "e"]), "e".to_owned())
    );
}

// Earlier releases wrote the path as the dependency has it. An update of the
// dependency repairs such a lock.
#[test]
fn an_update_repairs_a_parent_that_starts_at_the_dependency() {
    let mut fake = Fake::default();
    serve_dep(&mut fake);
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let good = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let mut old = json(good.lock());
    old["nodes"]["sub"]["parent"] = json!([]);
    old["nodes"]["b"]["parent"] = json!(["sub"]);
    let new = FlakeLocker::new(&root, Some(&old.to_string()))
        .update_inputs(["dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert!(new.should_write());
    assert_eq!(new.lock(), good.lock());
}
