use super::*;
use crate::LocalObject;
use serde_json::json;

const OUT: &str = "cccccccccccccccccccccccccccccccc-out";
const DEP: &str = "/nix/store/dddddddddddddddddddddddddddddddd-dep";
const DEP2: &str = "/nix/store/ffffffffffffffffffffffffffffffff-dep2";

fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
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
    ] {
        let mut attrs = map(serde_json::from_str(json).unwrap());
        let out = attrs["outputs"]["out"].as_str().unwrap()[STORE.len()..].to_owned();
        attrs.insert("outputs".into(), json!(["out"]));
        let (written_json, written_sh) = files(&attrs, &out);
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
    let check = |attrs: Value| validate(&map(attrs), &env(), FIELDS, OUT);
    for falsy in [
        json!({"requiredSystemFeatures": [], "passAsFile": null, "__darwinAllowLocalNetworking": false}),
        json!({"exportReferencesGraph": {}, "unsafeDiscardReferences": {}, "impureEnvVars": []}),
        json!({"name": "out", "system": "x86_64-linux", "outputs": ["out"]}),
        // Without effect under structured attributes, as in Nix.
        json!({"allowedReferences": [], "maxSize": 1, "env": {"FOO": "bar"}}),
        json!({"outputChecks": {"dev": {"maxClosureSize": 1}}}),
        json!({"outputChecks": {"dev": {"allowedReferences": []}}}),
        // Nix 2.36 accepts these for an output the derivation lacks.
        json!({"outputChecks": {"dev": {"allowedReferences": ["bogus"], "maxClosureSize": -1, "ignoreSelfRefs": "x"}}}),
    ] {
        check(falsy.clone()).unwrap_or_else(|e| panic!("{falsy}: {e}"));
    }
    for (attrs, unsupported) in [
        (json!({"exportReferencesGraph": {"graph": DEP}}), true),
        (json!({"requiredSystemFeatures": ["kvm"]}), true),
        (json!({"passAsFile": ["text"]}), true),
        (json!({"unsafeDiscardReferences": {"out": true}}), true),
        (json!({"impureEnvVars": ["HOME"]}), true),
        (json!({"outputHash": "sha256-x"}), true),
        (json!({"__noChroot": true}), true),
        (json!({"__impureHostDeps": ["/bin/sh"]}), true),
        (json!({"outputs": ["out", "dev"]}), true),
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
    assert!(validate(&Map::new(), &extra, FIELDS, OUT).is_err());
    assert!(validate(&Map::new(), &BTreeMap::new(), FIELDS, OUT).is_err());
}

fn object(path: &str, references: &[&str]) -> LocalObject {
    LocalObject {
        store_path: path.into(),
        nar_hash: String::new(),
        path: "/private".into(),
        references: references.iter().map(|r| (*r).to_owned()).collect(),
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
        let parsed = OutputChecks::parse(&attrs, OUT).unwrap().unwrap();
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
    let parsed = OutputChecks::parse(&attrs, OUT).unwrap().unwrap();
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
    assert_eq!(OutputChecks::parse(&float, OUT).unwrap().unwrap(), parsed);
    assert_eq!(OutputChecks::parse(&Map::new(), OUT).unwrap(), None);
}
