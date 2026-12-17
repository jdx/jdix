#[path = "sources/fixture.rs"]
mod fixture;

use fixture::{LINK_PIN, PIN, archive, linked_flake};
use mise_pkg_nix_build::{BuildError, FlakeSources};
use mise_pkg_nix_eval::locked_inputs::reconcile;
use mise_pkg_nix_eval::verified::{FlakeClosure, flake_closure};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn lock() -> Value {
    let mut node = json!({
        "original": {"type":"github", "owner":"team", "repo":"example"},
        "locked": {"type":"github", "owner":"team", "repo":"example",
            "rev":"a".repeat(40), "narHash":PIN}
    });
    let mut data = node.clone();
    data["flake"] = json!(false);
    node["locked"]["dir"] = json!("sub");
    node["original"]["dir"] = json!("sub");
    node["inputs"] = json!({"raw":["data"]});
    json!({"version":7, "root":"app", "nodes":{
        "app":{"inputs":{"dep":"child", "alias":["dep"], "data":"blob"}},
        "child":node, "blob":data
    }})
}

fn inputs(nar: &[u8]) -> BTreeMap<String, &[u8]> {
    BTreeMap::from([("child".into(), nar), ("blob".into(), nar)])
}

fn digest(lock: &str) -> [u8; 32] {
    Sha256::digest(lock).into()
}

/// Evaluate a package as `FetchedSources::closure` does: the root files
/// with the lock as their `flake.lock`, and one archive per lock label.
fn closure(
    lock: &str,
    root: &BTreeMap<String, String>,
    archives: &BTreeMap<String, &[u8]>,
    package: &str,
) -> Result<FlakeClosure, mise_pkg_nix_eval::Error> {
    let mut files: Vec<(&str, &[u8], bool)> = root
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_bytes(), false))
        .collect();
    files.push(("flake.lock", lock.as_bytes(), false));
    let nar = nar_from_files(files).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let hashes: BTreeMap<&String, String> =
        archives.iter().map(|(k, v)| (k, nar_hash(v))).collect();
    let sources: BTreeMap<String, LargeSource<'_>> = archives
        .iter()
        .map(|(k, v)| (k.clone(), LargeSource::verify(v, &hashes[k]).unwrap()))
        .collect();
    let inputs = sources.iter().map(|(k, v)| (k.clone(), v)).collect();
    flake_closure(lock, &root, &inputs, "x86_64-linux", package)
}

/// The package derivation's version 4 JSON.
fn package(closure: &FlakeClosure) -> &Value {
    &closure.derivations[&closure.drv_path].json
}

#[test]
fn resolves_aliases_and_keeps_equal_pins_in_separate_views() {
    let nar = archive();
    let lock = lock().to_string();
    let sources = FlakeSources::verify(&lock, digest(&lock), &inputs(&nar)).unwrap();
    let graph = sources.graph();
    let root = &graph.nodes[&graph.root];
    let child = sources.source(&root.inputs["alias"]).unwrap();
    assert!(std::ptr::eq(
        child,
        sources.source(&root.inputs["dep"]).unwrap()
    ));
    assert_eq!(child.flake_nix(), Some("nested"));
    let helper = child.file("helper.nix").unwrap();
    assert_eq!(helper, b"helper");
    assert!(nar.as_ptr_range().contains(&helper.as_ptr()));
    for path in [
        "",
        "/flake.nix",
        "../data",
        "./flake.nix",
        "unused",
        "a/../flake.nix",
        "..\\data",
    ] {
        assert!(child.file(path).is_err(), "{path}");
    }
    let raw = sources.source(&graph.nodes["child"].inputs["raw"]).unwrap();
    assert_eq!(raw.flake_nix(), None);
    assert_eq!(raw.file("data").unwrap(), b"\x00\xff");
    assert_eq!(raw.file("flake.nix").unwrap(), b"root");
    assert!(raw.file("link.nix").is_err());
    assert!(raw.file("alias/flake.nix").is_err());
    assert!(sources.source("app").is_none());
    assert!(sources.source("alias").is_none());

    // The original lock retains follows declarations for the separate root check.
    let root = r#"{
        inputs.dep.url = "github:team/example?dir=sub";
        inputs.alias.follows = "dep";
        inputs.data = { url = "github:team/example"; flake = false; };
        outputs = args: throw "never evaluated";
    }"#;
    assert_eq!(&reconcile(root, sources.lock()).unwrap(), graph);
}

#[test]
fn requires_the_exact_pinned_lock_and_all_non_root_labels() {
    let nar = archive();
    let lock = lock().to_string();
    let pin = digest(&lock);
    let mut bindings = inputs(&nar);
    assert!(FlakeSources::verify(&format!("{lock} "), pin, &bindings).is_err());
    bindings.remove("child");
    assert!(FlakeSources::verify(&lock, pin, &bindings).is_err());
    for name in ["app", "alias", "dep", "unknown"] {
        bindings.insert(name.into(), &nar);
        assert!(FlakeSources::verify(&lock, pin, &bindings).is_err());
        bindings.remove(name);
    }
    bindings.insert("child".into(), &nar);
    bindings.insert("extra".into(), &nar);
    assert!(FlakeSources::verify(&lock, pin, &bindings).is_err());
}

#[test]
fn verifies_every_archive_including_outside_the_selected_directory() {
    let nar = archive();
    let other = linked_flake(); // different root entry, identical sub/
    let lock = lock().to_string();
    for label in ["child", "blob"] {
        let mut bindings = inputs(&nar);
        bindings.insert(label.into(), &other);
        let result = FlakeSources::verify(&lock, digest(&lock), &bindings);
        assert!(
            matches!(result, Err(BuildError::Invalid(s)) if s.contains(label) && s.contains("SHA-256"))
        );
    }
}

#[test]
fn requires_real_directories_and_regular_flake_entrypoints() {
    let nar = archive();
    for label in ["child", "blob"] {
        for dir in ["alias", "missing", "data", "../sub"] {
            let mut lock = lock();
            lock["nodes"][label]["locked"]["dir"] = json!(dir);
            let lock = lock.to_string();
            assert!(FlakeSources::verify(&lock, digest(&lock), &inputs(&nar)).is_err());
        }
    }
    let linked = linked_flake();
    let mut bindings = inputs(&nar);
    bindings.insert("blob".into(), &linked);
    let mut lock = lock();
    lock["nodes"]["blob"]["locked"]["narHash"] = json!(LINK_PIN);
    let raw = lock.to_string();
    assert!(FlakeSources::verify(&raw, digest(&raw), &bindings).is_ok());
    lock["nodes"]["blob"]["flake"] = json!(true);
    let lock = lock.to_string();
    let result = FlakeSources::verify(&lock, digest(&lock), &bindings);
    assert!(matches!(result, Err(BuildError::Invalid(s)) if s.contains("regular flake.nix")));
}

#[test]
fn validates_only_selected_flake_text_after_verification() {
    for (bytes, hash, reason) in [
        (
            vec![0xff],
            "sha256-uRWVHGsbP2XmXkFpUFzMMaDNelvSqyAEmW3/KR0nB8Q=",
            "UTF-8",
        ),
        (
            vec![b'a'; (1 << 20) + 1],
            "sha256-PmFIvFnXcm5XSd2Cg0uS/eOLH7kr4JDMLkcgU1+E8YA=",
            "1 MiB",
        ),
    ] {
        let nar = fixture::with_flake(&bytes);
        let mut lock = lock();
        for label in ["child", "blob"] {
            lock["nodes"][label]["locked"]["narHash"] = json!(hash);
        }
        // The flake uses sub/ and the source-only node can contain arbitrary bytes.
        let raw = lock.to_string();
        assert!(FlakeSources::verify(&raw, digest(&raw), &inputs(&nar)).is_ok());
        lock["nodes"]["blob"]["flake"] = json!(true);
        let lock = lock.to_string();
        let result = FlakeSources::verify(&lock, digest(&lock), &inputs(&nar));
        assert!(matches!(result, Err(BuildError::Invalid(s)) if s.contains(reason)));
    }
}

#[test]
fn limits_apply_before_hashing_and_across_repeated_bindings() {
    let oversized = " ".repeat(256 * 1024 + 1);
    assert!(
        matches!(FlakeSources::verify(&oversized, [0;32], &BTreeMap::new()), Err(BuildError::Invalid(s)) if s.contains("256 KiB"))
    );
    let nar = vec![0; (32 << 20) + 1];
    let lock = lock().to_string();
    let result = FlakeSources::verify(&lock, digest(&lock), &inputs(&nar));
    assert!(matches!(result, Err(BuildError::Invalid(s)) if s.contains("64 MiB")));
}

#[path = "sources/declarations.rs"]
mod declarations;

#[path = "sources/multisource.rs"]
mod multisource;
