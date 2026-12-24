//! A derivation with three outputs built under Bubblewrap, and a dependent
//! that uses only its `dev` output.
use super::*;

const MULTI_DRV: &str = "88888888888888888888888888888888-multi.drv";
const MULTI: &str = "/nix/store/99999999999999999999999999999999-multi";
const DEV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-multi-dev";
const LIB: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-multi-lib";
const USER_DRV: &str = "cccccccccccccccccccccccccccccccc-user.drv";
const USER: &str = "/nix/store/dddddddddddddddddddddddddddddddd-user";
/// `builtins.placeholder "dev"` in official Nix 2.36.
const DEV_PLACEHOLDER: &str = "/02qcpld1y6xhs5gz9bchpxaw0xdhmsp5dv88lh25r2ss44kh8dxz";

const MULTI_SCRIPT: &str = r#"set -eu
bin=/nix/store/11111111111111111111111111111111-busybox/bin
$bin/mkdir -p "$out/bin" "$dev/include" "$lib/lib"
echo code > "$lib/lib/libm"
printf '%s\n' "$lib/lib" > "$dev/include/paths"
printf '%s\n' "$devPrefix" > "$dev/prefix"
printf '#!%s/sh\necho %s\n' "$bin" "$lib" > "$out/bin/m"
$bin/chmod +x "$out/bin/m"
printf '%s\n' "$outputs" > "$out/outputs"
"#;

/// Lists the store it sees, which is the closure of `multi`'s `dev`.
const USER_SCRIPT: &str = r#"set -eu
seen=$(for p in /nix/store/*; do echo "${p##*/}"; done)
/nix/store/11111111111111111111111111111111-busybox/bin/mkdir "$out"
printf '%s\n' "$seen" > "$out/seen"
"#;

fn derivation(
    name: &str,
    outputs: &[(&str, &str)],
    script: &str,
    env: Value,
    drvs: Value,
) -> Value {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let names: Vec<_> = outputs.iter().map(|(name, _)| *name).collect();
    let mut env_all = json!({
        "builder": format!("{BUSYBOX}/bin/sh"),
        "name": name,
        "system": system,
        "outputs": names.join(" "),
    });
    env_all
        .as_object_mut()
        .unwrap()
        .extend(env.as_object().unwrap().clone());
    let mut declared = serde_json::Map::new();
    for (output, path) in outputs {
        env_all[*output] = json!(path);
        declared.insert((*output).into(), json!({ "path": &path[11..] }));
    }
    json!({
        "version": 4,
        "name": name,
        "system": system,
        "builder": format!("{BUSYBOX}/bin/sh"),
        "args": ["-c", script],
        "env": env_all,
        "inputs": { "srcs": [], "drvs": drvs },
        "outputs": declared,
    })
}

fn graph(script: &str, user: bool) -> Value {
    let busybox = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let mut derivations = serde_json::Map::new();
    derivations.insert(
        MULTI_DRV.into(),
        derivation(
            "multi",
            &[("out", MULTI), ("dev", DEV), ("lib", LIB)],
            script,
            json!({ "devPrefix": format!("{DEV_PLACEHOLDER}/include") }),
            json!({ BUSYBOX_DRV: busybox.clone() }),
        ),
    );
    if user {
        derivations.insert(
            USER_DRV.into(),
            derivation(
                "user",
                &[("out", USER)],
                USER_SCRIPT,
                json!({}),
                json!({
                    BUSYBOX_DRV: busybox,
                    MULTI_DRV: { "outputs": ["dev"], "dynamicOutputs": {} },
                }),
            ),
        );
    }
    json!({ "version": 4, "derivations": derivations })
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builds_every_output_and_mounts_only_the_used_one() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut inputs = inputs(&root.join("objects"), &shell);
    inputs
        .bindings
        .retain(|input, _| matches!(input, Input::Output { .. }));
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let build = |doc: &Value, root: &str| {
        let json = serde_json::to_vec(doc).unwrap();
        BuildGraph::from_json(&json, root, &builds, &inputs)?
            .execute_trusted(&mut BuildCache::default())
    };

    let outputs = build(&graph(MULTI_SCRIPT, false), MULTI_DRV).unwrap();
    assert_eq!(outputs.keys().collect::<Vec<_>>(), ["dev", "lib", "out"]);
    let read = |output: &str, file: &str| {
        fs::read_to_string(outputs[output].object.path.join(file)).unwrap()
    };
    assert_eq!(read("out", "outputs"), "out dev lib\n");
    assert_eq!(read("dev", "include/paths"), format!("{LIB}/lib\n"));
    assert_eq!(read("dev", "prefix"), format!("{DEV}/include\n"));
    assert_eq!(read("lib", "lib/libm"), "code\n");
    let refs = |output: &str| {
        let refs = &outputs[output].object.references;
        refs.iter().map(String::as_str).collect::<Vec<_>>()
    };
    assert_eq!(refs("out"), [BUSYBOX, LIB]);
    assert_eq!(refs("dev"), [DEV, LIB]);
    assert!(refs("lib").is_empty());

    // Relocating `dev` brings its sibling `lib` along.
    let prefix = root.join("p");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let report = outputs["dev"].relocate(&prefix, &prefix).unwrap();
    let sources: Vec<_> = report
        .objects
        .iter()
        .map(|o| o.source.store_path.as_str())
        .collect();
    assert_eq!(sources, [DEV, LIB]);
    assert_eq!(
        fs::read_to_string(report.objects[0].path.join("include/paths")).unwrap(),
        format!("{}/lib\n", report.objects[1].path.display())
    );

    // A dependent of `dev` sees its closure, but never `out`.
    let fresh = root.join("again");
    fs::create_dir(&fresh).unwrap();
    let json = serde_json::to_vec(&graph(MULTI_SCRIPT, true)).unwrap();
    let user = BuildGraph::from_json(&json, USER_DRV, &fresh, &inputs)
        .unwrap()
        .execute_trusted(&mut BuildCache::default())
        .unwrap();
    let seen = fs::read_to_string(user["out"].object.path.join("seen")).unwrap();
    let mut seen: Vec<_> = seen.lines().collect();
    seen.sort_unstable();
    assert_eq!(seen, [&BUSYBOX[11..], &DEV[11..], &LIB[11..]]);
    let closure: Vec<_> = user["out"]
        .runtime_closure
        .iter()
        .map(|o| o.store_path.as_str())
        .collect();
    assert_eq!(closure, [USER, LIB, DEV, BUSYBOX]);

    // Like Nix, a missing output or a cycle between outputs fails the build.
    let before = builds.read_dir().unwrap().count();
    let missing = MULTI_SCRIPT
        .replace(r#" "$lib/lib""#, "")
        .replace(r#"echo code > "$lib/lib/libm""#, ":");
    match build(&graph(&missing, false), MULTI_DRV) {
        Err(BuildError::Output(path)) => assert!(path.ends_with(&LIB[11..]), "{path:?}"),
        other => panic!("expected a missing output, got {other:?}"),
    }
    let cycle = format!("{MULTI_SCRIPT}printf '%s\\n' \"$out\" > \"$lib/owner\"\n");
    match build(&graph(&cycle, false), MULTI_DRV) {
        Err(BuildError::OutputCycle { .. }) => {}
        other => panic!("expected a cycle, got {other:?}"),
    }
    assert_eq!(builds.read_dir().unwrap().count(), before);
}
