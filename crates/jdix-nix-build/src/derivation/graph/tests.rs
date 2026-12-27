use super::*;
use crate::LocalObject;
use crate::derivation::store::{Built, Context, nix32, placeholder};
use crate::test_support::{TempDir, temp_dir};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

impl BuildGraph {
    /// Run the graph one node at a time with a simulated builder, and
    /// return the root's outputs.
    fn run(
        &self,
        cache: &mut BuildCache,
        fetcher: Option<&mut Fetcher<'_>>,
        execute: impl FnMut(StorePlan) -> Result<Built, BuildError>,
    ) -> Result<StoreOutputs, BuildError> {
        self.run_each("test", cache, fetcher, true, execute)
            .map(root)
    }
}

const GRAPH: &[u8] = include_bytes!("../../../tests/fixtures/graph.json");
const ROOT: &str = "44444444444444444444444444444444-root.drv";
const LEFT: &str = "22222222222222222222222222222222-left.drv";
const RIGHT: &str = "33333333333333333333333333333333-right.drv";
const SEED: &str = "11111111111111111111111111111111-seed.drv";
const TOOL: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";

/// A private store with the unrelocated tool, and an empty build directory.
fn fixture(dir: &Path, bytes: &[u8]) -> (PathBuf, StoreInputs) {
    let path = dir.join("objects/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool");
    fs::create_dir_all(path.join("bin")).unwrap();
    fs::write(path.join("bin/sh"), bytes).unwrap();
    fs::set_permissions(path.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let builds = dir.join("builds");
    fs::create_dir(&builds).unwrap();
    let tool = LocalObject {
        store_path: TOOL.into(),
        nar_hash: nix32(&Sha256::digest(bytes).into()),
        path,
        references: Default::default(),
    };
    let inputs = StoreInputs {
        objects: vec![tool],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: "ffffffffffffffffffffffffffffffff-tool.drv".into(),
                output: "out".into(),
            },
            TOOL.into(),
        )]),
        sandbox_paths: Default::default(),
        cores: None,
    };
    (builds, inputs)
}

fn document() -> Value {
    serde_json::from_str(
        &std::str::from_utf8(GRAPH)
            .unwrap()
            .replace("x86_64-linux", &format!("{}-linux", std::env::consts::ARCH)),
    )
    .unwrap()
}

#[test]
fn replay_checks_every_recipe_and_output_in_dependency_order() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"never executed");
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document()).unwrap(),
        ROOT,
        &builds,
        &inputs,
    )
    .unwrap();
    let mut records = Vec::new();
    let mut names = graph.order();
    let mut paths = Vec::new();
    let result = graph
        .run(&mut BuildCache::default(), None, |plan| {
            fs::create_dir(&plan.directory)?;
            let path = plan.output_paths()["out"].clone();
            fs::write(&path, b"local")?;
            crate::output::canonicalize(&path)?;
            paths.push(path);
            let built = plan.audit()?;
            let output = &built.outputs["out"];
            records.push(crate::LocalBuild {
                drv: format!("{STORE}{}", names.next().unwrap()),
                output: "out".into(),
                store_path: output.object.store_path.clone(),
                recipe_id: output.recipe_id.clone(),
                nar_hash: output.object.nar_hash.clone(),
            });
            Ok(built)
        })
        .unwrap();
    assert_eq!(
        graph.replay(&records, &[]).unwrap().0["out"].object,
        result["out"].object
    );
    assert!(graph.replay(&records[1..], &[]).is_err());
    records.swap(1, 2);
    assert!(graph.replay(&records, &[]).is_err());
    records.swap(1, 2);
    for field in ["recipe", "output", "path", "hash"] {
        let mut bad = records.clone();
        match field {
            "recipe" => bad[1].recipe_id.clear(),
            "output" => bad[1].output = "dev".into(),
            "path" => bad[1].store_path.clear(),
            _ => bad[1].nar_hash.clear(),
        }
        assert!(graph.replay(&bad, &[]).is_err());
    }
    fs::set_permissions(&paths[0], fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&paths[0], b"other").unwrap();
    fs::set_permissions(&paths[0], fs::Permissions::from_mode(0o444)).unwrap();
    assert!(
        matches!(graph.replay(&records, &[]), Err(BuildError::Output(path)) if path == paths[0])
    );
    fs::remove_file(&paths[0]).unwrap();
    assert!(graph.replay(&records, &[]).is_err());
}

fn plan_seed(
    root: &Path,
    pool: &Pool,
    inputs: &StoreInputs,
    edit: impl FnOnce(&mut Value),
) -> Result<StorePlan, BuildError> {
    let mut doc = document();
    let drv = &mut doc["derivations"][SEED];
    edit(drv);
    let drv: Derivation = serde_json::from_value(drv.take()).unwrap();
    drv.validate_store_build(SEED)?;
    let context = Context {
        builds: root,
        pool,
        sandbox_paths: &inputs.sandbox_paths,
        sandboxed: true,
        cores: None,
    };
    StorePlan::prepare(&drv, b"fixture", &context, &inputs.bindings)
}

#[test]
fn reference_graphs_are_files_in_the_build_directory() {
    let tmp = temp_dir();
    let (builds, mut inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    // Only the sandbox uses this object.
    let shell = "/nix/store/cccccccccccccccccccccccccccccccc-shell";
    inputs.objects.push(LocalObject {
        store_path: shell.into(),
        ..inputs.objects[0].clone()
    });
    inputs.sandbox_paths = BTreeMap::from([("/bin/sh".into(), format!("{shell}/bin/sh"))]);
    let pool = Pool::new(&inputs.objects).unwrap();
    let plan = |value: &str, pass_as_file: &str| {
        plan_seed(&builds, &pool, &inputs, |drv| {
            drv["env"]["exportReferencesGraph"] = json!(value);
            drv["env"]["passAsFile"] = json!(pass_as_file);
        })
    };
    let value = format!("graph {TOOL}/bin env-vars {TOOL}");
    let graph = format!("{TOOL}\n\n0\n");
    let expected = [
        ("env-vars".to_owned(), graph.clone()),
        ("graph".to_owned(), graph),
    ];
    let planned = plan(&value, "").unwrap();
    assert_eq!(planned.env["exportReferencesGraph"], value);
    assert_eq!(planned.build_files, expected);
    // The variable can itself become a file. The graphs stay.
    let planned = plan(&value, "exportReferencesGraph").unwrap();
    assert!(!planned.env.contains_key("exportReferencesGraph"));
    assert_eq!(planned.build_files[..2], expected);
    assert!(planned.build_files[2].0.starts_with(".attr-"));
    assert_eq!(planned.build_files[2].1, value);
    assert!(plan(" ", "").unwrap().build_files.is_empty());

    for (value, reason) in [
        (format!("graph {shell}"), "not in the input closure"),
        (format!("graph {TOOL}-other"), "not in the input closure"),
        (format!(".attrs.json {TOOL}"), "file name"),
        (format!("graph {TOOL} graph"), "odd number"),
    ] {
        let error = plan(&value, "").unwrap_err().to_string();
        assert!(error.contains(reason), "{value}: {error}");
    }
}

#[test]
fn structured_reference_graphs_are_rendered_before_the_build() {
    let tmp = temp_dir();
    let (builds, mut inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let tool = &mut inputs.objects[0];
    let digest = crate::output::nar_digest::<Sha256>(&tool.path).unwrap();
    tool.nar_hash = nix32(&digest.into());
    let (nar_hash, path) = (tool.nar_hash.clone(), tool.path.clone());
    let size = crate::output::nar_size(&path).unwrap();
    let mut pool = Pool::new(&inputs.objects).unwrap();
    let plan = |pool: &Pool, graphs: Value| {
        plan_seed(&builds, pool, &inputs, |drv| {
            let mut attrs = drv["env"].take();
            attrs.as_object_mut().unwrap().remove("out");
            attrs["outputs"] = json!(["out"]);
            attrs["prefix"] = json!(placeholder("out"));
            attrs["exportReferencesGraph"] = graphs;
            drv["structuredAttrs"] = attrs;
            drv["env"] = json!({"out": "/nix/store/55555555555555555555555555555555-seed"});
        })
    };
    let entry = json!({
        "closureSize": size,
        "narHash": nar_hash,
        "narSize": size,
        "path": TOOL,
        "references": [],
        "valid": true,
    });

    // Nothing says whether the tool is content-addressed.
    let graphs = json!({"graph": [TOOL, [TOOL]], "name": TOOL, "outputs": [], ".attrs.json": []});
    let mut undecided = plan(&pool, graphs.clone()).unwrap();
    let error = undecided.render_graphs().unwrap_err().to_string();
    assert!(error.contains("content-addressed"), "{error}");

    pool.add_input_addressed([TOOL[STORE.len()..].to_owned()]);
    let mut planned = plan(&pool, graphs.clone()).unwrap();
    // Planning reads no object, so a reused build does not either.
    assert!(planned.build_files.is_empty());
    planned.render_graphs().unwrap();
    let files: BTreeMap<_, _> = planned.build_files.iter().cloned().collect();
    // A graph called like a file of the build directory is only a key.
    assert_eq!(
        files.keys().collect::<Vec<_>>(),
        [".attrs.json", ".attrs.sh"]
    );
    let json: Value = serde_json::from_str(&files[".attrs.json"]).unwrap();
    assert_eq!(json["graph"], json!([entry]));
    assert_eq!(json["name"], json!([entry]));
    assert_eq!(json["outputs"], json!([]));
    assert_eq!(json[".attrs.json"], json!([]));
    assert_eq!(json["exportReferencesGraph"], graphs);
    assert_eq!(
        json["prefix"],
        "/nix/store/55555555555555555555555555555555-seed"
    );
    let sh = &files[".attrs.sh"];
    assert!(sh.contains("declare -a outputs=()\n"), "{sh}");
    assert!(!sh.contains("graph=") && !sh.contains("name="), "{sh}");

    // The object changed after planning.
    let mut planned = plan(&pool, graphs).unwrap();
    fs::write(path.join("bin/sh"), "NOT executed").unwrap();
    let error = planned.render_graphs().unwrap_err().to_string();
    assert!(error.contains("does not have its NAR hash"), "{error}");
    assert!(planned.build_files.is_empty());

    for (graphs, reason) in [
        (
            json!({"graph": format!("{TOOL}-other")}),
            "not in the input closure",
        ),
        (json!({"graph": null}), "not a path"),
    ] {
        let error = plan(&pool, graphs).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn text_right_after_a_bound_store_path_is_not_part_of_its_name() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let context = Context {
        builds: &builds,
        pool: &Pool::new(&inputs.objects).unwrap(),
        sandbox_paths: &inputs.sandbox_paths,
        sandboxed: true,
        cores: None,
    };
    let prepare = |message: String| {
        let mut doc = document();
        let drv = &mut doc["derivations"][SEED];
        drv["env"]["message"] = json!(message);
        let drv: Derivation = serde_json::from_value(drv.take()).unwrap();
        StorePlan::prepare(&drv, b"fixture", &context, &inputs.bindings)
    };
    // nixpkgs' Haskell builder runs `echo "Build with ${ghc}."`. Nix finds
    // references by hash, and a hash names one object.
    for message in [
        format!("Build with {TOOL}."),
        format!("{TOOL}.d/{TOOL}-extra and {TOOL}_x"),
    ] {
        let plan = prepare(message.clone()).unwrap_or_else(|e| panic!("{message}: {e}"));
        assert_eq!(plan.env["message"], message);
    }
    // A different hash, or a name that only shares a prefix with no
    // bound object, is text that reaches the builder unchanged.
    for message in [
        "Build with /nix/store/99999999999999999999999999999999-tool.".to_owned(),
        format!("{}x.", &TOOL[..TOOL.len() - 2]),
    ] {
        let plan = prepare(message.clone()).unwrap_or_else(|e| panic!("{message}: {e}"));
        assert_eq!(plan.env["message"], message);
    }
}

#[test]
fn an_unsandboxed_build_has_its_own_recipe_and_directory() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let pool = Pool::new(&inputs.objects).unwrap();
    let mut doc = document();
    let drv: Derivation = serde_json::from_value(doc["derivations"][SEED].take()).unwrap();
    let prepare = |sandboxed| {
        let context = Context {
            builds: &builds,
            pool: &pool,
            sandbox_paths: &inputs.sandbox_paths,
            sandboxed,
            cores: None,
        };
        StorePlan::prepare(&drv, b"fixture", &context, &inputs.bindings).unwrap()
    };
    let (sandboxed, unsandboxed) = (prepare(true), prepare(false));
    // Neither a receipt nor a BuildCache entry of one passes for the other.
    assert_ne!(sandboxed.recipe_id(), unsandboxed.recipe_id());
    assert_ne!(sandboxed.directory, unsandboxed.directory);
    assert_eq!(sandboxed.recipe_id(), prepare(true).recipe_id());
}

#[test]
fn build_cores_sets_env_without_changing_identity() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let pool = Pool::new(&inputs.objects).unwrap();
    let mut doc = document();
    let drv: Derivation = serde_json::from_value(doc["derivations"][SEED].take()).unwrap();
    let prepare = |cores| {
        let context = Context {
            builds: &builds,
            pool: &pool,
            sandbox_paths: &inputs.sandbox_paths,
            sandboxed: true,
            cores,
        };
        StorePlan::prepare(&drv, b"fixture", &context, &inputs.bindings).unwrap()
    };
    let default = prepare(None);
    let four = prepare(Some(4));
    let all = prepare(Some(0));
    let expected_all = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .to_string();
    assert_eq!(default.env["NIX_BUILD_CORES"], "1");
    assert_eq!(four.env["NIX_BUILD_CORES"], "4");
    assert_eq!(all.env["NIX_BUILD_CORES"], expected_all);
    // Cores must not affect recipe identity or build directory, as in Nix.
    assert_eq!(default.recipe_id(), four.recipe_id());
    assert_eq!(default.recipe_id(), all.recipe_id());
    assert_eq!(default.directory, four.directory);
    assert_eq!(default.directory, all.directory);
}

#[test]
fn plans_only_a_complete_acyclic_graph_before_running_anything() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let plan = |doc: &Value, root: &str, inputs: &StoreInputs| {
        BuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), root, &builds, inputs)
    };
    let doc = document();
    assert_eq!(
        plan(&doc, ROOT, &inputs)
            .unwrap()
            .order()
            .collect::<Vec<_>>(),
        [SEED, LEFT, RIGHT, ROOT]
    );
    assert!(plan(&doc, LEFT, &inputs).is_err());
    assert!(plan(&doc, "missing", &inputs).is_err());
    let unbound = StoreInputs {
        bindings: Default::default(),
        ..inputs.clone()
    };
    assert!(plan(&doc, ROOT, &unbound).is_err());
    let mut cycle = doc.clone();
    cycle["derivations"][SEED]["inputs"]["drvs"][ROOT] =
        json!({"outputs":["out"],"dynamicOutputs":{}});
    assert!(matches!(plan(&cycle,ROOT,&inputs),Err(BuildError::Invalid(s)) if s.contains("cycle")));
    let mut bad = doc.clone();
    bad["derivations"][ROOT]["inputs"]["drvs"][LEFT]["outputs"] = json!(["dev"]);
    assert!(plan(&bad, ROOT, &inputs).is_err());
    // Like Nix, a literal path without string context is text, whether it
    // names another node's output, an object nothing declares, or a node
    // that only builds later. It is never mounted, and planning accepts it.
    for (node, path) in [
        (SEED, "/nix/store/66666666666666666666666666666666-left"),
        (ROOT, "/nix/store/99999999999999999999999999999999-unknown"),
        (ROOT, "/nix/store/55555555555555555555555555555555-seed"),
    ] {
        let mut text = doc.clone();
        text["derivations"][node]["args"][2] = json!(path);
        plan(&text, ROOT, &inputs).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    let mut deferred = doc.clone();
    deferred["derivations"][ROOT]["args"][2] =
        json!("/nix/store/55555555555555555555555555555555-seed");
    let graph = plan(&deferred, ROOT, &inputs).unwrap();
    graph
        .run(&mut BuildCache::default(), None, |plan: StorePlan| {
            fs::create_dir(&plan.directory)?;
            let path = &plan.output_paths()["out"];
            fs::write(path, "")?;
            crate::output::canonicalize(path)?;
            plan.audit()
        })
        .unwrap();
    for entry in builds.read_dir().unwrap() {
        crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
    }
    let mut shadow = inputs.clone();
    shadow.bindings.insert(
        Input::Output {
            drv: SEED.into(),
            output: "out".into(),
        },
        TOOL.into(),
    );
    assert!(plan(&doc, ROOT, &shadow).is_err());
    let mut incomplete = inputs.clone();
    incomplete.objects[0]
        .references
        .insert("/nix/store/cccccccccccccccccccccccccccccccc-missing".into());
    assert!(plan(&doc, ROOT, &incomplete).is_err());
    let mut relocated = inputs.clone();
    relocated.objects[0].path = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool".into();
    assert!(plan(&doc, ROOT, &relocated).is_err());
    assert_eq!(builds.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn isolated_diamond_builds_once_and_rechecks_reused_outputs() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), &shell);
    let plan = |doc: &Value| {
        BuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), ROOT, &builds, &inputs).unwrap()
    };
    let mut cache = BuildCache::default();
    let graph = plan(&document());
    let mut broken = document();
    broken["derivations"][LEFT]["args"][2] = json!("exit 7");
    // One job, so that the other side never starts.
    let one = MaxJobs::Limit(std::num::NonZeroU32::MIN);
    assert!(matches!(
        plan(&broken).with_max_jobs(one).execute_trusted(&mut cache),
        Err(BuildError::Failed(status)) if status.code() == Some(7)
    ));
    // Only the successfully built seed remains.
    assert_eq!(builds.read_dir().unwrap().count(), 1);
    let output = graph
        .execute_trusted(&mut cache)
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(fs::read_to_string(&output.object.path).unwrap(), "42\n");
    assert_eq!(
        output.object.store_path,
        "/nix/store/88888888888888888888888888888888-root"
    );
    assert!(output.object.references.is_empty());
    assert_eq!(builds.read_dir().unwrap().count(), 4);
    let again = graph
        .execute_trusted(&mut cache)
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(again.object, output.object);
    assert!(matches!(
        graph.execute_trusted(&mut BuildCache::default()),
        Err(BuildError::Occupied(_))
    ));
    let mut changed = document();
    changed["derivations"][LEFT]["args"][2] = json!("printf '22\\n' > \"$out\"");
    let next = plan(&changed)
        .execute_trusted(&mut cache)
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(fs::read_to_string(&next.object.path).unwrap(), "43\n");
    assert_ne!(output.recipe_id, next.recipe_id);
    assert_eq!(builds.read_dir().unwrap().count(), 6);
    fs::set_permissions(&output.object.path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&output.object.path, "tampered").unwrap();
    fs::set_permissions(&output.object.path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        graph.execute_trusted(&mut cache),
        Err(BuildError::Output(_))
    ));
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn isolated_builds_overlap_and_keep_their_logs_apart() {
    use jdix_core::progress::{Event, Recorder};

    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), &shell);
    std::os::unix::fs::symlink("sh", inputs.objects[0].path.join("bin/sleep")).unwrap();
    let mut doc = document();
    for side in [LEFT, RIGHT] {
        let script = &mut doc["derivations"][side]["args"][2];
        *script = json!(format!(
            "echo {side} begins; {TOOL}/bin/sleep 2; echo {side} ends; {}",
            script.as_str().unwrap()
        ));
    }
    let graph = BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), ROOT, &builds, &inputs)
        .unwrap()
        .with_max_jobs(MaxJobs::Limit(std::num::NonZeroU32::new(2).unwrap()));
    let (built, events) = Recorder::record(|| graph.execute_trusted(&mut BuildCache::default()));
    let output = &built.unwrap()["out"].object.path;
    assert_eq!(fs::read_to_string(output).unwrap(), "42\n");
    let lines: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Log { id, line } => Some((*id, line.as_str())),
            _ => None,
        })
        .collect();
    let line = |text: String| lines.iter().position(|(_, line)| *line == text).unwrap();
    for (side, other) in [(LEFT, RIGHT), (RIGHT, LEFT)] {
        let (begins, ends) = (line(format!("{side} begins")), line(format!("{side} ends")));
        assert!(begins < line(format!("{other} ends")), "{lines:?}");
        // Each builder's lines belong to its own task.
        assert_eq!(lines[begins].0, lines[ends].0);
        assert_ne!(lines[begins].0, lines[line(format!("{other} begins"))].0);
    }
}

// CI can exercise scheduling, receipts and tree audits without user namespaces.
/// Nix finds references by hash part alone. An input's hash under another name
/// keeps that input in the closure, although the path itself names no object.
/// The sandbox test in tests/store.rs runs a builder that does the same.
#[test]
fn an_input_hash_under_another_name_references_the_input() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let (builds, mut inputs) = fixture(&root, b"never executed");
    let tool = &mut inputs.objects[0];
    crate::output::canonicalize(&tool.path).unwrap();
    tool.nar_hash = nix32(
        &crate::output::nar_digest::<Sha256>(&tool.path)
            .unwrap()
            .into(),
    );
    let renamed = format!("{}-other", &TOOL[..43]);
    let doc = serde_json::to_vec(&document()).unwrap();
    let output = BuildGraph::from_json(&doc, ROOT, &builds, &inputs)
        .unwrap()
        .run(&mut BuildCache::default(), None, |plan| {
            fs::create_dir(&plan.directory)?;
            let path = plan.output_paths()["out"].clone();
            fs::write(&path, format!("{renamed}\n"))?;
            crate::output::canonicalize(&path)?;
            plan.audit()
        })
        .unwrap()["out"]
        .clone();
    assert_eq!(output.object.references, BTreeSet::from([TOOL.to_owned()]));
    assert_eq!(output.dangling, BTreeSet::from([renamed.clone()]));
    let closure: Vec<_> = output
        .runtime_closure
        .iter()
        .map(|o| o.store_path.as_str())
        .collect();
    assert_eq!(closure, [output.object.store_path.as_str(), TOOL]);

    // The relocated directories are read-only, so the temporary directory
    // cannot remove them, also when an assertion fails.
    struct Prefix(PathBuf);
    impl Drop for Prefix {
        fn drop(&mut self) {
            let _ = jdix_relocate::remove_tree(&self.0);
        }
    }
    let prefix = Prefix(root.join("p"));
    fs::create_dir(&prefix.0).unwrap();
    fs::set_permissions(&prefix.0, fs::Permissions::from_mode(0o700)).unwrap();
    let report = output.relocate(&prefix.0, &prefix.0).unwrap();
    assert_eq!(report.dangling, BTreeSet::from([renamed.clone()]));
    let text = fs::read_to_string(&report.objects[0].path).unwrap();
    let missing = Path::new(text.trim_end());
    assert_eq!(missing.as_os_str().len(), renamed.len());
    assert!(missing.starts_with(&prefix.0) && missing.symlink_metadata().is_err());
    // The name says that the reference dangles.
    let name = missing.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with('_'), "{name}");
}

// Only the opt-in sandbox test above launches a builder.
#[test]
fn reuse_requires_verified_dependencies_and_propagates_input_changes() {
    let tmp = temp_dir();
    let (builds, mut inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let doc = serde_json::to_vec(&document()).unwrap();
    let plan = |inputs: &StoreInputs| BuildGraph::from_json(&doc, ROOT, &builds, inputs).unwrap();
    let mut cache = BuildCache::default();
    let mut calls = Vec::new();
    let mut execute = |plan: StorePlan| {
        let name = plan.env["name"].clone();
        // Each sibling mounts the tool and seed. The root mounts both
        // siblings and the tool, but not the seed: no output references it.
        assert_eq!(
            plan.closure.len(),
            match name.as_str() {
                "seed" => 1,
                "left" | "right" | "root" => 2 + usize::from(name == "root"),
                _ => unreachable!(),
            }
        );
        assert_eq!(plan.env["out"], plan.store_paths()["out"]);
        assert_eq!(plan.env["TMPDIR"], "/build");
        let path = plan.output_paths()["out"].clone();
        calls.push((name.clone(), path.clone()));
        fs::create_dir(&plan.directory)?;
        // Each output refers to the tool, so it stays in the closure.
        fs::write(&path, format!("{name} {TOOL}/bin/sh"))?;
        crate::output::canonicalize(&path)?;
        let built = plan.audit()?;
        let output = &built.outputs["out"];
        assert_eq!(output.object.references, BTreeSet::from([TOOL.to_owned()]));
        Ok(built)
    };
    let graph = plan(&inputs);
    let first = graph.run(&mut cache, None, &mut execute).unwrap()["out"].clone();
    assert_eq!(
        first
            .runtime_closure
            .iter()
            .map(|o| o.store_path.as_str())
            .collect::<Vec<_>>(),
        ["/nix/store/88888888888888888888888888888888-root", TOOL]
    );
    let second = graph
        .run(&mut cache, None, |_| panic!("cache miss"))
        .unwrap()["out"]
        .clone();
    assert_eq!(first.recipe_id, second.recipe_id);
    // A copy with the same NAR hash keeps the recipe ID but can look
    // different to a builder. Every node mounts the tool, so each one builds
    // again in its own directory, without reusing or blocking on the first.
    let copy = tmp.path().canonicalize().unwrap().join("copy");
    fs::create_dir_all(copy.join("bin")).unwrap();
    fs::write(copy.join("bin/sh"), b"not executed").unwrap();
    let mut moved = inputs.clone();
    moved.objects[0].path = copy;
    let elsewhere = plan(&moved).run(&mut cache, None, &mut execute).unwrap()["out"].clone();
    assert_eq!(elsewhere.recipe_id, first.recipe_id);
    assert_ne!(elsewhere.object.path, first.object.path);
    assert_eq!(builds.read_dir().unwrap().count(), 8);
    inputs.objects[0].nar_hash = nix32(&[1; 32]);
    let changed = plan(&inputs).run(&mut cache, None, execute).unwrap()["out"].clone();
    assert_ne!(changed.recipe_id, first.recipe_id);
    assert_eq!(calls.len(), 12);
    assert_eq!(calls[0].0, "seed");
    fs::set_permissions(&calls[0].1, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&calls[0].1, "tampered").unwrap();
    fs::set_permissions(&calls[0].1, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        graph.run(&mut cache, None, |_| panic!("cache miss")),
        Err(BuildError::Output(path)) if path == calls[0].1
    ));
}

#[test]
fn a_derivation_sets_the_home_of_its_store_build() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let pool = Pool::new(&inputs.objects).unwrap();
    let context = Context {
        builds: &builds,
        pool: &pool,
        sandbox_paths: &inputs.sandbox_paths,
        sandboxed: true,
        cores: None,
    };
    let drv = |extra: &[(&str, &str)]| -> Derivation {
        let mut doc = document();
        for (key, value) in extra {
            doc["derivations"][SEED]["env"][*key] = json!(value);
        }
        serde_json::from_value(doc["derivations"][SEED].clone()).unwrap()
    };
    let plan = |drv: &Derivation| {
        drv.validate_store_build(SEED).unwrap();
        StorePlan::prepare(drv, b"fixture", &context, &inputs.bindings).unwrap()
    };
    assert_eq!(plan(&drv(&[])).env["HOME"], "/homeless-shelter");
    // The value reaches the builder as written, even one that looks like the
    // build directory or a variable.
    for home in ["/tmp/x", ".", "", "/build", "$TMPDIR", "/root"] {
        let drv = drv(&[("HOME", home)]);
        assert_eq!(plan(&drv).env["HOME"], home);
        // A build with relocated inputs sets HOME itself.
        assert!(matches!(drv.validate(SEED), Err(Unsupported(s)) if s == "HOME"));
    }
    // A HOME passed as a file leaves the variable alone.
    let file = plan(&drv(&[("HOME", "/tmp/x"), ("passAsFile", "HOME")]));
    assert_eq!(file.env["HOME"], "/homeless-shelter");
    assert!(file.env["HOMEPath"].starts_with("/build/.attr-"));
    // The other variables a build sets stay reserved.
    for key in ["PATH", "NIX_STORE", "NIX_BUILD_TOP", "PWD"] {
        assert!(matches!(
            drv(&[(key, "/tmp/x")]).validate_store_build(SEED),
            Err(Unsupported(s)) if s == key
        ));
    }
    // Those for temporary files may be there, but never replace the directory.
    for key in ["TMPDIR", "TMP", "TEMP", "TEMPDIR"] {
        for value in ["/tmp/x", "", "$HOME", "/build/../root"] {
            let drv = drv(&[(key, value)]);
            drv.validate(SEED).unwrap();
            assert_eq!(plan(&drv).env[key], "/build", "{key}={value}");
        }
        let file = plan(&drv(&[(key, "/tmp/x"), ("passAsFile", key)]));
        assert_eq!(file.env[key], "/build");
        assert!(file.env[&format!("{key}Path")].starts_with("/build/.attr-"));
    }
}

#[test]
fn bin_sh_builder_requires_sandbox_shell_or_unsandboxed() {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let pool = Pool::new(&inputs.objects).unwrap();
    let mut doc = document();
    doc["derivations"][SEED]["builder"] = json!("/bin/sh");
    doc["derivations"][SEED]["env"]["builder"] = json!("/bin/sh");
    let drv: Derivation = serde_json::from_value(doc["derivations"][SEED].clone()).unwrap();

    // Valid for store builds, still rejected for relocated builds and dev roots.
    assert!(drv.validate_store_build(SEED).is_ok());
    assert!(matches!(
        drv.validate(SEED),
        Err(Unsupported(s)) if s == "builder /bin/sh"
    ));
    assert!(matches!(
        drv.validate_dev_root(SEED),
        Err(Unsupported(s)) if s == "builder /bin/sh"
    ));

    // Other non-store builders remain unsupported for store builds.
    let mut other: Derivation = serde_json::from_value(doc["derivations"][SEED].clone()).unwrap();
    other.builder = "/bin/bash".into();
    other.env.insert("builder".into(), "/bin/bash".into());
    assert!(matches!(
        other.validate_store_build(SEED),
        Err(Unsupported(s)) if s == "builder /bin/bash"
    ));

    // Sandboxed store build without sandbox /bin/sh fails closed.
    let no_shell = BTreeMap::new();
    let sandboxed_no_shell = Context {
        builds: &builds,
        pool: &pool,
        sandbox_paths: &no_shell,
        sandboxed: true,
        cores: None,
    };
    assert!(matches!(
        StorePlan::prepare(&drv, b"fixture", &sandboxed_no_shell, &inputs.bindings),
        Err(Unsupported(s)) if s.contains("sandbox /bin/sh")
    ));

    // Sandboxed store build with sandbox /bin/sh succeeds and keeps /bin/sh.
    let with_shell = BTreeMap::from([("/bin/sh".into(), format!("{TOOL}/bin/sh"))]);
    let sandboxed_with_shell = Context {
        builds: &builds,
        pool: &pool,
        sandbox_paths: &with_shell,
        sandboxed: true,
        cores: None,
    };
    let plan =
        StorePlan::prepare(&drv, b"fixture", &sandboxed_with_shell, &inputs.bindings).unwrap();
    assert_eq!(plan.builder, "/bin/sh");
    assert_eq!(plan.sandbox_paths.len(), 1);
    assert_eq!(plan.sandbox_paths[0].0, "/bin/sh");

    // Unsandboxed store build accepts /bin/sh without sandbox_paths.
    let unsandboxed = Context {
        builds: &builds,
        pool: &pool,
        sandbox_paths: &no_shell,
        sandboxed: false,
        cores: None,
    };
    let plan = StorePlan::prepare(&drv, b"fixture", &unsandboxed, &inputs.bindings).unwrap();
    assert_eq!(plan.builder, "/bin/sh");

    // A BuildGraph with a /bin/sh node fails closed before starting any node
    // when run sandboxed without sandbox /bin/sh.
    let graph =
        BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), ROOT, &builds, &inputs).unwrap();
    let mut cache = BuildCache::default();
    let mut ran = false;
    let err = graph
        .run_each("testing", &mut cache, None, true, |_| {
            ran = true;
            unreachable!("no builder should start")
        })
        .unwrap_err();
    assert!(!ran);
    assert!(matches!(err, Unsupported(s) if s.contains("sandbox /bin/sh")));
}

mod attributes;
mod host_values;
mod multi;
mod schedule;
