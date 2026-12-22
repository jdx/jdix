//! What a builder gets from its derivation: variables, arguments and files.
use super::*;
use crate::derivation::host_system;

const BUSYBOX: &str = "/nix/store/n8dj8jab4w99bi3yh19mg8xzdgqgvw1f-busybox-1.37.0";

const DEFAULTS: [(&str, &str); 6] = [
    ("PATH", "/path-not-set"),
    ("HOME", "/homeless-shelter"),
    ("NIX_STORE", "/nix/store"),
    ("NIX_BUILD_CORES", "1"),
    ("NIX_LOG_FD", "2"),
    ("TERM", "xterm-256color"),
];
const BUILD_DIRECTORY: [&str; 6] = ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"];

fn strings(value: &Value) -> BTreeMap<String, String> {
    serde_json::from_value(value.clone()).unwrap()
}

/// Plan one derivation with BusyBox as its only input.
fn prepare_as(build: &Value, built: bool) -> Result<StorePlan, BuildError> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join("busybox");
    fs::create_dir(&path).unwrap();
    let object = LocalObject {
        store_path: BUSYBOX.into(),
        nar_hash: nix32(&Sha256::digest("busybox").into()),
        path,
        references: Default::default(),
    };
    let outputs: serde_json::Map<_, _> = strings(&build["outputs"])
        .into_iter()
        .map(|(name, path)| (name, json!({ "path": &path[STORE.len()..] })))
        .collect();
    let mut drv = json!({
        "version": 4,
        "name": "probe",
        "system": host_system(),
        "builder": build["builder"],
        "args": build["args"],
        "env": build["env"],
        "inputs": { "srcs": [&BUSYBOX[STORE.len()..]], "drvs": {} },
        "outputs": outputs,
    });
    if let Some(attrs) = build.get("attrs") {
        drv["structuredAttrs"] = attrs.clone();
    }
    let drv: Derivation = serde_json::from_value(drv).unwrap();
    let context = Context {
        builds: &root,
        pool: &Pool::new(&[object]).unwrap(),
        sandbox_paths: &BTreeMap::new(),
        sandboxed: true,
        cores: None,
    };
    let source = Input::Source(BUSYBOX[STORE.len()..].into());
    let bindings = BTreeMap::from([(source, BUSYBOX.into())]);
    if built {
        StorePlan::prepare(&drv, b"probe", &context, &bindings)
    } else {
        StorePlan::prepare_unbuilt(&drv, b"probe", &context, &bindings)
    }
}

fn prepare(build: &Value) -> Result<StorePlan, BuildError> {
    prepare_as(build, true)
}

/// A derivation `probe` with outputs `out` and `dev`, and these variables.
fn probe(env: Value) -> Value {
    json!({
        "builder": format!("{BUSYBOX}/bin/busybox"),
        "args": [],
        "env": env,
        "outputs": { "out": PROBE, "dev": PROBE_DEV },
    })
}
const PROBE: &str = "/nix/store/77777777777777777777777777777777-probe";
const PROBE_DEV: &str = "/nix/store/88888888888888888888888888888888-probe-dev";

#[test]
fn placeholders_are_the_hash_of_the_output_name() {
    for (output, text) in [
        (
            "out",
            "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9",
        ),
        (
            "dev",
            "/02qcpld1y6xhs5gz9bchpxaw0xdhmsp5dv88lh25r2ss44kh8dxz",
        ),
        ("", "/171rf4jhx57xqz3p7swniwkig249cif71pa08p80mgaf0mqz5bmr"),
    ] {
        assert_eq!(placeholder(output), text);
    }
}

/// The variables of a plan without those that every build gets.
fn variables(plan: &StorePlan) -> BTreeMap<&str, &str> {
    let mut env: BTreeMap<_, _> = plan
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let directories = BUILD_DIRECTORY.map(|name| (name, "/build"));
    for (name, value) in DEFAULTS.into_iter().chain(directories) {
        assert_eq!(env.remove(name), Some(value), "{name}");
    }
    env
}

const FILE_OF_A: &str = ".attr-1fs8xspqaxw0p5r4wz0lz3pqd9sdvhirmcriqbxcmg8vr89835ya";
const FILE_OF_B: &str = ".attr-1780kkasxvkkrd52rm4801xbv2rln7hn8ragi4rlln9r00bfh8ry";
const FILE_OF_C: &str = ".attr-1ipgbaia2rbjk6a1694x0ai96cx5hml3bdgmxijy4yjhm41jqz9f";
const FILE_OF_A_PATH: &str = ".attr-03a99ax8mi7pv2lwjdc4ww2mv1lkqsx3qk3v61sb0d0jdp4nf4ab";

#[test]
fn placeholders_are_replaced_wherever_they_stand_in_a_text() {
    let (out, dev, unknown) = (placeholder("out"), placeholder("dev"), placeholder("nope"));
    let texts = [
        (out.clone(), PROBE.to_owned()),
        (
            format!("--prefix={out}/lib"),
            format!("--prefix={PROBE}/lib"),
        ),
        (format!("x{out}y"), format!("x{PROBE}y")),
        (
            format!("{out}{dev}{out}"),
            format!("{PROBE}{PROBE_DEV}{PROBE}"),
        ),
        // Not an output of this derivation.
        (format!("{unknown} {dev}"), format!("{unknown} {PROBE_DEV}")),
        // The leading slash belongs to the placeholder.
        (out[1..].to_owned(), out[1..].to_owned()),
    ];
    for (written, seen) in texts {
        let mut build = probe(json!({ "value": written }));
        build["args"] = json!(["-c", written]);
        let plan = prepare(&build).unwrap();
        assert_eq!(plan.args, ["-c", &seen]);
        assert_eq!(variables(&plan), BTreeMap::from([("value", &*seen)]));
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS refuses placeholders in variable names"
)]
fn placeholders_are_replaced_in_variable_names() {
    let (out, dev, unknown) = (placeholder("out"), placeholder("dev"), placeholder("nope"));
    let plan = prepare(&probe(json!({
        (out.clone()): "whole",
        (format!("x{dev}y")): "inside",
        (unknown.clone()): "kept",
    })))
    .unwrap();
    assert_eq!(
        variables(&plan),
        BTreeMap::from([
            (PROBE, "whole"),
            (&*format!("x{PROBE_DEV}y"), "inside"),
            (&*unknown, "kept"),
        ])
    );

    // The list selects names as written, and the file is named after them.
    let plan = prepare(&probe(json!({ (out.clone()): dev, "passAsFile": out }))).unwrap();
    let file = ".attr-0manff84r17xl75xbcpa36j0dral3h9ljq7h8zvv16xj1pikzj3y";
    assert_eq!(plan.build_files, [(file.to_owned(), PROBE_DEV.to_owned())]);
    assert_eq!(
        variables(&plan),
        BTreeMap::from([
            (&*format!("{PROBE}Path"), &*format!("/build/{file}")),
            ("passAsFile", PROBE),
        ])
    );
}

#[test]
fn pass_as_file_is_split_at_spaces_tabs_and_line_ends() {
    let list = "\n a \t\t b\r\r\n c \n";
    let plan = prepare(&probe(json!({
        "a": "A", "b": "B", "c": "C", "d": "D", "passAsFile": list,
    })))
    .unwrap();
    let files: BTreeMap<_, _> = plan.build_files.iter().cloned().collect();
    assert_eq!(
        json!(files),
        json!({ (FILE_OF_A): "A", (FILE_OF_B): "B", (FILE_OF_C): "C" })
    );
    assert_eq!(
        variables(&plan),
        BTreeMap::from([
            ("aPath", &*format!("/build/{FILE_OF_A}")),
            ("bPath", &*format!("/build/{FILE_OF_B}")),
            ("cPath", &*format!("/build/{FILE_OF_C}")),
            ("d", "D"),
            ("passAsFile", list),
        ])
    );

    // Any other character is part of a name.
    for list in ["a\u{c}b", "a\u{b}b", "a\u{a0}b", "a,b", "a;b"] {
        let env = json!({ "a": "A", "b": "B", (list): "whole", "passAsFile": list });
        let plan = prepare(&probe(env)).unwrap();
        let [(_, contents)] = &plan.build_files[..] else {
            panic!("{list:?}");
        };
        assert_eq!(contents, "whole", "{list:?}");
        assert!(plan.env.contains_key(&format!("{list}Path")), "{list:?}");
    }
}

#[test]
fn unknown_and_repeated_names_in_pass_as_file_change_nothing() {
    let list = "a nope A b a a args";
    let plan = prepare(&probe(json!({ "a": "1", "b": "2", "passAsFile": list }))).unwrap();
    assert_eq!(plan.build_files.len(), 2);
    let files: BTreeMap<_, _> = plan.build_files.iter().cloned().collect();
    assert_eq!(json!(files), json!({ (FILE_OF_A): "1", (FILE_OF_B): "2" }));
    assert_eq!(
        variables(&plan),
        BTreeMap::from([
            ("aPath", &*format!("/build/{FILE_OF_A}")),
            ("bPath", &*format!("/build/{FILE_OF_B}")),
            ("passAsFile", list),
        ])
    );
}

#[test]
fn a_path_variable_of_the_derivation_wins_unless_it_is_passed_as_a_file() {
    let file_of_a = format!("/build/{FILE_OF_A}");
    let file_of_a_path = format!("/build/{FILE_OF_A_PATH}");
    let plan = |list: &str| {
        prepare(&probe(
            json!({ "a": "A", "aPath": "mine", "passAsFile": list }),
        ))
        .unwrap()
    };

    let own = plan("a");
    assert_eq!(own.build_files, [(FILE_OF_A.into(), "A".into())]);
    assert_eq!(
        variables(&own),
        BTreeMap::from([("aPath", "mine"), ("passAsFile", "a")])
    );

    for list in ["a aPath", "aPath a"] {
        let both = plan(list);
        let files: BTreeMap<_, _> = both.build_files.iter().cloned().collect();
        assert_eq!(
            json!(files),
            json!({ (FILE_OF_A): "A", (FILE_OF_A_PATH): "mine" })
        );
        assert_eq!(
            variables(&both),
            BTreeMap::from([
                ("aPath", &*file_of_a),
                ("aPathPath", &*file_of_a_path),
                ("passAsFile", list),
            ])
        );
    }

    let only = plan("aPath");
    assert_eq!(only.build_files, [(FILE_OF_A_PATH.into(), "mine".into())]);
    assert_eq!(
        variables(&only),
        BTreeMap::from([
            ("a", "A"),
            ("aPathPath", &*file_of_a_path),
            ("passAsFile", "aPath"),
        ])
    );
}

/// Keys are sorted as written. Two that become equal both stay in the files.
#[test]
fn structured_attributes_have_placeholders_in_keys_and_values() {
    let (out, dev, unknown) = (placeholder("out"), placeholder("dev"), placeholder("nope"));
    let mut build = probe(json!({ "out": PROBE, "dev": PROBE_DEV }));
    build["attrs"] = json!({
        (out.clone()): "top",
        "keys": { (out.clone()): "from placeholder", "/5": 1, (PROBE): "literal" },
        "list": [dev, format!("x{out}y"), unknown],
        "outputs": ["out", "dev"],
    });
    let plan = prepare(&build).unwrap();
    let files: BTreeMap<_, _> = plan.build_files.iter().cloned().collect();
    assert_eq!(files.len(), 2);
    assert_eq!(
        files[".attrs.json"],
        [
            &*format!(r#"{{"{PROBE}":"top","#),
            &format!(r#""keys":{{"{PROBE}":"from placeholder","/5":1,"{PROBE}":"literal"}},"#),
            &format!(r#""list":["{PROBE_DEV}","x{PROBE}y","{unknown}"],"#),
            &format!(r#""outputs":{{"dev":"{PROBE_DEV}","out":"{PROBE}"}}}}"#),
        ]
        .concat()
    );
    // The first attribute has no name that a shell accepts.
    assert_eq!(
        files[".attrs.sh"],
        [
            &*format!(
                "declare -A keys=(['{PROBE}']='from placeholder' ['/5']=1 ['{PROBE}']='literal' )\n"
            ),
            &format!("declare -a list=('{PROBE_DEV}' 'x{PROBE}y' '{unknown}' )\n"),
            &format!("declare -A outputs=(['dev']='{PROBE_DEV}' ['out']='{PROBE}' )\n"),
        ]
        .concat()
    );
    assert_eq!(
        variables(&plan),
        BTreeMap::from([
            ("NIX_ATTRS_JSON_FILE", "/build/.attrs.json"),
            ("NIX_ATTRS_SH_FILE", "/build/.attrs.sh"),
        ])
    );
}

/// Neither variable may win, and a map cannot hold both.
#[test]
fn variables_whose_names_become_equal_are_refused() {
    let out = placeholder("out");
    let own_path = format!("{PROBE}Path");
    for env in [
        json!({ (out.clone()): "from placeholder", (PROBE): "literal" }),
        // The path of a file against a variable of the derivation.
        json!({ (out.clone()): "x", (own_path): "mine", "passAsFile": out }),
        // The paths of two files.
        json!({ (out.clone()): "x", (PROBE): "y", "passAsFile": format!("{out} {PROBE}") }),
    ] {
        let result = prepare(&probe(env.clone()));
        assert!(matches!(result, Err(BuildError::Unsupported(_))), "{env}");
    }
}

#[test]
fn the_program_is_the_one_place_a_placeholder_stays() {
    let builder = format!("{BUSYBOX}/bin{}/run", placeholder("out"));
    let mut build = probe(json!({ "builder": builder }));
    build["builder"] = json!(builder);
    let plan = prepare(&build).unwrap();
    assert_eq!(plan.builder, builder);
    assert_eq!(plan.env["builder"], format!("{BUSYBOX}/bin{PROBE}/run"));
}

#[test]
fn files_hold_the_exact_bytes_of_the_variable() {
    let long = "0123456789".repeat(50_000);
    let texts = ["x", "x\n", "\n\nx\n\n", "", "q\"\\\t\r$'\u{e9}", &long];
    for text in texts {
        let plan = prepare(&probe(json!({ "a": text, "passAsFile": "a" }))).unwrap();
        let name = ".attr-1fs8xspqaxw0p5r4wz0lz3pqd9sdvhirmcriqbxcmg8vr89835ya";
        assert_eq!(plan.build_files, [(name.to_owned(), text.to_owned())]);
        assert_eq!(plan.env["aPath"], format!("/build/{name}"));
        assert!(!plan.env.contains_key("a"));
    }
}

#[test]
fn only_paths_jdix_sets_move_with_the_build_directory() {
    let plan = prepare(&probe(json!({
        "own": "/build/x",
        "a": "A",
        "aPath": "/build/mine",
        "b": "B",
        "passAsFile": "a b",
    })))
    .unwrap();
    assert_eq!(plan.env["own"], "/build/x");
    // The derivation's own `aPath` wins, although `a` still gets its file.
    assert_eq!(plan.env["aPath"], "/build/mine");
    assert_eq!(plan.build_files.len(), 2);
    let paths = BUILD_DIRECTORY.into_iter().chain(["bPath"]);
    assert_eq!(plan.build_paths, paths.map(str::to_owned).collect());
}

#[test]
fn undeclared_store_paths_reach_the_builder_as_text() {
    let text = "/nix/store/99999999999999999999999999999999-elsewhere/x";
    let mut build = probe(json!({ "literal": text, "file": text, "passAsFile": "file" }));
    build["args"] = json!([text]);
    let plan = prepare(&build).unwrap();
    assert_eq!(plan.env["literal"], text);
    assert_eq!(plan.args, [text]);
    assert_eq!(plan.build_files[0].1, text);
    let mounted: Vec<_> = plan.closure.keys().collect();
    assert_eq!(mounted, [&BUSYBOX[STORE.len()..]]);

    let mut build = probe(json!({ "out": PROBE, "dev": PROBE_DEV }));
    build["attrs"] = json!({ "outputs": ["out", "dev"], "literal": [text] });
    let plan = prepare(&build).unwrap();
    for (_, file) in &plan.build_files {
        assert!(file.contains(text), "{file}");
    }
    assert_eq!(plan.closure.len(), 1);

    // The program must be mounted, so neither such a path nor an output will do.
    for builder in [text.to_owned(), format!("{PROBE}/run"), placeholder("out")] {
        let mut build = probe(json!({}));
        build["builder"] = json!(builder);
        assert!(
            matches!(prepare(&build), Err(BuildError::Invalid(m)) if m.contains("outside the closure")),
            "{builder}"
        );
    }
}

#[test]
fn the_recipe_covers_the_derivation_as_written() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let plan = |message: String| {
        let mut doc = document();
        let drvs = doc["derivations"].as_object_mut().unwrap();
        drvs.retain(|name, _| name == SEED);
        drvs[SEED]["env"]["message"] = json!(message);
        let mut seen = None;
        BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), SEED, &builds, &inputs)
            .unwrap()
            .run(&mut BuildCache::default(), None, |plan: StorePlan| {
                seen = Some((plan.recipe_id().to_owned(), plan.env["message"].clone()));
                Err(BuildError::Invalid("not executed".into()))
            })
            .unwrap_err();
        seen.unwrap()
    };
    let (written, resolved) = plan(placeholder("out"));
    let (literal, same) = plan(resolved.clone());
    assert_eq!(resolved, same);
    assert_ne!(written, literal);
}

#[test]
fn names_a_builder_could_not_be_given_are_refused() {
    // `=` is valid in a store name but ends the name of a variable.
    let mut build = probe(json!({ (placeholder("out")): "x" }));
    build["outputs"]["out"] = json!("/nix/store/77777777777777777777777777777777-a=b");
    assert!(matches!(prepare(&build), Err(BuildError::Unsupported(_))));
    // A development shell moves its outputs, but only in values.
    let named = probe(json!({ (placeholder("out")): "x" }));
    assert!(matches!(
        prepare_as(&named, false),
        Err(BuildError::Unsupported(m)) if m.contains("variable name")
    ));
    prepare_as(&probe(json!({ "x": placeholder("out") })), false).unwrap();
}

#[test]
fn a_graph_refuses_variable_names_before_anything_is_built() {
    let tmp = tempfile::tempdir().unwrap();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap(), b"not executed");
    let mut doc = document();
    let drvs = doc["derivations"].as_object_mut().unwrap();
    drvs.retain(|name, _| name == SEED || name == LEFT);
    let left = drvs[LEFT]["outputs"]["out"]["path"].clone();
    let left = left.as_str().unwrap();
    // `seed` is fine and would be built first.
    let graph = |names: [&str; 2]| {
        let mut doc = doc.clone();
        for name in names {
            doc["derivations"][LEFT]["env"][name] = json!("x");
        }
        BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), LEFT, &builds, &inputs)
    };
    let placeholder = placeholder("out");
    let refused = graph([&placeholder, &format!("{STORE}{left}")]);
    assert!(matches!(refused, Err(BuildError::Unsupported(m)) if m.contains("same name")));
    graph([&placeholder, left]).unwrap();
}
