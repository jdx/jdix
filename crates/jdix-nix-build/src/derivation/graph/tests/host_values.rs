//! What a builder with network access gets from the host's environment.
use super::*;
use jdix_store::{derivation::FixedHash, identity::FixedOutput};

/// `left`, which needs `seed`, as a fixed output whose own builder runs.
fn graph(builds: &Path, inputs: &StoreInputs) -> BuildGraph {
    let mut doc = document();
    let hash = FixedHash::Flat([0; 32]);
    let path = FixedOutput::from_hash("left", hash).unwrap().path;
    let left = &mut doc["derivations"][LEFT];
    left["env"]["out"] = json!(path);
    left["env"]["impureEnvVars"] = json!("GOPROXY HOME");
    left["outputs"]["out"] = json!({ "hash": hash.sri(), "method": hash.method() });
    doc["derivations"][ROOT]["env"]["LEFT"] = json!(path);
    let run = BTreeSet::from([LEFT.to_owned()]);
    BuildGraph::from_json_roots(
        &serde_json::to_vec(&doc).unwrap(),
        &[ROOT],
        builds,
        inputs,
        &run,
        (&run, &Default::default()),
        &Default::default(),
    )
    .unwrap()
}

#[test]
fn a_refused_value_stops_the_graph_before_any_build() {
    const VALUE: &str = "https://go.example/path-of-the-proxy";
    // Setting a variable is only safe for another process.
    if std::env::var("GOPROXY").as_deref() != Ok(VALUE) {
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env("GOPROXY", VALUE)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    let graph = graph(&builds, &inputs);
    let error = graph
        .execute(&mut BuildCache::default(), None, |plan| {
            panic!("{} started", plan.recipe_id())
        })
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("GOPROXY"), "{error}");
    assert!(!error.contains("path-of-the-proxy"), "{error}");
}

#[test]
fn only_values_that_a_builder_gets_are_checked() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    let check = |graph: &BuildGraph, set: &str| {
        graph.check_host_values(|name| (name == set).then(|| "https://go.example/path".into()))
    };
    let with_builder = graph(&builds, &inputs);
    assert!(check(&with_builder, "GOPROXY").is_err());
    // It gets a proxy without asking, but nothing else.
    assert!(check(&with_builder, "https_proxy").is_err());
    assert!(check(&with_builder, "HOME").is_ok());
    let doc = serde_json::to_vec(&document()).unwrap();
    let without = BuildGraph::from_json(&doc, ROOT, &builds, &inputs).unwrap();
    assert!(check(&without, "GOPROXY").is_ok());
    assert!(check(&without, "https_proxy").is_ok());
}

/// A plan can wait while the settings change.
#[test]
fn private_go_modules_stop_the_graph_before_any_build() {
    // Setting a variable is only safe for another process.
    if std::env::var("GOPRIVATE").as_deref() != Ok("private.example") {
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env("GOPRIVATE", "private.example")
            .env("GOENV", "off")
            .env_remove("GOPROXY")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    // It asks for GOPROXY, so it may have Go.
    let graph = graph(&builds, &inputs);
    let error = graph
        .execute(&mut BuildCache::default(), None, |plan| {
            panic!("{} started", plan.recipe_id())
        })
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains(LEFT) && error.contains("GOPRIVATE says"),
        "{error}"
    );
}
