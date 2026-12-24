use super::*;
use serde_json::json;

const BUILT: Checks = Checks {
    outputs: true,
    fixed: false,
};
const UNBUILT: Checks = Checks {
    outputs: false,
    fixed: false,
};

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
    let check = |attrs: Value| validate(&map(attrs), &env(), FIELDS, &outs(), BUILT);
    for falsy in [
        json!({"requiredSystemFeatures": [], "passAsFile": null, "__darwinAllowLocalNetworking": false}),
        json!({"requiredSystemFeatures": ["big-parallel", "benchmark", "nixos-test", "big-parallel"]}),
        json!({"__noChroot": false}),
        json!({"__combine": true, "__formatsOf": "pdftex"}),
        json!({"__EGL_VENDOR_LIBRARY_DIRS": "/share", "__CRANE_EXPORT_HOST_CC": "cc"}),
        json!({"__structuredArgs": true, "__structuredAttres": true}),
        json!({"__darwinAlowLocalNetworking": true}),
        json!({"exportReferencesGraph": {}, "unsafeDiscardReferences": {}, "impureEnvVars": []}),
        // Without effect if the output is not fixed, as in Nix.
        json!({"impureEnvVars": ["HOME", "https_proxy"]}),
        json!({"name": "out", "system": "x86_64-linux", "outputs": ["out"]}),
        json!({"exportReferencesGraph": {"graph": [DEP, [DEP2]], "outputChecks": []}}),
        // Not a set, so Nix exports nothing.
        json!({"exportReferencesGraph": ["graph", DEP]}),
        // Without effect under structured attributes, as in Nix.
        json!({"allowedReferences": [], "maxSize": 1, "env": {"FOO": "bar"}}),
        // A Nix 2.36 probe: no .attr-text file and no textPath, and both
        // stay ordinary attributes. nixpkgs' cargo vendor sets this.
        json!({"passAsFile": ["text"], "text": "hello"}),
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
        (
            json!({"requiredSystemFeatures": ["big-parallel", "kvm"]}),
            true,
        ),
        (json!({"requiredSystemFeatures": ["uid-range"]}), true),
        (json!({"requiredSystemFeatures": ["recursive-nix"]}), true),
        (
            json!({"requiredSystemFeatures": ["gccarch-x86-64-v3"]}),
            true,
        ),
        (json!({"requiredSystemFeatures": ["Big-Parallel"]}), true),
        // One name each: Nix splits only the variable.
        (
            json!({"requiredSystemFeatures": ["big-parallel benchmark"]}),
            true,
        ),
        (json!({"requiredSystemFeatures": [""]}), true),
        // Nix 2.36 cannot even evaluate these.
        (json!({"requiredSystemFeatures": "big-parallel"}), false),
        (json!({"requiredSystemFeatures": null}), false),
        (
            json!({"requiredSystemFeatures": ["big-parallel", 1]}),
            false,
        ),
        (json!({"requiredSystemFeatures": [["big-parallel"]]}), false),
        (json!({"unsafeDiscardReferences": {"out": true}}), true),
        // Nix 2.36 cannot evaluate the first two either.
        (json!({"impureEnvVars": "HOME"}), false),
        (json!({"impureEnvVars": {"a": "HOME"}}), false),
        (json!({"impureEnvVars": ["HOME", 1]}), false),
        (json!({"outputHash": "sha256-x"}), true),
        (json!({"__noChroot": true}), true),
        (json!({"__combined": true}), true),
        (json!({"__CRANE_HOST_CC": "cc"}), true),
        (json!({"__EGL_VENDOR_LIBRARY": "/share"}), true),
        (json!({"__darwinAllowLocalNetworking": true}), true),
        (json!({"__impureHostDeps": ["/bin/sh"]}), true),
        // The declared outputs must be the derivation's.
        (json!({"outputs": ["out", "dev"]}), false),
        (json!({"outputs": ["out", "out"]}), false),
        (json!({"outputs": "out"}), false),
        (json!({"name": "other"}), false),
        (json!({"builder": 1}), false),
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
    assert!(validate(&Map::new(), &extra, FIELDS, &outs(), BUILT).is_err());
    assert!(validate(&Map::new(), &BTreeMap::new(), FIELDS, &outs(), BUILT).is_err());
    // Unbuilt dev-shell roots skip outputChecks, matching legacy check_outputs.
    validate(
        &map(json!({"outputChecks": {"out": {"maxClosureSize": 1}}})),
        &env(),
        FIELDS,
        &outs(),
        UNBUILT,
    )
    .unwrap();
}

#[test]
fn darwin_derivations_may_declare_stdenv_host_files() {
    let mut fields = FIELDS;
    fields[2] = ("system", "aarch64-darwin");
    let check = |attrs: Value| validate(&map(attrs), &env(), fields, &outs(), BUILT);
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
    let check = |attrs: Value| validate(&map(attrs), &env, FIELDS, &outputs, BUILT);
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
            BUILT,
        )
        .is_err()
    );
}
