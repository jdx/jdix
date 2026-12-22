use super::*;
use crate::LocalObject;
use serde_json::json;

const OUT: &str = "cccccccccccccccccccccccccccccccc-out";
const DEP: &str = "/nix/store/dddddddddddddddddddddddddddddddd-dep";
const DEP2: &str = "/nix/store/ffffffffffffffffffffffffffffffff-dep2";

fn outs() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([("out", OUT)])
}

fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

/// A Nix 2.36 probe: a graph replaces the attribute of its name, and Bash
/// gets only graphs without objects.
#[test]
fn graphs_replace_attributes() {
    let attrs = map(json!({
        "exportReferencesGraph": {"full": DEP, "name": DEP, "none": [], "outputs": []},
        "name": "probe",
        "system": "x86_64-linux",
        "outputs": ["out"],
    }));
    let outputs = BTreeMap::from([("out".to_owned(), OUT.to_owned())]);
    let graphs =
        map(json!({"full": [{"path": DEP}], "name": [{"path": DEP}], "none": [], "outputs": []}));
    let (json, sh) = files(&attrs, &outputs, graphs);
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap(),
        json!({
            "exportReferencesGraph": {"full": DEP, "name": DEP, "none": [], "outputs": []},
            "full": [{"path": DEP}],
            "name": [{"path": DEP}],
            "none": [],
            "outputs": [],
            "system": "x86_64-linux",
        })
    );
    assert_eq!(
        sh,
        "declare -a none=()\ndeclare -a outputs=()\ndeclare system='x86_64-linux'\n"
    );
}

/// Official Nix 2.36 wrote these files for probe derivations. Rebuilding
/// them from the attributes, with `outputs` as Nix's evaluator leaves it,
/// must give the same bytes.
#[test]
fn files_match_nix() {
    for (json, sh) in [
        (
            include_str!("probe.attrs.json"),
            include_str!("probe.attrs.sh"),
        ),
        (
            include_str!("floats.attrs.json"),
            include_str!("floats.attrs.sh"),
        ),
        // `outputs = [ "out" "dev" ]` with `outputChecks` for both.
        (
            include_str!("multi.attrs.json"),
            include_str!("multi.attrs.sh"),
        ),
    ] {
        let mut attrs = map(serde_json::from_str(json).unwrap());
        let outputs: BTreeMap<String, String> = attrs["outputs"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, path)| {
                (
                    name.clone(),
                    path.as_str().unwrap()[STORE.len()..].to_owned(),
                )
            })
            .collect();
        // The evaluator's list order, which the files do not keep.
        let mut names: Vec<_> = outputs.keys().cloned().collect();
        names.reverse();
        attrs.insert("outputs".into(), json!(names));
        let (written_json, written_sh) = files(&attrs, &outputs, Map::new());
        assert_eq!(written_json, json);
        assert_eq!(written_sh, sh);
    }
}

#[test]
fn floats_use_the_json_library_layout() {
    for (value, text) in [
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (2.0, "2.0"),
        (100.0, "100.0"),
        (1e14, "100000000000000.0"),
        (1e15, "1e+15"),
        (123456789012345.6, "123456789012345.6"),
        (0.0001, "0.0001"),
        (1.5e-5, "1.5e-05"),
        (-1.5e-7, "-1.5e-07"),
        (1e23, "1e+23"),
        (1.7976931348623157e308, "1.7976931348623157e+308"),
    ] {
        let mut out = String::new();
        write_float(&mut out, value);
        assert_eq!(out, text, "{value}");
    }
}

#[test]
fn shell_declarations_skip_what_bash_cannot_hold() {
    let attrs = map(json!({
        "ok": "it's",
        "1bad": "x",
        "bad-name": "x",
        "nested": {"a": {"b": 1}},
        "half": 0.5,
        "mixed": [1, 0.5],
        "set": {"z": null, "t": true, "f": false, "n": 4294967297_u64},
        "list": [true, false, null, -1],
    }));
    assert_eq!(
        shell(&attrs),
        "declare -a list=(1  '' -1 )\n\
         declare ok='it'\\''s'\n\
         declare -A set=(['f']= ['n']=1 ['t']=1 ['z']='' )\n"
    );
}

#[test]
fn reference_strings_include_keys_and_nested_values() {
    let attrs = map(json!({"a": [{"b": DEP}], "c": 1, DEP2: null}));
    let mut found = strings(&attrs);
    found.sort_unstable();
    assert_eq!(found, [DEP, DEP2, "a", "b", "c"]);
}

fn env() -> BTreeMap<String, String> {
    BTreeMap::from([("out".into(), format!("{STORE}{OUT}"))])
}

const FIELDS: [(&str, &str); 3] = [
    (
        "builder",
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-sh/bin/sh",
    ),
    ("name", "out"),
    ("system", "x86_64-linux"),
];

#[test]
fn validation_rejects_attributes_with_unsupported_effects() {
    let check = |attrs: Value| validate(&map(attrs), &env(), FIELDS, &outs(), true);
    for falsy in [
        json!({"requiredSystemFeatures": [], "passAsFile": null, "__darwinAllowLocalNetworking": false}),
        json!({"__noChroot": false}),
        json!({"exportReferencesGraph": {}, "unsafeDiscardReferences": {}, "impureEnvVars": []}),
        json!({"name": "out", "system": "x86_64-linux", "outputs": ["out"]}),
        json!({"exportReferencesGraph": {"graph": [DEP, [DEP2]], "outputChecks": []}}),
        // Not a set, so Nix exports nothing.
        json!({"exportReferencesGraph": ["graph", DEP]}),
        // Without effect under structured attributes, as in Nix.
        json!({"allowedReferences": [], "maxSize": 1, "env": {"FOO": "bar"}}),
        // A Nix 2.36 probe: no .attr-text file and no textPath, and both
        // stay ordinary attributes. nixpkgs' cargo vendor sets this.
        json!({"passAsFile": ["text"], "text": "hello"}),
        json!({"outputChecks": {"dev": {"maxClosureSize": 1}}}),
        json!({"outputChecks": {"dev": {"allowedReferences": []}}}),
        // Nix 2.36 accepts these for an output the derivation lacks.
        json!({"outputChecks": {"dev": {"allowedReferences": ["bogus"], "maxClosureSize": -1, "ignoreSelfRefs": "x"}}}),
    ] {
        check(falsy.clone()).unwrap_or_else(|e| panic!("{falsy}: {e}"));
    }
    for (attrs, unsupported) in [
        (json!({"exportReferencesGraph": {"graph": 1}}), false),
        (json!({"exportReferencesGraph": {"graph": "/etc"}}), false),
        (
            json!({"exportReferencesGraph": {"graph": format!("{DEP}.drv")}}),
            true,
        ),
        (
            json!({"exportReferencesGraph": {"outputChecks": DEP}, "outputChecks": {}}),
            true,
        ),
        (json!({"requiredSystemFeatures": ["kvm"]}), true),
        (json!({"unsafeDiscardReferences": {"out": true}}), true),
        (json!({"impureEnvVars": ["HOME"]}), true),
        (json!({"outputHash": "sha256-x"}), true),
        (json!({"__noChroot": true}), true),
        (json!({"__impureHostDeps": ["/bin/sh"]}), true),
        // The declared outputs must be the derivation's.
        (json!({"outputs": ["out", "dev"]}), false),
        (json!({"outputs": ["out", "out"]}), false),
        (json!({"outputs": "out"}), false),
        (
            json!({"outputChecks": {"out": {"maxClosureSize": 1}}}),
            true,
        ),
        (json!({"name": "other"}), false),
        (json!({"builder": 1}), false),
        (json!({"outputChecks": []}), false),
        (json!({"outputChecks": {"out": null}}), false),
        (json!({"outputChecks": {"out": {}, "dev": null}}), false),
        (
            json!({"outputChecks": {"dev": {"allowedReferences": null}}}),
            false,
        ),
        (
            json!({"outputChecks": {"dev": {"disallowedRequisites": [1]}}}),
            false,
        ),
        (json!({"outputChecks": {"dev": {"maxSize": "x"}}}), false),
        (
            json!({"outputChecks": {"out": {"allowedReferences": null}}}),
            false,
        ),
        (
            json!({"outputChecks": {"out": {"allowedReferences": [1]}}}),
            false,
        ),
        (
            json!({"outputChecks": {"out": {"allowedReferences": ["dev"]}}}),
            false,
        ),
        (
            json!({"outputChecks": {"out": {"allowedReferences": ["/tmp/x"]}}}),
            false,
        ),
        (json!({"outputChecks": {"out": {"maxSize": -1}}}), false),
        (json!({"outputChecks": {"out": {"maxSize": 1.5}}}), false),
        (json!({"outputChecks": {"out": {"maxSize": -1.0}}}), false),
        (
            json!({"outputChecks": {"out": {"maxSize": 1.8446744073709552e19}}}),
            false,
        ),
    ] {
        let error = check(attrs.clone()).unwrap_err();
        assert_eq!(
            matches!(error, Unsupported(_)),
            unsupported,
            "{attrs}: {error}"
        );
    }
    // Nix passes no environment variables but the output paths.
    let mut extra = env();
    extra.insert("FOO".into(), "bar".into());
    assert!(validate(&Map::new(), &extra, FIELDS, &outs(), true).is_err());
    assert!(validate(&Map::new(), &BTreeMap::new(), FIELDS, &outs(), true).is_err());
    // Unbuilt dev-shell roots skip outputChecks, matching legacy check_outputs.
    validate(
        &map(json!({"outputChecks": {"out": {"maxClosureSize": 1}}})),
        &env(),
        FIELDS,
        &outs(),
        false,
    )
    .unwrap();
}

#[test]
fn darwin_derivations_may_declare_stdenv_host_files() {
    let mut fields = FIELDS;
    fields[2] = ("system", "aarch64-darwin");
    let check = |attrs: Value| validate(&map(attrs), &env(), fields, &outs(), true);
    let paths = ["/bin/sh", "/usr/lib/libSystem.B.dylib", "/dev/urandom"];
    check(json!({"__impureHostDeps": paths})).unwrap();
    check(json!({"__propagatedSandboxProfile": [""], "__sandboxProfile": []})).unwrap();
    for attrs in [
        json!({"__impureHostDeps": ["/bin/sh", "/usr/bin/xcrun"]}),
        json!({"__impureHostDeps": "/bin/sh"}),
        json!({"__impureHostDeps": [1]}),
        json!({"__propagatedImpureHostDeps": ["/bin/sh"]}),
        json!({"__propagatedSandboxProfile": ["", "(allow default)"]}),
        json!({"__sandboxProfile": [null]}),
    ] {
        assert!(
            matches!(check(attrs.clone()), Err(Unsupported(_))),
            "{attrs}"
        );
    }
}

const DEV: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-out-dev";

#[test]
fn several_outputs_are_declared_once_and_checked_by_name() {
    let outputs = BTreeMap::from([("out", OUT), ("dev", DEV)]);
    let mut env = env();
    env.insert("dev".into(), format!("{STORE}{DEV}"));
    let check = |attrs: Value| validate(&map(attrs), &env, FIELDS, &outputs, true);
    check(json!({"outputs": ["out", "dev"]})).unwrap();
    check(json!({"outputs": ["dev", "out"]})).unwrap();
    for bad in [
        json!({}),
        json!({"outputs": ["out"]}),
        json!({"outputs": ["out", "dev", "dev"]}),
        json!({"outputs": ["out", "lib"]}),
    ] {
        assert!(matches!(check(bad.clone()), Err(Invalid(_))), "{bad}");
    }
    // Every output path, and nothing else, is in the environment.
    let mut missing = env.clone();
    missing.remove("dev");
    assert!(
        validate(
            &map(json!({"outputs": ["out", "dev"]})),
            &missing,
            FIELDS,
            &outputs,
            true,
        )
        .is_err()
    );

    // An output name in a check stands for that output's path.
    let attrs = map(json!({
        "outputs": ["out", "dev"],
        "outputChecks": {
            "out": {"allowedReferences": []},
            "dev": {"allowedReferences": ["out", "dev", DEP], "disallowedRequisites": ["dev"]},
        },
    }));
    check(Value::Object(attrs.clone())).unwrap();
    let checks = OutputChecks::parse(&attrs, &outputs).unwrap();
    assert_eq!(checks.len(), 2);
    let dev = &checks["dev"];
    let paths = [OUT, DEV].map(|name| format!("{STORE}{name}"));
    assert_eq!(
        dev.allowed_references,
        Some(BTreeSet::from([
            paths[0].clone(),
            paths[1].clone(),
            DEP.to_owned()
        ]))
    );
    assert_eq!(
        dev.disallowed_requisites,
        BTreeSet::from([paths[1].clone()])
    );
    assert_eq!(checks["out"].allowed_references, Some(BTreeSet::new()));
}

fn object(path: &str, references: &[&str]) -> LocalObject {
    LocalObject {
        store_path: path.into(),
        nar_hash: String::new(),
        path: "/private".into(),
        references: references.iter().map(|r| (*r).to_owned()).collect(),
    }
}

#[test]
fn legacy_requisite_checks_exclude_the_output_itself() {
    let me = format!("{STORE}{OUT}");
    let root = object(&me, &[&me, DEP]);
    let output = StoreOutput {
        object: root.clone(),
        recipe_id: String::new(),
        dangling: Default::default(),
        runtime_closure: vec![root, object(DEP, &[])],
    };
    let check = |attr: &str, value: &str| {
        OutputChecks::parse_legacy(&BTreeMap::from([(attr.into(), value.into())]), &outs()).unwrap()
            ["out"]
            .check(&output, 0)
    };
    for path in ["out", &me] {
        check("disallowedRequisites", path).unwrap();
        assert!(matches!(
            check("disallowedRequisites", &format!("{path} {DEP}")),
            Err(BuildError::Disallowed { paths, .. }) if paths == [DEP]
        ));
        assert!(matches!(
            check("disallowedReferences", path),
            Err(BuildError::Disallowed { paths, .. }) if paths == [me.as_str()]
        ));
    }
}

#[test]
fn legacy_denylists_apply_to_every_output() {
    let me = format!("{STORE}{OUT}");
    let dev = format!("{STORE}{DEV}");
    let outputs = BTreeMap::from([("out", OUT), ("dev", DEV)]);
    let env = BTreeMap::from([
        ("disallowedReferences".to_owned(), format!("out {DEP}")),
        ("disallowedRequisites".to_owned(), format!("out dev {DEP2}")),
    ]);
    let checks = OutputChecks::parse_legacy(&env, &outputs).unwrap();
    assert_eq!(checks.len(), 2);
    for (name, own, sibling) in [("out", &me, &dev), ("dev", &dev, &me)] {
        let check = &checks[name];
        assert_eq!(
            check.disallowed_references,
            BTreeSet::from([me.clone(), DEP.to_owned()])
        );
        // Each recursive check excludes only that output itself.
        assert_eq!(
            check.disallowed_requisites,
            BTreeSet::from([sibling.clone(), DEP2.to_owned()])
        );
        let root = object(own, &[own]);
        let output = StoreOutput {
            object: root.clone(),
            recipe_id: String::new(),
            dangling: Default::default(),
            runtime_closure: vec![root],
        };
        let result = check.check(&output, 0);
        if name == "out" {
            // A direct self reference is still checked, as in Nix.
            assert!(
                matches!(result, Err(BuildError::Disallowed { paths, .. }) if paths == [me.clone()])
            );
        } else {
            result.unwrap();
        }
        // A sibling in the closure is rejected.
        let root = object(own, &[sibling]);
        let output = StoreOutput {
            object: root.clone(),
            recipe_id: String::new(),
            dangling: Default::default(),
            runtime_closure: vec![root, object(sibling, &[])],
        };
        assert!(matches!(
            check.check(&output, 0),
            Err(BuildError::Disallowed { paths, .. }) if paths.contains(sibling)
        ));
    }
}

/// The legacy allowlist cases official Nix 2.36 was probed with, for an
/// output `out` that refers to itself, to `DEP` or to `DEP2`, which in turn
/// refers to `DEP`, and for a sibling `dev`.
#[test]
fn legacy_allowlists_match_nix() {
    let me = format!("{STORE}{OUT}");
    let dev = format!("{STORE}{DEV}");
    let (me, dev) = (me.as_str(), dev.as_str());
    let outputs = BTreeMap::from([("out", OUT), ("dev", DEV)]);
    let (direct, recursive) = ("allowedReferences", "allowedRequisites");
    let both = format!("\t{DEP}\n out\r");
    for (attr, value, output, reference, rejected) in [
        (direct, "", "out", None, None),
        (direct, "", "out", Some(me), Some(me)),
        (direct, "", "out", Some(DEP), Some(DEP)),
        (direct, "out", "out", Some(me), None),
        (direct, "out", "out", Some(DEP), Some(DEP)),
        (direct, DEP, "out", Some(DEP), None),
        (direct, DEP, "out", Some(me), Some(me)),
        (direct, DEP, "out", Some(DEP2), Some(DEP2)),
        (direct, DEP2, "out", Some(DEP2), None),
        (direct, &both, "out", Some(DEP), None),
        (direct, "", "dev", Some(me), Some(me)),
        (direct, "out", "dev", Some(me), None),
        (direct, "dev", "dev", Some(me), Some(me)),
        (direct, "out", "dev", Some(dev), Some(dev)),
        (recursive, "", "out", None, None),
        (recursive, "", "out", Some(me), None),
        (recursive, "", "out", Some(DEP), Some(DEP)),
        (recursive, DEP, "out", Some(DEP), None),
        (recursive, DEP2, "out", Some(DEP2), Some(DEP)),
        (recursive, "", "dev", Some(me), Some(me)),
        (recursive, "out", "dev", Some(me), None),
        (recursive, "", "dev", Some(dev), None),
    ] {
        let env = BTreeMap::from([(attr.to_owned(), value.to_owned())]);
        let checks = OutputChecks::parse_legacy(&env, &outputs).unwrap();
        assert_eq!(checks.len(), 2);
        let own = if output == "out" { me } else { dev };
        let references: Vec<_> = reference.into_iter().collect();
        let mut closure = vec![object(own, &references)];
        if let Some(reference) = reference.filter(|path| *path != own) {
            closure.push(object(reference, &[]));
            if reference == DEP2 {
                closure.push(object(DEP, &[]));
            }
        }
        let result = checks[output].check(
            &StoreOutput {
                object: closure[0].clone(),
                recipe_id: String::new(),
                dangling: Default::default(),
                runtime_closure: closure,
            },
            0,
        );
        let case = format!("{attr}={value:?} {output} -> {reference:?}: {result:?}");
        match rejected {
            None => assert!(result.is_ok(), "{case}"),
            Some(path) => assert!(
                matches!(&result, Err(BuildError::Disallowed { output, paths })
                    if output == own && paths == &[path]),
                "{case}"
            ),
        }
    }
    let sub = format!("{DEP}/sub");
    for bad in ["bogus", "/tmp/x", &sub] {
        for attr in [direct, recursive] {
            let env = BTreeMap::from([(attr.to_owned(), bad.to_owned())]);
            assert!(matches!(
                OutputChecks::parse_legacy(&env, &outputs),
                Err(BuildError::Invalid(_))
            ));
        }
    }
    // An allowlist and a denylist both apply, and an unset list never does.
    let env = BTreeMap::from([
        (direct.to_owned(), DEP.to_owned()),
        ("disallowedReferences".to_owned(), DEP.to_owned()),
    ]);
    let checks = OutputChecks::parse_legacy(&env, &outputs).unwrap();
    assert_eq!(checks["out"].allowed_requisites, None);
    assert!(
        checks["out"]
            .check_paths(me, 0, &BTreeSet::from([DEP.into()]), &BTreeSet::new())
            .is_err()
    );
    for attr in ["disallowedReferences", "disallowedRequisites"] {
        let env = BTreeMap::from([(attr.to_owned(), String::new())]);
        assert!(
            OutputChecks::parse_legacy(&env, &outputs)
                .unwrap()
                .is_empty()
        );
    }
}

/// The cases official Nix 2.36 was probed with: which output checks fail
/// for an output that refers to itself, to `DEP` or to `DEP2`, which in turn
/// refers to `DEP`.
#[test]
fn output_checks_match_nix() {
    let me = format!("{STORE}{OUT}");
    let output = |references: &[&str]| {
        let mut closure = vec![object(&me, references)];
        for reference in references {
            match *reference {
                DEP => closure.push(object(DEP, &[])),
                DEP2 => closure.extend([object(DEP2, &[DEP]), object(DEP, &[])]),
                _ => {}
            }
        }
        StoreOutput {
            object: closure[0].clone(),
            recipe_id: String::new(),
            dangling: Default::default(),
            runtime_closure: closure,
        }
    };
    let me = me.as_str();
    for (checks, references, rejected) in [
        (json!({"allowedReferences": []}), vec![me], vec![me]),
        (json!({"allowedReferences": ["out"]}), vec![me], vec![]),
        (
            json!({"allowedReferences": [], "ignoreSelfRefs": true}),
            vec![me],
            vec![me],
        ),
        (json!({"allowedRequisites": []}), vec![], vec![me]),
        (json!({"allowedRequisites": [DEP]}), vec![DEP], vec![me]),
        (
            json!({"allowedRequisites": [DEP, "out"]}),
            vec![DEP],
            vec![],
        ),
        (json!({"disallowedReferences": [DEP]}), vec![DEP], vec![DEP]),
        (
            json!({"disallowedRequisites": [DEP]}),
            vec![DEP2],
            vec![DEP],
        ),
        (json!({"disallowedReferences": [DEP]}), vec![DEP2], vec![]),
        (
            json!({"allowedRequisites": [DEP2]}),
            vec![DEP2],
            vec![me, DEP],
        ),
        (json!({"disallowedRequisites": ["out"]}), vec![], vec![me]),
        (json!({"disallowedReferences": ["out"]}), vec![me], vec![me]),
        (json!({"allowedReferences": [DEP2]}), vec![DEP], vec![DEP]),
        (json!({"foo": 1}), vec![DEP], vec![]),
    ] {
        let attrs = map(json!({"outputChecks": {"out": checks}}));
        let parsed = OutputChecks::parse(&attrs, &outs())
            .unwrap()
            .remove("out")
            .unwrap();
        let result = parsed.check(&output(&references), 0);
        match result {
            Ok(()) => assert!(rejected.is_empty(), "{checks} accepted"),
            Err(BuildError::Disallowed { output, paths }) => {
                assert_eq!(output, me);
                assert_eq!(paths, rejected, "{checks}");
            }
            Err(e) => panic!("{checks}: {e}"),
        }
    }
    let attrs = map(json!({"outputChecks": {"out": {"maxSize": 100}}}));
    let parsed = OutputChecks::parse(&attrs, &outs())
        .unwrap()
        .remove("out")
        .unwrap();
    parsed.check(&output(&[]), 100).unwrap();
    assert!(matches!(
        parsed.check(&output(&[]), 101),
        Err(BuildError::TooLarge {
            size: 101,
            limit: 100,
            ..
        })
    ));
    // A Nix float with no fraction is the same limit.
    let float = map(json!({"outputChecks": {"out": {"maxSize": 100.0}}}));
    assert_eq!(OutputChecks::parse(&float, &outs()).unwrap()["out"], parsed);
    assert!(
        OutputChecks::parse(&Map::new(), &outs())
            .unwrap()
            .is_empty()
    );
}
