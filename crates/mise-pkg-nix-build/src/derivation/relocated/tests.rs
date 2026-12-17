use super::*;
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
