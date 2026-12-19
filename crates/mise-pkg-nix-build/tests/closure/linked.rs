//! A link copied on its own from a filtered view of a locked input. The
//! evaluator returns the graph without an archive for that source, so only
//! work that must stage the link fails.

use super::{Dirs, FakeCache, Node, encode, token};
use mise_pkg_nix_build::{BuildError, ClosureOptions, ClosurePlan};
use mise_pkg_nix_eval::verified::{FlakeClosure, flake_closure};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;

const FLAKE: &str = r#"{
  inputs.data = { url = "github:example/data"; flake = false; };
  outputs = { self, data }: let
    view = builtins.path { path = data.outPath; name = "view"; filter = p: t: true; };
  in { packages.x86_64-linux.default = derivation {
    name = "linked";
    system = "x86_64-linux";
    builder = "/never";
    src = import "${view}/src.nix";
  }; };
}"#;

/// The evaluated graph and the store path of its standalone link copy.
fn linked_closure() -> (FlakeClosure, String) {
    let mut data = Vec::new();
    token(&mut data, b"nix-archive-1");
    encode(
        &mut data,
        &Node::Dir(vec![
            ("keep", Node::File(b"one".to_vec(), false)),
            ("link", Node::Link("keep")),
            ("src.nix", Node::File(br#""${./link}""#.to_vec(), false)),
        ]),
    );
    let data_hash = nar_hash(&data);
    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "data": "data" } },
            "data": {
                "flake": false,
                "locked": {
                    "type": "github", "owner": "example", "repo": "data",
                    "rev": "0123456789abcdef0123456789abcdef01234567",
                    "narHash": data_hash, "lastModified": 1_700_000_000
                },
                "original": { "type": "github", "owner": "example", "repo": "data" }
            }
        }
    })
    .to_string();
    let root = nar_from_files([
        ("flake.nix", FLAKE.as_bytes(), false),
        ("flake.lock", lock.as_bytes(), false),
    ])
    .unwrap();
    let root_source = LargeSource::verify(&root, &nar_hash(&root)).unwrap();
    let data_source = LargeSource::verify(&data, &data_hash).unwrap();
    let inputs = BTreeMap::from([("data".to_owned(), &data_source)]);
    let closure = flake_closure(&lock, &root_source, &inputs, "x86_64-linux", "default").unwrap();
    let src = closure.derivations[&closure.drv_path].json["env"]["src"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(src.ends_with("-link"), "{src}");
    assert!(closure.sources.contains(&src));
    assert!(!closure.generated_sources.contains_key(&src));
    (closure, src)
}

#[test]
fn a_cached_output_installs_without_the_link() {
    let (closure, src) = linked_closure();
    let drv = &closure.derivations[&closure.drv_path].json;
    let out = format!(
        "/nix/store/{}",
        drv["outputs"]["out"]["path"].as_str().unwrap()
    );
    let mut cache = FakeCache::new();
    cache.add(&out, Node::File(b"built\n".to_vec(), false), &[]);
    let dirs = Dirs::new();
    let report = ClosurePlan::substitute(
        &closure,
        "out",
        &cache.client(),
        &dirs.store,
        &dirs.prefix,
        &dirs.prefix,
        |key| cache.fetch(key),
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.objects.len(), 1);
    assert_eq!(report.objects[0].source.store_path, out);
    assert_eq!(fs::read(&report.objects[0].path).unwrap(), b"built\n");
    assert!(!cache.requested(&src));
}

#[test]
fn a_local_build_that_needs_the_link_fails_before_anything_runs() {
    let (closure, src) = linked_closure();
    // As LocalFlake::plan_sources assembles them: the generated sources,
    // plus any whole snapshot. The link is neither.
    let sources: BTreeMap<_, _> = closure
        .generated_sources
        .iter()
        .map(|(path, nar)| (path.clone(), nar.as_slice()))
        .collect();
    let cache = FakeCache::new();
    let dirs = Dirs::new();
    let error = ClosurePlan::new(
        &closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_sources(&sources),
        |key| cache.fetch(key),
    )
    .err()
    .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(&src) && m.contains("binary cache")),
        "{error}"
    );
    assert!(cache.requested(&src));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}
