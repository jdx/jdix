//! A structured-attributes build in Bubblewrap: the builder's environment,
//! `.attrs.json` and `.attrs.sh`, and the output checks.
#![cfg(target_os = "linux")]

use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Input, LocalObject, StoreInputs, StoreOutput,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

#[path = "support/child.rs"]
mod child;

const BUSYBOX: &str = "/nix/store/11111111111111111111111111111111-busybox";
const DATA: &str = "/nix/store/33333333333333333333333333333333-data";
const DRV: &str = "44444444444444444444444444444444-structured.drv";
const OUT: &str = "/nix/store/55555555555555555555555555555555-structured";
const BUSYBOX_DRV: &str = "66666666666666666666666666666666-busybox.drv";
const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

/// `builtins.placeholder "out"` in official Nix 2.36.
const OUT_PLACEHOLDER: &str = "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9";

/// `out` is not in the environment, so the script uses the placeholder.
const SCRIPT: &str = r#"
bin=/nix/store/11111111111111111111111111111111-busybox/bin
out=/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9
$bin/mkdir "$out"
$bin/env > "$out/env"
$bin/cat "$NIX_ATTRS_JSON_FILE" > "$out/attrs.json"
$bin/cat "$NIX_ATTRS_SH_FILE" > "$out/attrs.sh"
$bin/stat -c '%a %n' /build/.attrs.json /build/.attrs.sh > "$out/modes"
echo "$DATA_REF" > "$out/data"
"#;

fn inputs(objects: &Path, shell: &[u8]) -> StoreInputs {
    let busybox = objects.join(&BUSYBOX[11..]);
    fs::create_dir_all(busybox.join("bin")).unwrap();
    fs::write(busybox.join("bin/sh"), shell).unwrap();
    fs::set_permissions(busybox.join("bin/sh"), fs::Permissions::from_mode(0o555)).unwrap();
    for applet in ["mkdir", "env", "cat", "stat"] {
        symlink("sh", busybox.join("bin").join(applet)).unwrap();
    }
    let data = objects.join(&DATA[11..]);
    fs::create_dir(&data).unwrap();
    fs::write(data.join("value"), "42\n").unwrap();
    let object = |store_path: &str, path| LocalObject {
        store_path: store_path.into(),
        nar_hash: HASH.into(),
        path,
        references: Default::default(),
    };
    StoreInputs {
        objects: vec![object(BUSYBOX, busybox), object(DATA, data)],
        bindings: BTreeMap::from([
            (Input::Source(DATA[11..].into()), DATA.into()),
            (
                Input::Output {
                    drv: BUSYBOX_DRV.into(),
                    output: "out".into(),
                },
                BUSYBOX.into(),
            ),
        ]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    }
}

fn document(checks: Value) -> Value {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let builder = format!("{BUSYBOX}/bin/sh");
    json!({
        "version": 4,
        "derivations": {
            DRV: {
                "version": 4,
                "name": "structured",
                "system": system,
                "builder": builder,
                "args": ["-c", SCRIPT],
                "env": { "out": OUT },
                "inputs": {
                    "srcs": [&DATA[11..]],
                    "drvs": { BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }
                },
                "outputs": { "out": { "path": &OUT[11..] } },
                "structuredAttrs": {
                    "builder": builder,
                    "name": "structured",
                    "system": system,
                    "outputs": ["out"],
                    "env": { "DATA_REF": DATA },
                    "DATA_REF": DATA,
                    "prefix": { (format!("{OUT_PLACEHOLDER}/bin")): format!("-L{OUT_PLACEHOLDER}/lib") },
                    "flags": ["-O2", "it's"],
                    "hardening": { "format": true, "pie": false },
                    "count": 3,
                    "nested": { "a": { "b": 1 } },
                    "outputChecks": { "out": checks },
                }
            }
        }
    })
}

fn build(builds: &Path, inputs: &StoreInputs, checks: Value) -> Result<StoreOutput, BuildError> {
    let json = serde_json::to_vec(&document(checks)).unwrap();
    let mut outputs = BuildGraph::from_json(&json, DRV, builds, inputs)?
        .execute_trusted(&mut BuildCache::default())?;
    Ok(outputs.remove("out").unwrap())
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builds_with_structured_attributes_like_nix() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();

    let allowed = json!({"allowedReferences": [BUSYBOX, DATA, "out"]});
    let output = build(&builds, &inputs, allowed.clone()).unwrap();
    let read = |relative: &str| fs::read_to_string(output.object.path.join(relative)).unwrap();
    // No attribute, not even `out` or `env`, reaches the environment.
    let mut env: Vec<_> = read("env").lines().map(str::to_owned).collect();
    env.sort();
    assert_eq!(
        env,
        [
            "HOME=/homeless-shelter",
            "NIX_ATTRS_JSON_FILE=/build/.attrs.json",
            "NIX_ATTRS_SH_FILE=/build/.attrs.sh",
            "NIX_BUILD_CORES=1",
            "NIX_BUILD_TOP=/build",
            "NIX_LOG_FD=2",
            "NIX_STORE=/nix/store",
            "PATH=/path-not-set",
            "PWD=/build",
            "SHLVL=1",
            "TEMP=/build",
            "TEMPDIR=/build",
            "TERM=xterm-256color",
            "TMP=/build",
            "TMPDIR=/build",
        ]
    );
    assert_eq!(read("data"), "\n");
    let system = format!("{}-linux", std::env::consts::ARCH);
    assert_eq!(
        read("attrs.json"),
        format!(
            r#"{{"DATA_REF":"{DATA}","builder":"{BUSYBOX}/bin/sh","count":3,"env":{{"DATA_REF":"{DATA}"}},"flags":["-O2","it's"],"hardening":{{"format":true,"pie":false}},"name":"structured","nested":{{"a":{{"b":1}}}},"outputChecks":{{"out":{{"allowedReferences":["{BUSYBOX}","{DATA}","out"]}}}},"outputs":{{"out":"{OUT}"}},"prefix":{{"{OUT}/bin":"-L{OUT}/lib"}},"system":"{system}"}}"#
        )
    );
    assert_eq!(
        read("attrs.sh"),
        format!(
            "declare DATA_REF='{DATA}'\n\
             declare builder='{BUSYBOX}/bin/sh'\n\
             declare count=3\n\
             declare -A env=(['DATA_REF']='{DATA}' )\n\
             declare -a flags=('-O2' 'it'\\''s' )\n\
             declare -A hardening=(['format']=1 ['pie']= )\n\
             declare name='structured'\n\
             declare -A outputs=(['out']='{OUT}' )\n\
             declare -A prefix=(['{OUT}/bin']='-L{OUT}/lib' )\n\
             declare system='{system}'\n"
        )
    );
    assert_eq!(
        read("modes"),
        "644 /build/.attrs.json\n644 /build/.attrs.sh\n"
    );
    // The copied attributes name the builder, the data and the output.
    let references: Vec<_> = output.object.references.iter().collect();
    assert_eq!(references, [BUSYBOX, DATA, OUT]);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn output_checks_are_enforced_like_nix() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let run = |checks: Value| build(&builds, &inputs, checks);

    // Unlike in an ordinary derivation, the output is its own requisite.
    run(json!({
        "allowedRequisites": [BUSYBOX, DATA, "out"],
        "disallowedReferences": [],
        "maxSize": 1_000_000,
    }))
    .unwrap();
    for (checks, expected) in [
        (json!({"allowedReferences": ["out", BUSYBOX]}), [DATA]),
        (json!({"allowedRequisites": [BUSYBOX, DATA]}), [OUT]),
        (json!({"disallowedReferences": ["out"]}), [OUT]),
        (json!({"disallowedRequisites": [DATA]}), [DATA]),
    ] {
        match run(checks.clone()) {
            Err(BuildError::Disallowed { output, paths }) => {
                assert_eq!(output, OUT);
                assert_eq!(paths, expected, "{checks}");
            }
            other => panic!("{checks}: {other:?}"),
        }
    }
    match run(json!({"maxSize": 1})) {
        Err(BuildError::TooLarge {
            output,
            size,
            limit,
        }) => {
            assert_eq!((output.as_str(), limit), (OUT, 1));
            assert!(size > limit);
        }
        other => panic!("{other:?}"),
    }

    // These fail while planning, before the builder runs.
    let plan = |checks: Value| {
        let json = serde_json::to_vec(&document(checks)).unwrap();
        BuildGraph::from_json(&json, DRV, &builds, &inputs)
    };
    assert!(matches!(
        plan(json!({"maxSize": "1"})),
        Err(BuildError::Invalid(message)) if message.contains("outputChecks.out.maxSize")
    ));
    assert!(matches!(
        plan(json!({"maxClosureSize": 1})),
        Err(BuildError::Unsupported(key)) if key == "outputChecks.out.maxClosureSize"
    ));
}

/// Nix 2.36.0 gave these synthetic objects these paths, sizes and hashes.
const LEAF: &str = "/nix/store/aalzvdsbflxkj5v8vckpw1z51ss34if5-t";
const TEXT: &str = "/nix/store/gjjyrrm6qvc5jhxfwl3xac1dmcf4bl17-t2";
const LEAF_HASH: &str = "sha256:1xmr8jicvzszfzpz46g37mlpvbzjl2wpwvl2b05psipssyp1sm8h";
const TEXT_HASH: &str = "sha256:1cd70sam38fsbrq27mhdgiczavzj3kzic4d50bb4x09x9r4qrjvm";

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn exports_reference_graphs_like_nix() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut inputs = inputs(&root.join("objects"), &shell);
    for (store_path, text, nar_hash, references) in [
        (LEAF, "hi\n".to_owned(), LEAF_HASH, vec![]),
        (TEXT, format!("to {LEAF}"), TEXT_HASH, vec![LEAF.into()]),
    ] {
        let path = root.join("objects").join(&store_path[11..]);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        inputs.objects.push(LocalObject {
            store_path: store_path.into(),
            nar_hash: nar_hash.into(),
            path,
            references: references.into_iter().collect(),
        });
    }
    inputs
        .bindings
        .insert(Input::Source(TEXT[11..].into()), TEXT.into());
    let run = |name: &str, structured: bool| {
        let builds = root.join(name);
        fs::create_dir(&builds).unwrap();
        let mut json = document(json!({}));
        let drv = &mut json["derivations"][DRV];
        drv["inputs"]["srcs"] = json!([&DATA[11..], &TEXT[11..]]);
        if structured {
            drv["structuredAttrs"]["exportReferencesGraph"] = json!({"graph": [TEXT]});
        } else {
            let system = drv["system"].clone();
            drv.as_object_mut().unwrap().remove("structuredAttrs");
            drv["args"][1] = json!(
                "b=/nix/store/11111111111111111111111111111111-busybox/bin\n\
                 $b/cat /build/graph > $out; $b/stat -c %a /build/graph >> $out"
            );
            drv["env"] = json!({
                "builder": format!("{BUSYBOX}/bin/sh"),
                "name": "structured",
                "system": system,
                "out": OUT,
                "exportReferencesGraph": format!("graph {TEXT}"),
            });
        }
        let json = serde_json::to_vec(&json).unwrap();
        let mut outputs = BuildGraph::from_json(&json, DRV, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
            .unwrap();
        outputs.remove("out").unwrap().object.path
    };
    assert_eq!(
        fs::read_to_string(run("file", false)).unwrap(),
        format!("{LEAF}\n\n0\n{TEXT}\n\n1\n{LEAF}\n644\n")
    );
    let attrs = fs::read_to_string(run("attrs", true).join("attrs.json")).unwrap();
    let graph = format!(
        r#""graph":[{{"ca":"text:sha256:1r3v22qkypccqifzbww5lrn6hf1chi23m6zzkyvb8bvg457nxslq","closureSize":120,"narHash":"{LEAF_HASH}","narSize":120,"path":"{LEAF}","references":[],"valid":true}},{{"ca":"text:sha256:11b6j3fjjyfjb0pa8gbdmicqvqfhwsjc7vrnbq7rjvsp9wwxwq72","closureSize":280,"narHash":"{TEXT_HASH}","narSize":160,"path":"{TEXT}","references":["{LEAF}"],"valid":true}}]"#
    );
    assert!(attrs.contains(&graph), "{attrs}");
}

/// Nix 2.36 passes a variable of the host only to the builder of a fixed output.
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn an_ordinary_builder_does_not_see_the_variables_it_lists() {
    const NAME: &str = "an_ordinary_builder_does_not_see_the_variables_it_lists";
    // The environment is that of a whole process.
    if !child::is_child(NAME) {
        let status = child::child(NAME)
            .arg("--include-ignored")
            .env("JDIX_TEST_TOKEN", "of-the-host")
            .env("https_proxy", "http://of-the-host.example:3128")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let run = |edit: &dyn Fn(&mut Value)| {
        let mut document = document(json!({}));
        edit(&mut document["derivations"][DRV]);
        let json = serde_json::to_vec(&document).unwrap();
        let outputs = BuildGraph::from_json(&json, DRV, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
            .unwrap();
        outputs["out"].object.path.clone()
    };

    let listed = json!(["JDIX_TEST_TOKEN", "https_proxy"]);
    let out = run(&|drv| drv["structuredAttrs"]["impureEnvVars"] = listed.clone());
    let read = |name: &str| fs::read_to_string(out.join(name)).unwrap();
    assert!(!read("env").contains("of-the-host"));
    let attrs: Value = serde_json::from_str(&read("attrs.json")).unwrap();
    assert_eq!(attrs["impureEnvVars"], listed);
    let line = "declare -a impureEnvVars=('JDIX_TEST_TOKEN' 'https_proxy' )\n";
    assert!(read("attrs.sh").contains(line));

    let out = run(&|drv| {
        let attrs = drv.as_object_mut().unwrap().remove("structuredAttrs");
        let attrs = attrs.unwrap();
        for name in ["builder", "name", "system"] {
            drv["env"][name] = attrs[name].clone();
        }
        drv["env"]["impureEnvVars"] = json!("JDIX_TEST_TOKEN https_proxy");
        // As Nix gives a value of the derivation's own.
        drv["env"]["https_proxy"] = json!("own");
        drv["args"] = json!(["-c", format!("{BUSYBOX}/bin/env > $out")]);
    });
    let env = fs::read_to_string(out).unwrap();
    assert!(!env.contains("of-the-host"), "{env}");
    let lines: Vec<_> = env.lines().collect();
    assert!(lines.contains(&"impureEnvVars=JDIX_TEST_TOKEN https_proxy"));
    assert!(lines.contains(&"https_proxy=own"));
}
