//! What a builder with network access gets from the host's environment.
use super::*;
use crate::test_support::{child, is_child};
use jdix_store::{derivation::FixedHash, identity::FixedOutput};

/// The content of [graph]'s fixed output.
const LEFT_OUT: &str = "fetched";

/// `left`, which needs `seed`, as a fixed output whose own builder runs.
fn graph(builds: &Path, inputs: &StoreInputs) -> BuildGraph {
    let mut doc = document();
    let hash = FixedHash::Flat(Sha256::digest(LEFT_OUT).into());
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
    let name = std::thread::current().name().unwrap().to_owned();
    if !is_child(&name) {
        let status = child(&name).env("GOPROXY", VALUE).status().unwrap();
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
        graph.check_host_values(&BTreeSet::new(), |name| {
            (name == set).then(|| "https://go.example/path".into())
        })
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
    let name = std::thread::current().name().unwrap().to_owned();
    if !is_child(&name) {
        let status = child(&name)
            .env("GOPRIVATE", "private.example")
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

/// Settings can change after a builder with network access has run. Only what
/// still has to run counts, but not if the finished output is no longer right.
#[test]
fn a_finished_builder_does_not_stop_the_graph() {
    // Setting a variable is only safe for another process.
    let name = std::thread::current().name().unwrap().to_owned();
    if !is_child(&name) {
        for (key, value) in [
            ("GOPRIVATE", "private.example"),
            ("all_proxy", "http://localhost:3128"),
            ("https_proxy", "http://me:secret@proxy.example"),
        ] {
            let status = child(&name).env(key, value).status();
            assert!(status.unwrap().success(), "{key}");
        }
        return;
    }
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    let graph = graph(&builds, &inputs);
    let left = std::sync::Mutex::new(PathBuf::new());
    let build = |plan: StorePlan| {
        let path = plan.output_paths()["out"].clone();
        let text = match plan.env["name"].as_str() {
            "left" => {
                *left.lock().unwrap() = path.clone();
                LEFT_OUT
            }
            name => name,
        };
        fs::create_dir(&plan.directory)?;
        fs::write(&path, text)?;
        crate::output::canonicalize(&path)?;
        plan.audit()
    };
    let fresh = |cache: &mut BuildCache, root: bool| {
        // This walk checks no settings, as if they had been set since.
        let result = graph.run(cache, None, |plan| match plan.env["name"].as_str() {
            "root" if !root => Err(Invalid("not yet".into())),
            _ => build(plan),
        });
        assert_eq!(result.is_ok(), root);
    };
    let mut cache = BuildCache::default();
    let refused = |cache: &mut BuildCache| {
        let error = graph.execute(cache, None, |plan| panic!("{} started", plan.env["name"]));
        assert!(matches!(error, Err(Unsupported(_))));
    };
    refused(&mut cache);
    fresh(&mut cache, false);
    assert_eq!(
        graph.finished(&mut cache),
        BTreeSet::from([SEED, LEFT, RIGHT])
    );
    graph
        .execute(&mut cache, None, |plan| {
            assert_eq!(plan.env["name"], "root");
            build(plan)
        })
        .unwrap();
    let path = left.lock().unwrap().clone();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&path, "tampered").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    // What depends on it no longer counts either.
    assert_eq!(graph.finished(&mut cache), BTreeSet::from([SEED, RIGHT]));
    refused(&mut cache);
}

/// Only a fixed output is held to a hash whatever its builder reads.
#[test]
fn an_ordinary_builder_gets_nothing_of_the_host() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    let plan = |listed: Option<&str>| {
        let mut doc = document();
        if let Some(listed) = listed {
            doc["derivations"][SEED]["env"]["impureEnvVars"] = json!(listed);
        }
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&doc, ROOT, &builds, &inputs).unwrap();
        let mut seed = None;
        let result = graph.run(&mut BuildCache::default(), None, |plan| {
            seed = Some(plan);
            Err(Invalid("not built".into()))
        });
        assert!(result.is_err());
        seed.unwrap()
    };
    let without = plan(None);
    let with = plan(Some("PATH GOPROXY https_proxy"));
    assert!(with.pin.is_none() && with.host_variables.is_empty() && with.go.is_none());
    let mut env = with.env.clone();
    assert_eq!(
        env.remove("impureEnvVars").as_deref(),
        Some("PATH GOPROXY https_proxy")
    );
    assert_eq!(env, without.env);
    // It is part of the recipe like any attribute, and the same each time.
    assert_ne!(with.id, without.id);
    assert_eq!(with.id, plan(Some("PATH GOPROXY https_proxy")).id);
}
