use super::*;
use crate::derivation::store::placeholder;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const GRAPH: &[u8] = include_bytes!("../../../tests/fixtures/graph.json");
const ROOT: &str = "44444444444444444444444444444444-root.drv";
const LEFT: &str = "22222222222222222222222222222222-left.drv";
const RIGHT: &str = "33333333333333333333333333333333-right.drv";
const SEED: &str = "11111111111111111111111111111111-seed.drv";

fn tool(store: &Path, bytes: &[u8]) -> StagedInput {
    let path = store.join("tool");
    fs::create_dir_all(path.join("bin")).unwrap();
    fs::write(path.join("bin/sh"), bytes).unwrap();
    fs::set_permissions(path.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
    StagedInput {
        input: Input::Output {
            drv: "ffffffffffffffffffffffffffffffff-tool.drv".into(),
            output: "out".into(),
        },
        store_name: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool".into(),
        path,
        closure: Default::default(),
        receipt_sha256: Sha256::digest(bytes).into(),
    }
}

fn document() -> Value {
    serde_json::from_str(
        &std::str::from_utf8(GRAPH)
            .unwrap()
            .replace("x86_64-linux", &crate::derivation::host_system()),
    )
    .unwrap()
}

#[test]
fn plans_only_a_complete_acyclic_graph_before_running_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let staged = [tool(&store, b"not executed")];
    let plan = |doc: &Value, root: &str, leaves: &[StagedInput]| {
        RelocatedBuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), root, &store, leaves)
    };
    let doc = document();
    assert_eq!(
        plan(&doc, ROOT, &staged)
            .unwrap()
            .order()
            .collect::<Vec<_>>(),
        [SEED, LEFT, RIGHT, ROOT]
    );
    assert!(plan(&doc, LEFT, &staged).is_err());
    assert!(plan(&doc, "missing", &staged).is_err());
    assert!(plan(&doc, ROOT, &[]).is_err());
    let mut cycle = doc.clone();
    cycle["derivations"][SEED]["inputs"]["drvs"][ROOT] =
        json!({"outputs":["out"],"dynamicOutputs":{}});
    assert!(matches!(plan(&cycle,ROOT,&staged),Err(BuildError::Invalid(s)) if s.contains("cycle")));
    let mut bad = doc.clone();
    bad["derivations"][ROOT]["inputs"]["drvs"][LEFT]["outputs"] = json!(["dev"]);
    assert!(plan(&bad, ROOT, &staged).is_err());
    let mut undeclared = doc.clone();
    undeclared["derivations"][ROOT]["args"][2] =
        json!("/nix/store/55555555555555555555555555555555-seed");
    assert!(plan(&undeclared, ROOT, &staged).is_err());
    let mut shadow = staged[0].clone();
    shadow.input = Input::Output {
        drv: SEED.into(),
        output: "out".into(),
    };
    assert!(plan(&doc, ROOT, &[staged[0].clone(), shadow]).is_err());
    let mut missing = staged[0].clone();
    missing.closure.insert(store.join("missing"));
    assert!(plan(&doc, ROOT, &[missing]).is_err());
    assert_eq!(store.read_dir().unwrap().count(), 1);
}

/// macOS runs a signed copy of the host's `dash` under `sandbox-exec`. Linux
/// needs a static shell, which the host rarely provides.
fn trusted_shell() -> Vec<u8> {
    #[cfg(target_os = "macos")]
    return crate::sandbox::test_shell();
    #[cfg(not(target_os = "macos"))]
    fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap()
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"
)]
fn isolated_diamond_builds_once_and_rechecks_reused_outputs() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let staged = [tool(&store, &trusted_shell())];
    let plan = |doc: &Value| {
        RelocatedBuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), ROOT, &store, &staged)
            .unwrap()
    };
    let mut cache = RelocatedBuildCache::default();
    let graph = plan(&document());
    let mut broken = document();
    broken["derivations"][LEFT]["args"][2] = json!("exit 7");
    assert!(matches!(
        plan(&broken).execute_trusted(&mut cache),
        Err(BuildError::Failed(status)) if status.code() == Some(7)
    ));
    // Only the staged shell and the successfully built seed remain.
    assert_eq!(store.read_dir().unwrap().count(), 2);
    let output = graph.execute_trusted(&mut cache).unwrap();
    assert_eq!(fs::read_to_string(&output.path).unwrap(), "42\n");
    assert_eq!(store.read_dir().unwrap().count(), 5);
    assert_eq!(graph.execute_trusted(&mut cache).unwrap().path, output.path);
    assert!(matches!(
        graph.execute_trusted(&mut RelocatedBuildCache::default()),
        Err(BuildError::Occupied(_))
    ));
    let mut changed = document();
    changed["derivations"][LEFT]["args"][2] = json!("printf '22\\n' > \"$out\"");
    let next = plan(&changed).execute_trusted(&mut cache).unwrap();
    assert_eq!(fs::read_to_string(&next.path).unwrap(), "43\n");
    assert_ne!(output.recipe_id, next.recipe_id);
    assert_eq!(store.read_dir().unwrap().count(), 7);
    fs::write(&output.path, "tampered").unwrap();
    assert!(matches!(
        graph.execute_trusted(&mut cache),
        Err(BuildError::Output(_))
    ));
}

/// The seed alone, writing to `builtins.placeholder "out"` from its arguments
/// and environment.
fn placeholder_document() -> Value {
    let placeholder = placeholder("out");
    let mut doc = document();
    let derivations = doc["derivations"].as_object_mut().unwrap();
    derivations.retain(|name, _| name == SEED);
    let seed = &mut derivations[SEED];
    seed["args"] = json!([
        "-eu",
        "-c",
        "test \"$0\" = \"$out\"\ntest \"$prefix\" = \"$out/bin\"\nprintf '%s\\n' \"$0\" > \"$0\"",
        placeholder,
    ]);
    seed["env"]["prefix"] = json!(format!("{placeholder}/bin"));
    doc
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"
)]
fn isolated_builder_sees_the_private_output_for_its_placeholder() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let staged = [tool(&store, &trusted_shell())];
    let doc = serde_json::to_vec(&placeholder_document()).unwrap();
    let graph = RelocatedBuildGraph::from_json(&doc, SEED, &store, &staged).unwrap();
    let output = graph
        .execute_trusted(&mut RelocatedBuildCache::default())
        .unwrap();
    assert_eq!(
        fs::read_to_string(&output.path).unwrap(),
        format!("{}\n", output.path.display())
    );
}

#[test]
fn placeholders_resolve_before_relocation_but_keep_the_recipe_as_written() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let staged = [tool(&store, b"not executed")];
    let plan = |doc: &Value| {
        let json = serde_json::to_vec(doc).unwrap();
        RelocatedBuildGraph::from_json(&json, SEED, &store, &staged)
    };
    let doc = placeholder_document();
    let mut seen = None;
    plan(&doc)
        .unwrap()
        .run(&mut RelocatedBuildCache::default(), |plan: BuildPlan| {
            let out = plan.output_path();
            let out = out.to_str().unwrap();
            assert_eq!(plan.args[3], out);
            assert_eq!(plan.env["prefix"], format!("{out}/bin"));
            seen = Some(plan.id.clone());
            Err(BuildError::Invalid("not executed".into()))
        })
        .unwrap_err();
    // Writing the output path directly gives the same builder view but a
    // different recipe.
    let mut literal = doc.clone();
    literal["derivations"][SEED]["args"][3] =
        json!("/nix/store/55555555555555555555555555555555-seed");
    plan(&literal)
        .unwrap()
        .run(&mut RelocatedBuildCache::default(), |plan: BuildPlan| {
            assert_ne!(Some(&plan.id), seen.as_ref());
            Err(BuildError::Invalid("not executed".into()))
        })
        .unwrap_err();
    // A placeholder joined to a longer name is not the output.
    let mut joined = doc;
    joined["derivations"][SEED]["args"][3] = json!(format!("{}x", placeholder("out")));
    assert!(plan(&joined).is_err());
}

#[test]
fn placeholders_resolve_in_variable_names_too() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let staged = [tool(&store, b"not executed")];
    let mut doc = placeholder_document();
    let name = format!("at{}", placeholder("out"));
    doc["derivations"][SEED]["env"][&name] = json!("x");
    // Names of different objects stay different names.
    doc["derivations"][SEED]["env"]["at/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool"] =
        json!("tool");
    let plan = |doc: &Value| {
        let json = serde_json::to_vec(doc).unwrap();
        RelocatedBuildGraph::from_json(&json, SEED, &store, &staged)
    };
    plan(&doc)
        .unwrap()
        .run(&mut RelocatedBuildCache::default(), |plan: BuildPlan| {
            let out = plan.output_path();
            assert_eq!(plan.env[&format!("at{}", out.display())], "x");
            assert!(!plan.env.contains_key(&name));
            Err(BuildError::Invalid("not executed".into()))
        })
        .unwrap_err();
    // Another variable already has that name, so neither may win.
    doc["derivations"][SEED]["env"]["at/nix/store/55555555555555555555555555555555-seed"] =
        json!("y");
    assert!(matches!(plan(&doc), Err(BuildError::Unsupported(_))));
}

// CI can exercise scheduling, receipts and tree audits without user namespaces.
// On Linux, only the opt-in sandbox test above launches a builder.
#[test]
fn reuse_requires_verified_dependencies_and_propagates_receipt_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let mut leaf = tool(&store, b"not executed");
    let doc = serde_json::to_vec(&document()).unwrap();
    let plan = |leaf| RelocatedBuildGraph::from_json(&doc, ROOT, &store, &[leaf]).unwrap();
    let mut cache = RelocatedBuildCache::default();
    let mut calls = Vec::new();
    let mut execute = |plan: BuildPlan| {
        assert!(plan.isolated);
        let name = plan.env["name"].as_str();
        // Each sibling sees the tool and seed. The root gets both siblings,
        // the transitive seed and the tool.
        assert_eq!(
            plan.inputs.len(),
            match name {
                "seed" => 1,
                "left" | "right" => 2,
                "root" => 4,
                _ => unreachable!(),
            }
        );
        let path = plan.output_path();
        calls.push((name.to_owned(), path.clone()));
        fs::create_dir(&plan.directory)?;
        fs::write(&path, name)?;
        Ok(BuiltOutput {
            recipe_id: plan.id,
            tree_sha256: output::digest(&path, &plan.inputs)?,
            path,
        })
    };
    let graph = plan(leaf.clone());
    let first = graph.run(&mut cache, &mut execute).unwrap();
    let second = graph.run(&mut cache, |_| panic!("cache miss")).unwrap();
    assert_eq!(first.recipe_id, second.recipe_id);
    leaf.receipt_sha256[0] ^= 1;
    let changed = plan(leaf).run(&mut cache, execute).unwrap();
    assert_ne!(changed.recipe_id, first.recipe_id);
    assert_eq!(calls.len(), 8);
    assert_eq!(calls[0].0, "seed");
    fs::write(&calls[0].1, "tampered").unwrap();
    assert!(matches!(
        graph.run(&mut cache, |_| panic!("cache miss")),
        Err(BuildError::Output(path)) if path == calls[0].1
    ));
}

/// `left` and its input `seed`, with these extra variables in `left`.
fn left_graph(store: &Path, names: &[String]) -> Result<RelocatedBuildGraph, BuildError> {
    let mut doc = document();
    let drvs = doc["derivations"].as_object_mut().unwrap();
    drvs.retain(|name, _| name == SEED || name == LEFT);
    for name in names {
        drvs[LEFT]["env"][name] = json!("x");
    }
    let json = serde_json::to_vec(&doc).unwrap();
    RelocatedBuildGraph::from_json(&json, LEFT, store, &[tool(store, b"not executed")])
}

/// The environment of `left` as its build prepares it. Only `seed` gets an
/// output, and no builder runs.
fn left_env(graph: &RelocatedBuildGraph) -> Result<BTreeMap<String, String>, BuildError> {
    let mut env = None;
    let result = graph.run(&mut RelocatedBuildCache::default(), |plan: BuildPlan| {
        let path = plan.output_path();
        if plan.env["name"] == "left" {
            env = Some(plan.env);
            return Err(BuildError::Invalid("not executed".into()));
        }
        fs::create_dir_all(&plan.directory)?;
        fs::write(&path, "seed")?;
        Ok(BuiltOutput {
            recipe_id: plan.id,
            tree_sha256: output::digest(&path, &plan.inputs)?,
            path,
        })
    });
    env.ok_or_else(|| result.unwrap_err())
}

#[test]
fn a_variable_may_be_named_like_the_base_name_of_an_object() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    for (object, reference) in [
        ("66666666666666666666666666666666-left", placeholder("out")),
        // A built and a staged input.
        (
            "55555555555555555555555555555555-seed",
            "/nix/store/55555555555555555555555555555555-seed".into(),
        ),
        (
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool".into(),
        ),
    ] {
        let named = format!("at{object}");
        let graph = left_graph(&store, &[format!("at{reference}"), named.clone()])
            .unwrap_or_else(|e| panic!("{object}: {e}"));
        let env = left_env(&graph).unwrap();
        assert!(env.contains_key(&named), "{object}");
        let private = format!("at{}/", store.display());
        assert!(
            env.keys().any(|name| name.starts_with(&private)),
            "{object}"
        );
    }
}

#[test]
fn variables_with_the_same_private_path_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let seed = "at/nix/store/55555555555555555555555555555555-seed".to_owned();
    // Nothing has to be built to know where a staged input is.
    let tool = "at/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool".to_owned();
    let literal = format!("at{}/tool", store.display());
    assert!(matches!(
        left_graph(&store, &[tool, literal]),
        Err(BuildError::Unsupported(_))
    ));
    // The path of a built input is known only when its consumer is prepared.
    let env = left_env(&left_graph(&store, std::slice::from_ref(&seed)).unwrap()).unwrap();
    let private = env.keys().find(|name| name.starts_with("at")).unwrap();
    let graph = left_graph(&store, &[seed, private.clone()]).unwrap();
    assert!(matches!(left_env(&graph), Err(BuildError::Unsupported(_))));
}
