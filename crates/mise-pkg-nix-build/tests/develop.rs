#![cfg(target_os = "linux")]

use mise_pkg_nix_build::{BuildError, DevShellPlan, LocalObject};
use mise_pkg_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const ROOT: &str = "/nix/store/11111111111111111111111111111111-shell.drv";
const OUT: &str = "/nix/store/22222222222222222222222222222222-shell";
const STDENV: &str = "/nix/store/33333333333333333333333333333333-stdenv";
const SH: &str = "/nix/store/44444444444444444444444444444444-shell";
const TOOL: &str = "/nix/store/55555555555555555555555555555555-tool";
const HOOK: &str = "echo should-not-run; exit 42";

fn fixture(dir: &Path) -> (FlakeClosure, Vec<LocalObject>) {
    let mut derivations = BTreeMap::new();
    let mut inputs = BTreeMap::new();
    let mut objects = Vec::new();
    let shell = format!("{SH}/bin/sh");
    for path in [STDENV, SH, TOOL] {
        let name = path.strip_prefix("/nix/store/").unwrap();
        let file = dir.join(name);
        fs::create_dir_all(file.join("bin")).unwrap();
        objects.push(LocalObject {
            store_path: path.into(),
            nar_hash: format!("sha256:{}", "0".repeat(52)),
            path: file,
            references: Default::default(),
        });
        let env = if path == STDENV {
            json!({"shell": shell})
        } else {
            json!({})
        };
        derivations.insert(
            format!("{path}.drv"),
            ClosureDerivation {
                outputs: BTreeMap::from([("out".into(), path.into())]),
                json: json!({"env": env}),
            },
        );
        inputs.insert(
            format!("{name}.drv"),
            json!({"outputs":["out"],"dynamicOutputs":{}}),
        );
    }
    derivations.insert(
        ROOT.into(),
        ClosureDerivation {
            outputs: BTreeMap::from([("out".into(), OUT.into())]),
            json: json!({
                "version":4, "system":format!("{}-linux",std::env::consts::ARCH),
                "builder":shell, "args":["-c","exit 99"], "name":"shell",
                "env":{"out":OUT, "stdenv":STDENV, "nativeBuildInputs":TOOL,
                       "shellHook":HOOK, "MESSAGE":"literal $(exit 77)"},
                "inputs":{"srcs":[],"drvs":inputs},
                "outputs":{"out":{"path":OUT.strip_prefix("/nix/store/").unwrap()}}
            }),
        },
    );
    fs::write(objects[1].path.join("bin/sh"), "").unwrap();
    (
        FlakeClosure {
            attribute: "devShells.default".into(),
            drv_path: ROOT.into(),
            derivations,
            sources: Default::default(),
        },
        objects,
    )
}

#[test]
fn planning_needs_no_shell_execution_and_rejects_missing_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(plan.shell_hook(), Some(HOOK));
    assert!(matches!(
        plan.run_trusted(&[""]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        DevShellPlan::new(&closure, &objects[..2]),
        Err(BuildError::Invalid(_))
    ));
    closure.derivations.get_mut(ROOT).unwrap().json["env"]["BASH_ENV"] = json!("startup");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(_))
    ));
    closure.derivations.remove(ROOT);
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Invalid(_))
    ));
}

// Run the host Bash as a synthetic store object. A static shell starts
// its loader inside the sandbox, with just Bash's libraries in the object.
// No host library directory is mounted or searched by the sandbox.
fn stage_bash(root: &Path) {
    fs::copy(
        std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap(),
        root.join("bin/ash"),
    )
    .unwrap();
    fs::copy("/bin/bash", root.join("bash")).unwrap();
    let ldd = Command::new("/usr/bin/ldd")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("/bin/bash")
        .output()
        .unwrap();
    assert!(ldd.status.success());
    let mut loader = None;
    for path in std::str::from_utf8(&ldd.stdout)
        .unwrap()
        .split_whitespace()
        .filter(|path| path.starts_with('/'))
    {
        let name = Path::new(path).file_name().unwrap();
        fs::copy(path, root.join(name)).unwrap();
        if name.as_encoded_bytes().starts_with(b"ld-") {
            loader = name.to_str();
        }
    }
    let loader = loader.unwrap();
    let sh = root.join("bin/sh");
    fs::write(
        &sh,
        format!("#!{SH}/bin/ash\nexec {SH}/{loader} --library-path {SH} {SH}/bash \"$@\"\n"),
    )
    .unwrap();
    fs::set_permissions(sh, fs::Permissions::from_mode(0o555)).unwrap();
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn runs_only_setup_and_the_explicit_command_in_a_fresh_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1].path);
    let setup = objects[0].path.join("setup");
    fs::write(
        &setup,
        r#"
test -z "${shellHook+x}"
test -z "${MISE_PKG_TEST_STATIC_SH+x}"
test ! -e "$HOME"
test ! -e /usr/bin
test ! -e /etc/shadow
[[ $(</etc/passwd) == *nixbld:x:1000:100:* ]]
[[ $(</etc/group) == *nixbld:!:100:* ]]
[[ $(</etc/hosts) == *"127.0.0.1 localhost"* ]]
test ! -e /build/marker
: > /build/marker
echo setup-diagnostic
export PATH="$nativeBuildInputs/bin"
declare -x FROM_SETUP="$MESSAGE"
set -- ignored
"#,
    )
    .unwrap();
    let tool = objects[2].path.join("bin/greet");
    fs::write(
        &tool,
        r#"#!/bin/sh
printf '%s\n' "$IN_NIX_SHELL" "$FROM_SETUP" "$HOME" "$PWD" "$out" "$#" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    for _ in 0..2 {
        let output = plan
            .run_trusted(&["greet", "two words", "$(exit 88)", ""])
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stderr, b"setup-diagnostic\n");
        assert_eq!(
            output.stdout,
            b"pure\nliteral $(exit 77)\n/build\n/build\n/build/out\n3\ntwo words\n$(exit 88)\n\n"
        );
    }
    assert_eq!(
        plan.run_trusted(&["/bin/sh", "-c", "exit 23"])
            .unwrap()
            .status
            .code(),
        Some(23)
    );
    drop(plan);
    fs::write(&setup, "set +e; return 31\n").unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(
        plan.run_trusted(&["/bin/sh", "-c", "exit 0"])
            .unwrap()
            .status
            .code(),
        Some(31)
    );
    drop(plan);
    fs::write(setup, "exit 0\n").unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let output = plan
        .run_trusted(&["/bin/sh", "-c", "echo unexpected"])
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(output.stdout.is_empty());
}
