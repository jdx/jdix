//! Derivations with several outputs, scheduled without a sandbox: each
//! simulated builder writes its outputs and the real audit runs.
use super::*;
use crate::derivation::fixed::FixedSource;
use crate::derivation::store::{Built, StoreOutputs, placeholder};
use jdix_core::progress::{Event, Outcome, Recorder, outcomes};

const MULTI: &str = "55555555555555555555555555555555-multi.drv";
const USER: &str = "66666666666666666666666666666666-user.drv";
const TOOL_DRV: &str = "ffffffffffffffffffffffffffffffff-tool.drv";
const OUT: &str = "/nix/store/77777777777777777777777777777777-multi";
const DEV: &str = "/nix/store/88888888888888888888888888888888-multi-dev";
const LIB: &str = "/nix/store/99999999999999999999999999999999-multi-lib";
const USER_OUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-user";

fn system() -> String {
    format!("{}-linux", std::env::consts::ARCH)
}

/// `multi` declares `outputs`, which `user` uses only for `dev`.
fn document(outputs: &[(&str, &str)]) -> Value {
    let names: Vec<_> = outputs.iter().map(|(name, _)| *name).collect();
    let mut env = json!({
        "builder": format!("{TOOL}/bin/sh"),
        "name": "multi",
        "system": system(),
        "outputs": names.join(" "),
        "devPrefix": format!("{}/include", placeholder("dev")),
    });
    let mut declared = serde_json::Map::new();
    for (name, path) in outputs {
        env[*name] = json!(path);
        declared.insert((*name).into(), json!({ "path": &path[11..] }));
    }
    let tool = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    json!({
        "version": 4,
        "derivations": {
            MULTI: {
                "version": 4,
                "name": "multi",
                "system": system(),
                "builder": format!("{TOOL}/bin/sh"),
                "args": ["-c", format!("echo {}", placeholder("lib"))],
                "env": env,
                "inputs": { "srcs": [], "drvs": { TOOL_DRV: tool.clone() } },
                "outputs": declared,
            },
            USER: {
                "version": 4,
                "name": "user",
                "system": system(),
                "builder": format!("{TOOL}/bin/sh"),
                "args": [],
                "env": {
                    "builder": format!("{TOOL}/bin/sh"),
                    "name": "user",
                    "system": system(),
                    "out": USER_OUT,
                },
                "inputs": {
                    "srcs": [],
                    "drvs": {
                        TOOL_DRV: tool,
                        MULTI: { "outputs": ["dev"], "dynamicOutputs": {} },
                    },
                },
                "outputs": { "out": { "path": &USER_OUT[11..] } },
            },
        },
    })
}

fn three() -> Value {
    document(&[("out", OUT), ("dev", DEV), ("lib", LIB)])
}

/// A graph of `doc` from `root`, without `user` when `multi` is the root.
fn graph(builds: &Path, doc: &Value, root: &str, inputs: &StoreInputs) -> BuildGraph {
    let mut doc = doc.clone();
    if root == MULTI {
        doc["derivations"].as_object_mut().unwrap().remove(USER);
    }
    BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), root, builds, inputs).unwrap()
}

/// Write each output of a planned build with the given contents, then audit.
fn write(plan: StorePlan, contents: &[(&str, String)]) -> Result<Built, BuildError> {
    fs::create_dir(&plan.directory)?;
    let paths = plan.output_paths();
    for (name, text) in contents {
        fs::write(&paths[*name], text)?;
        crate::output::canonicalize(&paths[*name], 0)?;
    }
    plan.audit()
}

/// Every node's outputs, without the source of a fixed one.
fn outputs(
    nodes: Result<Vec<(StoreOutputs, Option<FixedSource>)>, BuildError>,
) -> Vec<StoreOutputs> {
    nodes
        .unwrap()
        .into_iter()
        .map(|(outputs, _)| outputs)
        .collect()
}

fn names(objects: &[LocalObject]) -> Vec<&str> {
    objects.iter().map(|o| o.store_path.as_str()).collect()
}

#[test]
fn every_output_reaches_the_builder_and_is_audited_on_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let graph = graph(&builds, &three(), USER, &inputs);
    assert_eq!(graph.order().collect::<Vec<_>>(), [MULTI, USER]);
    let mut seen = Vec::new();
    let mut execute = |plan: StorePlan| {
        let name = plan.env["name"].clone();
        seen.push(name.clone());
        match name.as_str() {
            "multi" => {
                assert_eq!(plan.env["outputs"], "out dev lib");
                for (output, path) in [("out", OUT), ("dev", DEV), ("lib", LIB)] {
                    assert_eq!(plan.env[output], path);
                    assert_eq!(plan.store_paths()[output], path);
                }
                // Every placeholder resolves to its own output.
                assert_eq!(plan.env["devPrefix"], format!("{DEV}/include"));
                assert_eq!(plan.args[1], format!("echo {LIB}"));
                write(
                    plan,
                    &[
                        ("out", format!("{OUT}/bin {TOOL}/bin/sh")),
                        ("dev", format!("-I{DEV}/include -L{LIB}/lib")),
                        ("lib", "plain".into()),
                    ],
                )
            }
            "user" => {
                // Only the closure of `dev`, never the unused `out`.
                let mounted: BTreeSet<_> = plan.closure.keys().map(String::as_str).collect();
                let expected = [TOOL, DEV, LIB].map(|p| &p[11..]);
                assert_eq!(mounted, BTreeSet::from(expected));
                write(plan, &[("out", format!("uses {DEV}"))])
            }
            _ => unreachable!(),
        }
    };
    let mut cache = BuildCache::default();
    let (nodes, events) =
        Recorder::record(|| graph.run_each("test", &mut cache, None, true, &mut execute));
    let nodes = outputs(nodes);
    assert_eq!(seen, ["multi", "user"]);
    // One counted task, on each derivation in turn.
    assert!(matches!(
        &events[0],
        Event::Start { label, total: Some(2), parent: None, .. } if label == "test"
    ));
    let progress: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Message { message, .. } => Some(message.rsplit('-').next().unwrap().to_owned()),
            Event::Advance { by, .. } => Some(format!("+{by}")),
            _ => None,
        })
        .collect();
    assert_eq!(progress, ["multi.drv", "+1", "user.drv", "+1"]);
    assert_eq!(outcomes(&events), [("test".to_owned(), Outcome::Done)]);
    let multi = &nodes[0];
    assert_eq!(multi.keys().collect::<Vec<_>>(), ["dev", "lib", "out"]);
    let refs = |output: &str| {
        let refs = &multi[output].object.references;
        refs.iter().map(String::as_str).collect::<Vec<_>>()
    };
    assert_eq!(refs("out"), [OUT, TOOL]);
    // A sibling reference is a reference like any other.
    assert_eq!(refs("dev"), [DEV, LIB]);
    assert!(refs("lib").is_empty());
    for (name, path) in [("out", OUT), ("dev", DEV), ("lib", LIB)] {
        let output = &multi[name];
        assert_eq!(output.object.store_path, path);
        assert_eq!(output.object.path.file_name().unwrap(), &path[11..]);
        assert_eq!(output.runtime_closure[0], output.object);
    }
    assert_eq!(names(&multi["dev"].runtime_closure), [DEV, LIB]);
    assert_eq!(names(&multi["out"].runtime_closure), [OUT, TOOL]);
    // The sibling in a closure is the audited object itself.
    assert_eq!(multi["dev"].runtime_closure[1], multi["lib"].object);
    assert_eq!(
        names(&nodes[1]["out"].runtime_closure),
        [USER_OUT, DEV, LIB]
    );

    // A receipt is rechecked for every output.
    let again = outputs(graph.run_each("test", &mut cache, None, true, |_| panic!("cache miss")));
    assert_eq!(again[0]["lib"].object, multi["lib"].object);
    // The changed output is named, not the first one.
    let out = &multi["out"].object.path;
    fs::set_permissions(out, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(out, "tampered").unwrap();
    assert!(matches!(
        graph.run_each("test", &mut cache, None, true, |_| panic!("cache miss")),
        Err(BuildError::Output(path)) if path == *out
    ));
    let dev = &multi["dev"].object.path;
    fs::set_permissions(dev, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(dev, "tampered").unwrap();
    assert!(matches!(
        graph.run_each("test", &mut cache, None, true, |_| panic!("cache miss")),
        Err(BuildError::Output(path)) if path == *dev
    ));
}

#[test]
fn two_outputs_build_and_a_missing_one_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let doc = document(&[("out", OUT), ("dev", DEV)]);
    let outputs = graph(&builds, &doc, MULTI, &inputs)
        .run(&mut BuildCache::default(), None, |plan| {
            assert_eq!(plan.env["outputs"], "out dev");
            // `lib` is no output here, so its placeholder stays as written.
            assert_eq!(plan.args[1], format!("echo {}", placeholder("lib")));
            write(plan, &[("out", "".into()), ("dev", OUT.into())])
        })
        .unwrap();
    assert_eq!(outputs.len(), 2);
    assert_eq!(names(&outputs["dev"].runtime_closure), [DEV, OUT]);

    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let error = graph(&builds, &three(), MULTI, &inputs)
        .run(&mut BuildCache::default(), None, |plan| {
            write(plan, &[("out", "".into()), ("dev", "".into())])
        })
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Output(path) if path.ends_with(&LIB[11..])),
        "{error}"
    );
}

#[test]
fn outputs_referring_to_each_other_in_a_cycle_fail_like_nix() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let graph = graph(&builds, &three(), MULTI, &inputs);
    // Self-references and a chain through a sibling are fine.
    graph
        .run(&mut BuildCache::default(), None, |plan| {
            write(
                plan,
                &[
                    ("out", format!("{OUT} {DEV}")),
                    ("dev", LIB.into()),
                    ("lib", LIB.into()),
                ],
            )
        })
        .unwrap();
    for entry in builds.read_dir().unwrap() {
        crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
    }
    let error = graph
        .run(&mut BuildCache::default(), None, |plan| {
            write(
                plan,
                &[
                    ("out", DEV.into()),
                    ("dev", LIB.into()),
                    ("lib", OUT.into()),
                ],
            )
        })
        .unwrap_err();
    assert!(matches!(&error, BuildError::OutputCycle { .. }), "{error}");
}

#[test]
fn edges_and_declarations_must_name_existing_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let plan = |doc: &Value| {
        BuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), USER, &builds, &inputs)
    };
    let mut bin = three();
    bin["derivations"][USER]["inputs"]["drvs"][MULTI]["outputs"] = json!(["bin"]);
    assert!(matches!(plan(&bin), Err(BuildError::Invalid(m)) if m.contains("bin")));
    let mut undeclared = three();
    undeclared["derivations"][MULTI]["env"]["outputs"] = json!("out dev");
    assert!(plan(&undeclared).is_err());
    let mut twice = three();
    twice["derivations"][MULTI]["env"]["outputs"] = json!("out dev dev");
    assert!(plan(&twice).is_err());
    let mut renamed = three();
    renamed["derivations"][MULTI]["outputs"]["dev"]["path"] =
        json!("88888888888888888888888888888888-multi-bin");
    renamed["derivations"][MULTI]["env"]["dev"] =
        json!("/nix/store/88888888888888888888888888888888-multi-bin");
    assert!(plan(&renamed).is_err());
    let mut shared = three();
    shared["derivations"][MULTI]["outputs"]["lib"]["path"] = json!(&DEV[11..]);
    assert!(plan(&shared).is_err());
    let mut reserved = three();
    reserved["derivations"][MULTI]["outputs"]["PATH"] =
        json!({ "path": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-multi-PATH" });
    assert!(matches!(plan(&reserved), Err(BuildError::Unsupported(_))));
    // Content-addressed outputs and dynamic inputs stay unsupported.
    let mut floating = three();
    floating["derivations"][MULTI]["outputs"]["dev"] =
        json!({ "method": "nar", "hashAlgo": "sha256" });
    assert!(
        matches!(plan(&floating), Err(BuildError::Unsupported(m)) if m.contains("content-addressed output dev")),
    );
    let mut dynamic = three();
    dynamic["derivations"][USER]["inputs"]["drvs"][MULTI]["dynamicOutputs"] =
        json!({ "out": { "outputs": ["bin"], "dynamicOutputs": {} } });
    assert!(matches!(plan(&dynamic), Err(BuildError::Unsupported(m)) if m.contains("dynamic")));
    plan(&three()).unwrap();
}

/// Structured attributes give each output its own `outputChecks`, and an
/// output name in a check stands for that output.
#[test]
fn structured_output_checks_apply_per_output() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let mut doc = document(&[("out", OUT), ("dev", DEV)]);
    let drv = &mut doc["derivations"][MULTI];
    drv["env"] = json!({ "out": OUT, "dev": DEV });
    drv["structuredAttrs"] = json!({
        "builder": format!("{TOOL}/bin/sh"),
        "name": "multi",
        "system": system(),
        "outputs": ["out", "dev"],
        "outputChecks": {
            "out": { "allowedReferences": [] },
            "dev": { "allowedReferences": ["out", "dev"] },
        },
    });
    let graph = graph(&builds, &doc, MULTI, &inputs);
    let run = |dev: String| {
        for entry in builds.read_dir().unwrap() {
            crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
        }
        graph.run(&mut BuildCache::default(), None, |plan| {
            let [(_, json), (_, sh)] = &plan.build_files[..] else {
                panic!("{:?}", plan.build_files)
            };
            let outputs = format!(r#""outputs":{{"dev":"{DEV}","out":"{OUT}"}}"#);
            assert!(json.contains(&outputs), "{json}");
            assert!(sh.contains(&format!(
                "declare -A outputs=(['dev']='{DEV}' ['out']='{OUT}' )"
            )));
            assert!(!plan.env.contains_key("out"));
            write(plan, &[("out", "".into()), ("dev", dev.clone())])
        })
    };
    run(format!("{OUT} {DEV}")).unwrap();
    match run(format!("{OUT} {TOOL}")) {
        Err(BuildError::Disallowed { output, paths }) => {
            assert_eq!(output, DEV);
            assert_eq!(paths, [TOOL]);
        }
        other => panic!("{other:?}"),
    }
    // `out` may not refer to its sibling.
    let error = graph
        .run(&mut BuildCache::default(), None, |plan| {
            for entry in builds.read_dir().unwrap() {
                crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
            }
            write(plan, &[("out", DEV.into()), ("dev", "".into())])
        })
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Disallowed { output, .. } if output == OUT),
        "{error}"
    );
}

/// The reference lists of an ordinary derivation apply to every output, are
/// checked before a consumer or the caller sees any output.
#[test]
fn legacy_allowlists_apply_to_every_output() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let run = |attr: &str, value: &str, out: &str, dev: &str| {
        let mut doc = document(&[("out", OUT), ("dev", DEV)]);
        doc["derivations"][MULTI]["env"][attr] = json!(value);
        let result =
            graph(&builds, &doc, MULTI, &inputs).run(&mut BuildCache::default(), None, |plan| {
                assert_eq!(plan.env[attr], value);
                write(plan, &[("out", out.into()), ("dev", dev.into())])
            });
        for entry in builds.read_dir().unwrap() {
            crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
        }
        result
    };
    for (attr, value, out, dev, rejected) in [
        ("allowedReferences", "", "", "", None),
        ("allowedReferences", "", "", TOOL, Some((DEV, TOOL))),
        ("allowedReferences", "", OUT, "", Some((OUT, OUT))),
        ("allowedReferences", "out", OUT, OUT, None),
        ("allowedReferences", TOOL, TOOL, OUT, Some((DEV, OUT))),
        ("allowedRequisites", "", OUT, DEV, None),
        ("allowedRequisites", "out", TOOL, OUT, Some((DEV, TOOL))),
        ("allowedRequisites", TOOL, TOOL, TOOL, None),
    ] {
        let result = run(attr, value, out, dev);
        let case = format!("{attr}={value:?} out={out:?} dev={dev:?}");
        match rejected {
            None => assert_eq!(result.unwrap().len(), 2, "{case}"),
            Some((output, path)) => assert!(
                matches!(&result, Err(BuildError::Disallowed { output: o, paths })
                    if o == output && paths == &[path]),
                "{case}: {:?}",
                result.err()
            ),
        }
    }
}

/// A cached `lib` of a derivation whose other outputs are missing: the
/// derivation builds in full, and like Nix, the valid object is kept.
#[test]
fn partially_cached_outputs_keep_the_valid_objects() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, mut inputs) = fixture(&root, b"not executed");
    let cached = root.join("objects/cached-lib");
    fs::create_dir_all(&cached).unwrap();
    fs::write(cached.join("lib.so"), "cached").unwrap();
    let lib = LocalObject {
        store_path: LIB.into(),
        nar_hash: nix32(&[3; 32]),
        path: cached,
        references: BTreeSet::new(),
    };
    inputs.objects.push(lib.clone());
    let edge = Input::Output {
        drv: MULTI.into(),
        output: "lib".into(),
    };
    inputs.bindings.insert(edge.clone(), LIB.into());
    let graph = graph(&builds, &three(), USER, &inputs);
    let nodes = graph.run_each("test", &mut BuildCache::default(), None, true, |plan| {
        if plan.env["name"] == "user" {
            assert!(plan.closure.contains_key(&LIB[11..]));
            assert_eq!(plan.closure[&LIB[11..]], lib);
            return write(plan, &[("out", DEV.into())]);
        }
        // The kept output is not mounted, but the builder recreates it.
        assert!(!plan.closure.contains_key(&LIB[11..]));
        write(
            plan,
            &[
                ("out", "".into()),
                ("dev", LIB.into()),
                ("lib", "rebuilt".into()),
            ],
        )
    });
    let nodes = outputs(nodes);
    assert_eq!(nodes[0].keys().collect::<Vec<_>>(), ["dev", "out"]);
    // The built `dev` refers to the cached `lib`, not the rebuilt copy.
    assert_eq!(nodes[0]["dev"].runtime_closure[1], lib);
    assert_eq!(nodes[1]["out"].runtime_closure[2], lib);

    // A binding must be the output's own path, and something must be left
    // to build.
    let plan = |inputs: &StoreInputs| {
        BuildGraph::from_json(
            &serde_json::to_vec(&three()).unwrap(),
            USER,
            &builds,
            inputs,
        )
    };
    let mut wrong = inputs.clone();
    wrong.bindings.insert(edge.clone(), TOOL.into());
    assert!(matches!(plan(&wrong), Err(BuildError::Invalid(_))));
    let mut everything = inputs.clone();
    for (name, path) in [("out", OUT), ("dev", DEV)] {
        let mut object = lib.clone();
        object.store_path = path.into();
        everything.objects.push(object);
        everything.bindings.insert(
            Input::Output {
                drv: MULTI.into(),
                output: name.into(),
            },
            path.into(),
        );
    }
    assert!(
        matches!(plan(&everything), Err(BuildError::Invalid(m)) if m.contains("already valid"))
    );
    // An unbound object at an output path is still ambiguous.
    let mut shadow = inputs.clone();
    shadow.bindings.remove(&edge);
    assert!(plan(&shadow).is_err());
}

/// A local dependency can hand its consumer any object in its own input
/// closure. If that can be one of the consumer's kept outputs, the
/// consumer would mount it where it must create it, so planning fails
/// before any dependency is built.
#[test]
fn a_kept_output_a_dependency_can_reach_fails_planning() {
    const HELPER: &str = "cccccccccccccccccccccccccccccccc-helper.drv";
    const HELPER_OUT: &str = "/nix/store/dddddddddddddddddddddddddddddddd-helper";
    const CARRIER_DRV: &str = "gggggggggggggggggggggggggggggggg-carrier.drv";
    const CARRIER: &str = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-carrier";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, inputs) = fixture(&root, b"not executed");
    let mut doc = three();
    let out = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    doc["derivations"][MULTI]["inputs"]["drvs"][HELPER] = out.clone();
    doc["derivations"][HELPER] = json!({
        "version": 4,
        "name": "helper",
        "system": system(),
        "builder": format!("{TOOL}/bin/sh"),
        "args": [],
        "env": {
            "builder": format!("{TOOL}/bin/sh"),
            "name": "helper",
            "system": system(),
            "out": HELPER_OUT,
        },
        "inputs": { "srcs": [], "drvs": { TOOL_DRV: out.clone(), CARRIER_DRV: out } },
        "outputs": { "out": { "path": &HELPER_OUT[11..] } },
    });
    let dir = root.join("objects/cached");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), "cached").unwrap();
    let plan = |references: &[&str]| {
        let mut inputs = inputs.clone();
        for (drv, output, path, references) in [
            (MULTI, "lib", LIB, &[][..]),
            (CARRIER_DRV, "out", CARRIER, references),
        ] {
            inputs.objects.push(LocalObject {
                store_path: path.into(),
                nar_hash: nix32(&[3; 32]),
                path: dir.clone(),
                references: references.iter().map(|r| (*r).to_owned()).collect(),
            });
            let edge = Input::Output {
                drv: drv.into(),
                output: output.into(),
            };
            inputs.bindings.insert(edge, path.into());
        }
        let json = serde_json::to_vec(&doc).unwrap();
        BuildGraph::from_json(&json, USER, &builds, &inputs)
    };
    assert!(plan(&[]).is_ok());
    let error = plan(&[LIB]).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(LIB) && m.contains(HELPER)),
        "{error:?}"
    );
}

/// A kept output keeps its checks: the rebuilt copy and the valid object
/// that replaces it must both pass them.
#[test]
fn kept_outputs_pass_their_output_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, inputs) = fixture(&root, b"not executed");
    let mut doc = three();
    let drv = &mut doc["derivations"][MULTI];
    drv["env"] = json!({ "out": OUT, "dev": DEV, "lib": LIB });
    drv["structuredAttrs"] = json!({
        "builder": format!("{TOOL}/bin/sh"),
        "name": "multi",
        "system": system(),
        "outputs": ["out", "dev", "lib"],
        "outputChecks": {
            "lib": { "maxSize": 1024, "disallowedReferences": [TOOL] },
        },
    });
    let run = |cached: &str, references: &[&str], rebuilt: String| {
        let dir = root.join("objects/cached-lib");
        let _ = crate::derivation::store::remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("lib.so"), cached).unwrap();
        let mut inputs = inputs.clone();
        inputs.objects.push(LocalObject {
            store_path: LIB.into(),
            nar_hash: nix32(&[3; 32]),
            path: dir,
            references: references.iter().map(|r| (*r).to_owned()).collect(),
        });
        let edge = Input::Output {
            drv: MULTI.into(),
            output: "lib".into(),
        };
        inputs.bindings.insert(edge, LIB.into());
        for entry in builds.read_dir().unwrap() {
            crate::derivation::store::remove_tree(&entry.unwrap().path()).unwrap();
        }
        // Report whether planning failed, before any builder ran.
        let mut doc = doc.clone();
        doc["derivations"].as_object_mut().unwrap().remove(USER);
        let json = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).map_err(|e| (true, e))?;
        graph
            .run(&mut BuildCache::default(), None, |plan| {
                write(
                    plan,
                    &[
                        ("out", "".into()),
                        ("dev", "".into()),
                        ("lib", rebuilt.clone()),
                    ],
                )
            })
            .map_err(|e| (false, e))
    };
    let outputs = run("cached", &[], "rebuilt".into()).unwrap();
    assert_eq!(outputs.keys().collect::<Vec<_>>(), ["dev", "out"]);
    let large = "x".repeat(2048);
    for (cached, references, rebuilt, planning) in [
        // The rebuilt copy fails its build.
        ("cached", &[][..], large.clone(), false),
        ("cached", &[][..], TOOL.to_owned(), false),
        // The kept object fails planning, so no consumer can mount it first.
        (large.as_str(), &[][..], "rebuilt".to_owned(), true),
        ("cached", &[TOOL][..], "rebuilt".to_owned(), true),
    ] {
        match run(cached, references, rebuilt) {
            Err((
                stage,
                BuildError::TooLarge { output, .. } | BuildError::Disallowed { output, .. },
            )) => assert_eq!((stage, output.as_str()), (planning, LIB)),
            other => panic!("{other:?}"),
        }
    }
}

/// As in Nix, a valid object's references are valid too. A kept object
/// that refers to an output not built yet, or to any other missing object,
/// fails planning instead of reaching a build that needs its closure.
#[test]
fn kept_outputs_need_their_whole_closure_before_planning() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, inputs) = fixture(&root, b"not executed");
    let mut doc = three();
    let drv = &mut doc["derivations"][MULTI];
    drv["env"] = json!({ "out": OUT, "dev": DEV, "lib": LIB });
    drv["structuredAttrs"] = json!({
        "builder": format!("{TOOL}/bin/sh"),
        "name": "multi",
        "system": system(),
        "outputs": ["out", "dev", "lib"],
        "outputChecks": { "lib": { "disallowedRequisites": [TOOL] } },
    });
    let dir = root.join("objects/cached-lib");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("lib.so"), "cached").unwrap();
    let plan = |references: &[&str]| {
        let mut inputs = inputs.clone();
        inputs.objects.push(LocalObject {
            store_path: LIB.into(),
            nar_hash: nix32(&[3; 32]),
            path: dir.clone(),
            references: references.iter().map(|r| (*r).to_owned()).collect(),
        });
        let edge = Input::Output {
            drv: MULTI.into(),
            output: "lib".into(),
        };
        inputs.bindings.insert(edge, LIB.into());
        let json = serde_json::to_vec(&doc).unwrap();
        BuildGraph::from_json(&json, USER, &builds, &inputs)
    };
    let invalid = |references: &[&str], missing: &str| {
        let message = format!("refers to {missing}, which is not valid");
        assert!(
            matches!(plan(references), Err(BuildError::Invalid(m)) if m.contains(&message)),
            "{missing}"
        );
    };
    // `user`'s output is built only later.
    invalid(&[USER_OUT], USER_OUT);
    let stray = "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-stray";
    invalid(&[stray], stray);
    // With its closure in place, the kept object is checked while planning.
    match plan(&[TOOL]) {
        Err(BuildError::Disallowed { output, paths }) => {
            assert_eq!((output.as_str(), paths), (LIB, vec![TOOL.to_owned()]))
        }
        other => panic!("{:?}", other.err()),
    }
    assert!(plan(&[]).is_ok());
}

#[test]
fn replay_authenticates_every_output_in_order_including_unused_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"unused");
    let graph = graph(&builds, &three(), MULTI, &inputs);
    let mut cache = BuildCache::recording();
    let initial = graph
        .run(&mut cache, None, |plan| {
            write(
                plan,
                &[
                    ("out", "program".into()),
                    ("dev", "unused".into()),
                    ("lib", "lib".into()),
                ],
            )
        })
        .unwrap();
    let records = cache.recording.unwrap();
    assert_eq!(records.len(), 3);
    let (replayed, effective) = graph.replay(&records, &[]).unwrap();
    assert_eq!(effective, records);
    assert_eq!(initial["out"].object, replayed["out"].object);
    assert!(graph.replay(&records[..2], &[]).is_err());
    for field in ["reordered", "duplicate", "extra", "recipe", "hash"] {
        let mut changed = records.clone();
        match field {
            "reordered" => changed.swap(1, 2),
            "duplicate" => changed[1] = changed[0].clone(),
            "extra" => changed.push(records[0].clone()),
            "recipe" => changed[1].recipe_id.clear(),
            _ => changed[1].nar_hash.clear(),
        }
        assert!(graph.replay(&changed, &[]).is_err(), "{field}");
    }
    let path = &initial["dev"].object.path;
    fs::remove_file(path).unwrap();
    assert!(matches!(graph.replay(&records,&[]),Err(BuildError::Output(p)) if p == *path));
}
