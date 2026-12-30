#![cfg(target_os = "linux")]

use jdix_nix_build::{BuildError, DevShellPlan, LocalObject};
use jdix_nix_eval::verified::{FlakeClosure, Installable, installable_closure};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const HOOK: &str = "echo should-not-run; exit 42";

#[path = "support/temp.rs"]
mod temp;
use temp::TempDir;

fn fixture(dir: &Path) -> (FlakeClosure, Vec<LocalObject>) {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
          tool = derivation { name = "tool"; inherit system; builder = shell; };
        in {
          devShells.SYSTEM.default = derivation {
            name = "dev"; inherit system stdenv;
            builder = shell;
            args = [ "-c" "exit 99" ];
            nativeBuildInputs = [ tool ];
            shellHook = "echo should-not-run; exit 42";
            INSTALL_PREFIX = builtins.placeholder "out";
            BIN_DIR = "${builtins.placeholder "out"}/bin";
            MESSAGE = "literal $(exit 77)";
            mise_dev_hook = "from derivation";
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let closure = installable_closure(
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        &root,
        &BTreeMap::new(),
        &system,
        Installable::DevShell(None),
    )
    .unwrap();
    let objects: Vec<_> = ["stdenv", "boot", "tool"]
        .into_iter()
        .map(|name| {
            let drv = closure
                .derivations
                .values()
                .find(|drv| drv.json["name"] == name)
                .unwrap();
            let path = dir.join(name);
            fs::create_dir_all(path.join("bin")).unwrap();
            LocalObject {
                store_path: drv.outputs["out"].clone(),
                nar_hash: format!("sha256:{}", "0".repeat(52)),
                path,
                references: Default::default(),
            }
        })
        .collect();
    fs::write(objects[1].path.join("bin/sh"), "").unwrap();
    (closure, objects)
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
    assert!(matches!(
        plan.run_trusted_with_hook(&["-c"]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        plan.status_trusted_with_hook(&[""]),
        Err(BuildError::Invalid(_))
    ));
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["BASH_ENV"] =
        json!("startup");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(_))
    ));
    closure.derivations.remove(&closure.drv_path);
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Invalid(_))
    ));
}

/// A shell's root is never built, so lists that only check its outputs,
/// such as `disallowedReferences = [ go ]` on a Go package that `nix
/// develop` falls back to, do not stop it. Anything else still does.
#[test]
fn shell_roots_may_restrict_the_outputs_they_never_build() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let tool = objects[2].store_path.clone();
    let root = closure.drv_path.clone();
    let env = |closure: &mut FlakeClosure| {
        closure.derivations.get_mut(&root).unwrap().json["env"]
            .as_object_mut()
            .unwrap()
            .clone()
    };
    let original = env(&mut closure);
    for key in [
        "disallowedReferences",
        "disallowedRequisites",
        "allowedReferences",
        "allowedRequisites",
    ] {
        // Not even read: an entry no build would accept does not matter.
        for value in [tool.as_str(), "not-a-store-path"] {
            let mut changed = original.clone();
            changed.insert(key.into(), json!(value));
            closure.derivations.get_mut(&root).unwrap().json["env"] = json!(changed);
            DevShellPlan::new(&closure, &objects).unwrap_or_else(|e| panic!("{key}: {e}"));
        }
    }
    for (key, value) in [
        ("__noChroot", "1"),
        ("__sandboxProfile", "(allow default)"),
        ("requiredSystemFeatures", "kvm"),
        ("outputChecks", "x"),
    ] {
        let mut changed = original.clone();
        changed.insert(key.into(), json!(value));
        closure.derivations.get_mut(&root).unwrap().json["env"] = json!(changed);
        assert!(
            matches!(DevShellPlan::new(&closure, &objects), Err(BuildError::Unsupported(m)) if m.starts_with(key)),
            "{key}"
        );
    }
}

/// A shell runs with the host's own personality, so even x86_64-linux, which
/// builds for i686-linux, refuses that shell before it plans any input.
#[test]
fn shell_roots_must_be_for_the_host() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let root = closure.drv_path.clone();
    for system in ["i686-linux", "armv7l-linux"] {
        let json = &mut closure.derivations.get_mut(&root).unwrap().json;
        json["system"] = json!(system);
        json["env"]["system"] = json!(system);
        let expected = format!("development shell for system {system} on ");
        assert!(
            matches!(DevShellPlan::new(&closure, &objects), Err(BuildError::Unsupported(m)) if m.starts_with(&expected)),
            "{system}"
        );
    }
}

#[path = "develop/environment.rs"]
mod environment;

#[path = "develop/files.rs"]
mod files;
#[path = "develop/hooks.rs"]
mod hooks;
#[path = "develop/libraries.rs"]
mod libraries;
#[path = "develop/output.rs"]
mod output;
#[path = "develop/purity.rs"]
mod purity;
#[path = "develop/snapshot.rs"]
mod snapshot;
#[path = "develop/state.rs"]
mod state;
#[path = "support/terminal.rs"]
mod terminal;

#[test]
fn structured_shells_cannot_bypass_hook_and_startup_checks() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let stdenv = closure
        .derivations
        .values_mut()
        .find(|drv| drv.json["name"] == "stdenv")
        .unwrap();
    stdenv.json["structuredAttrs"] = stdenv.json["env"].take();
    stdenv.json["env"] = json!({"out": stdenv.outputs["out"]});
    assert_eq!(
        DevShellPlan::new(&closure, &objects).unwrap().shell_hook(),
        Some(HOOK)
    );

    let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
    let mut attrs = root.json["env"].take();
    attrs.as_object_mut().unwrap().remove("out");
    attrs["outputs"] = json!(["out"]);
    attrs["arr"] = json!(["a b", ""]);
    attrs["map"] = json!({"k": "v"});
    attrs["env"] = json!({"PLAIN": "1"});
    // Output checks on a never-built dev-shell root are ignored.
    attrs["outputChecks"] = json!({"out": {"maxClosureSize": 10}});
    root.json["structuredAttrs"] = attrs;
    root.json["env"] = json!({"out": root.outputs["out"]});
    assert_eq!(
        DevShellPlan::new(&closure, &objects).unwrap().shell_hook(),
        Some(HOOK)
    );

    let baseline = closure.derivations[&closure.drv_path].json["structuredAttrs"].clone();
    for bad in [
        "BASH_ENV",
        "ENV",
        "PROMPT_COMMAND",
        "SHELLOPTS",
        "BASHOPTS",
        "BASH_FUNC_x%%",
        "PATH",
        "IN_NIX_SHELL",
        "NIX_STORE",
        "NIX_BUILD_TOP",
        "NIX_ATTRS_SH_FILE",
        "NIX_ATTRS_JSON_FILE",
        "NIX_LOG_FD",
        "TERM",
    ] {
        let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
        root.json["structuredAttrs"] = baseline.clone();
        root.json["structuredAttrs"][bad] = json!("/build/untrusted");
        assert!(
            matches!(
                DevShellPlan::new(&closure, &objects),
                Err(BuildError::Unsupported(_))
            ),
            "top-level {bad} should be refused"
        );

        let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
        root.json["structuredAttrs"] = baseline.clone();
        root.json["structuredAttrs"]["env"][bad] = json!("/build/untrusted");
        assert!(
            matches!(
                DevShellPlan::new(&closure, &objects),
                Err(BuildError::Unsupported(_))
            ),
            "env.{bad} should be refused"
        );
    }

    // Accepted: structured_shell_stages_attrs_and_captures_arrays_in_bubblewrap checks
    // that the shell keeps its own directory.
    for name in ["TMPDIR", "TMP", "TEMP", "TEMPDIR"] {
        for attrs in [
            json!({name: "/made/up"}),
            json!({"env": {name: "/made/up"}}),
        ] {
            let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
            root.json["structuredAttrs"] = baseline.clone();
            let own = root.json["structuredAttrs"].as_object_mut().unwrap();
            own.extend(attrs.as_object().unwrap().clone());
            DevShellPlan::new(&closure, &objects).unwrap();
        }
    }

    // structuredAttrs.env.shellHook is withheld like top-level shellHook, and
    // conflicting non-null definitions in both places are refused.
    let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
    root.json["structuredAttrs"] = baseline.clone();
    root.json["structuredAttrs"]["env"]["shellHook"] = json!("echo second-hook");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(_))
    ));

    let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
    root.json["structuredAttrs"] = baseline;
    root.json["structuredAttrs"]
        .as_object_mut()
        .unwrap()
        .remove("shellHook");
    root.json["structuredAttrs"]["env"]["shellHook"] = json!(HOOK);
    assert_eq!(
        DevShellPlan::new(&closure, &objects).unwrap().shell_hook(),
        Some(HOOK)
    );
}

#[test]
fn structured_shell_stages_attrs_and_captures_arrays_in_bubblewrap() {
    use jdix_nix_build::ShellVariable;

    if jdix_nix_build::check_sandbox().is_err() || !Path::new("/bin/bash").is_file() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
          tool = derivation { name = "tool"; inherit system; builder = shell; };
        in {
          devShells.SYSTEM.default = derivation {
            __structuredAttrs = true;
            name = "dev";
            inherit system stdenv;
            builder = shell;
            args = [ "-c" "exit 99" ];
            nativeBuildInputs = [ tool ];
            arr = [ "two words" "" ];
            assoc = { key = "val"; outRef = builtins.placeholder "out"; };
            env = { EXPORTED_FROM_ENV = "from-env"; };
            shellHook = "printf 'hook:%s\n' '${builtins.placeholder "out"}'";
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let closure = installable_closure(
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        &root,
        &BTreeMap::new(),
        &system,
        Installable::DevShell(None),
    )
    .unwrap();
    let objects: Vec<_> = ["stdenv", "boot", "tool"]
        .into_iter()
        .map(|name| {
            let drv = closure
                .derivations
                .values()
                .find(|drv| drv.json["name"] == name)
                .unwrap();
            let path = temp.path().join(name);
            fs::create_dir_all(path.join("bin")).unwrap();
            LocalObject {
                store_path: drv.outputs["out"].clone(),
                nar_hash: format!("sha256:{}", "0".repeat(52)),
                path,
                references: Default::default(),
            }
        })
        .collect();

    // Stage /bin/bash and its shared libraries with a tiny static C launcher
    // so this test runs without needing an external static BusyBox binary.
    let boot = &objects[1];
    fs::copy("/bin/bash", boot.path.join("bash")).unwrap();
    let ldd = Command::new("/usr/bin/ldd")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("/bin/bash")
        .output()
        .unwrap();
    if !ldd.status.success() {
        return;
    }
    let mut loader = None;
    for path in std::str::from_utf8(&ldd.stdout)
        .unwrap()
        .split_whitespace()
        .filter(|p| p.starts_with('/'))
    {
        let name = Path::new(path).file_name().unwrap();
        fs::copy(path, boot.path.join(name)).unwrap();
        if name.as_encoded_bytes().starts_with(b"ld-") {
            loader = name.to_str().map(str::to_owned);
        }
    }
    let Some(loader) = loader else {
        return;
    };
    let launcher_c = temp.path().join("launcher.c");
    fs::write(
        &launcher_c,
        format!(
            "#include <unistd.h>\n\
             int main(int argc, char **argv, char **envp) {{\n\
               char *args[argc + 4];\n\
               args[0] = \"{store}/{loader}\";\n\
               args[1] = \"--library-path\";\n\
               args[2] = \"{store}\";\n\
               args[3] = \"{store}/bash\";\n\
               for (int i = 1; i <= argc; i++) args[i + 3] = argv[i];\n\
               execve(args[0], args, envp);\n\
               return 127;\n\
             }}\n",
            store = boot.store_path
        ),
    )
    .unwrap();
    let cc = Command::new("cc")
        .args(["-static", "-O2"])
        .arg(&launcher_c)
        .arg("-o")
        .arg(boot.path.join("bin/sh"))
        .status();
    if !cc.is_ok_and(|s| s.success()) {
        return;
    }
    fs::set_permissions(boot.path.join("bin/sh"), fs::Permissions::from_mode(0o555)).unwrap();

    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $NIX_ATTRS_JSON_FILE == /build/.attrs.json && -f $NIX_ATTRS_JSON_FILE ]]
[[ $NIX_ATTRS_SH_FILE == /build/.attrs.sh && -f $NIX_ATTRS_SH_FILE ]]
[[ ${outputs[out]} == /build/out ]]
[[ ${arr[0]} == "two words" && ${arr[1]} == "" && ${#arr[@]} -eq 2 ]]
[[ ${assoc[key]} == "val" && ${assoc[outRef]} == /build/out ]]
for k in "${!env[@]}"; do
    export "$k=${env[$k]}"
done
export PATH="${nativeBuildInputs[0]}/bin"
"#,
    )
    .unwrap();

    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let out = plan
        .run_trusted(&[
            "/bin/sh",
            "-c",
            r#"[[ ! -e /build/marker ]]; : > /build/marker; printf '%s|%s\n' "$EXPORTED_FROM_ENV" "$(<"$NIX_ATTRS_JSON_FILE")""#,
        ])
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("from-env|"), "{stdout}");
    assert!(
        stdout.contains("\"outputs\":{\"out\":\"/build/out\"}"),
        "{stdout}"
    );
    assert!(!stdout.contains("shellHook"), "{stdout}");

    // Moving shellHook into structuredAttrs.env also withholds it from run_trusted.
    let mut env_hook_closure = closure.clone();
    let root_drv = env_hook_closure
        .derivations
        .get_mut(&env_hook_closure.drv_path)
        .unwrap();
    let hook_val = root_drv.json["structuredAttrs"]
        .as_object_mut()
        .unwrap()
        .remove("shellHook")
        .unwrap();
    root_drv.json["structuredAttrs"]["env"]["shellHook"] = hook_val;
    let env_hook_plan = DevShellPlan::new(&env_hook_closure, &objects).unwrap();
    let env_hook_out = env_hook_plan
        .run_trusted(&[
            "/bin/sh",
            "-c",
            r#"[[ -z ${shellHook+x} ]] && printf '%s\n' "$(<"$NIX_ATTRS_JSON_FILE")""#,
        ])
        .unwrap();
    assert!(env_hook_out.status.success(), "{env_hook_out:?}");
    assert!(
        !String::from_utf8(env_hook_out.stdout)
            .unwrap()
            .contains("shellHook")
    );
    let env_hooked = env_hook_plan
        .run_trusted_with_hook(&["/bin/sh", "-c", "printf 'cmd\n'"])
        .unwrap();
    assert!(env_hooked.status.success(), "{env_hooked:?}");
    assert_eq!(env_hooked.stdout, b"hook:/build/out\ncmd\n");

    let hooked = plan
        .run_trusted_with_hook(&["/bin/sh", "-c", "printf 'cmd\n'"])
        .unwrap();
    assert!(hooked.status.success(), "{hooked:?}");
    assert_eq!(hooked.stdout, b"hook:/build/out\ncmd\n");

    let dev_env = plan.environment_trusted().unwrap();
    assert_eq!(
        dev_env.variables["arr"],
        ShellVariable::Array(vec!["two words".into(), "".into()])
    );
    assert_eq!(
        dev_env.variables["assoc"],
        ShellVariable::Associative(BTreeMap::from([
            ("key".into(), "val".into()),
            ("outRef".into(), "/build/out".into()),
        ]))
    );
    assert_eq!(
        dev_env.variables["outputs"],
        ShellVariable::Associative(BTreeMap::from([("out".into(), "/build/out".into())]))
    );
    assert_eq!(
        dev_env.variables["EXPORTED_FROM_ENV"],
        ShellVariable::Exported("from-env".into())
    );

    // The shell keeps its own directory for temporary files, whatever the attributes say.
    let names = ["TMP", "TMPDIR", "TEMP", "TEMPDIR"];
    let show = r#"printf '%s\n' "TMP=$TMP TMPDIR=$TMPDIR TEMP=$TEMP TEMPDIR=$TEMPDIR""#;
    let own = "TMP=/build TMPDIR=/build TEMP=/build TEMPDIR=/build\n";
    for value in [
        serde_json::json!("/made/up"),
        serde_json::json!(["/made", "/up"]),
    ] {
        for nested in [false, true] {
            if nested && value.is_array() {
                continue; // `env` has only strings
            }
            let mut closure = closure.clone();
            let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
            let mut attrs = &mut root.json["structuredAttrs"];
            if nested {
                attrs = &mut attrs["env"];
            }
            for name in names {
                attrs[name] = value.clone();
            }
            let plan = DevShellPlan::new(&closure, &objects).unwrap();
            let out = plan.run_trusted(&["/bin/sh", "-c", show]).unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), own, "{value}");
            let out = plan
                .run_trusted_with_hook(&["/bin/sh", "-c", show])
                .unwrap();
            let expected = format!("hook:/build/out\n{own}");
            assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{value}");
            let check = format!("[[ $({show}) == '{}' ]]", own.trim_end());
            let status = plan.status_trusted(&["/bin/sh", "-c", &check]).unwrap();
            assert!(status.success(), "{value}");
            let environment = plan.environment_trusted().unwrap();
            for name in names {
                assert_eq!(
                    environment.variables[name],
                    ShellVariable::Exported("/build".into()),
                    "{name} {value}"
                );
            }
        }
    }

    let captured = plan.capture_env().unwrap();
    assert_eq!(captured.variables["EXPORTED_FROM_ENV"], "from-env");
    assert!(!captured.variables.contains_key("NIX_ATTRS_JSON_FILE"));
    assert!(!captured.variables.contains_key("NIX_ATTRS_SH_FILE"));
    assert!(
        captured
            .hook
            .as_deref()
            .unwrap()
            .starts_with("printf 'hook:")
    );
}

// Run the host Bash as a synthetic store object. A static shell starts
// its loader inside the sandbox, with just Bash's libraries in the object.
// No host library directory is mounted or searched by the sandbox.
fn stage_bash(object: &LocalObject) {
    let root = &object.path;
    let store = &object.store_path;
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
        format!(
            "#!{store}/bin/ash\nexec {store}/{loader} --library-path {store} {store}/bash \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(sh, fs::Permissions::from_mode(0o555)).unwrap();
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn runs_only_setup_and_the_explicit_command_in_a_fresh_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let setup = objects[0].path.join("setup");
    fs::write(
        &setup,
        r#"
test -z "${shellHook+x}"
test "$mise_dev_hook" = "from derivation"
mise_dev_hook=changed
test "$INSTALL_PREFIX" = "$out"
test "$BIN_DIR" = "$out/bin"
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
    let opted_in = plan
        .run_trusted_with_hook(&["/bin/sh", "-c", "echo unexpected"])
        .unwrap();
    assert_eq!(opted_in.status.code(), Some(125));
    assert!(opted_in.stdout.is_empty());
}

#[test]
fn rejects_ambiguous_or_escaping_checkout_paths_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), "not a directory").unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    std::os::unix::fs::symlink("..", root.join("outside")).unwrap();
    for (checkout, cwd) in [
        (Path::new("/"), "."),
        (Path::new("relative"), "."),
        (Path::new("/proc/self"), "."),
        (&link, "."),
        (&root, "outside"),
        (&root, "../project"),
        (&root, "/build"),
        (&root, "missing"),
        (&root, "file"),
    ] {
        assert!(
            matches!(
                plan.status_trusted_in(&["/bin/sh"], checkout, Path::new(cwd)),
                Err(BuildError::Invalid(_))
            ),
            "{checkout:?} {cwd}"
        );
    }
    assert!(matches!(
        plan.status_trusted(&["-c"]),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn streams_checkout_command() {
    use command_fds::{CommandFdExt, FdMapping};
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    // Run this test in a separate process so the parent controls all three
    // descriptors. Require a line of stdout before sending any input.
    if std::env::var_os("MISE_TEST_STREAM_CHILD").is_none() {
        let descriptor = tempfile::tempfile().unwrap();
        let mut command = Command::new("/usr/bin/timeout");
        command
            .fd_mappings(vec![
                FdMapping {
                    parent_fd: descriptor.try_clone().unwrap().into(),
                    child_fd: 9,
                },
                FdMapping {
                    parent_fd: descriptor.into(),
                    child_fd: 117,
                },
            ])
            .unwrap();
        let mut child = command
            .arg("30")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "streams_checkout_command",
                "--nocapture",
            ])
            .env_clear()
            .env("MISE_TEST_STREAM_CHILD", "1")
            .env(
                "MISE_PKG_TEST_STATIC_SH",
                std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.ends_with("ready\n") {
            line.clear();
            if stdout.read_line(&mut line).unwrap() == 0 {
                panic!(
                    "child exited before streaming: {:?}",
                    child.wait_with_output().unwrap()
                );
            }
        }
        writeln!(child.stdin.take().unwrap(), "input value").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stderr,
            b"input value:two words:$(exit 88):checkout data\ndevelopment checkout or working directory is inaccessible in the sandbox\n"
        );
        return;
    }

    assert!(Path::new("/proc/self/fd/9").is_file());
    assert!(Path::new("/proc/self/fd/117").is_file());
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let root = temp.path().join("checkout");
    let cwd = Path::new("sub dir/$(exit 99)");
    fs::create_dir_all(root.join(cwd)).unwrap();
    fs::write(root.join(cwd).join("message"), "checkout data").unwrap();
    fs::write(root.join(".bashrc"), "exit 98").unwrap();
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $PWD = /build ]]
if read -r line; then exit 97; fi
cd /
set -- ignored
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let status = plan
        .status_trusted(&[
            "/bin/sh",
            "-ec",
            "test ! -e /workspace; test \"$PWD\" = /build",
        ])
        .unwrap();
    assert!(status.success());
    let status = plan
        .status_trusted_in(
            &[
                "/bin/sh",
                "-ec",
                r#"
[[ $PWD = '/workspace/sub dir/$(exit 99)' ]]
[[ $HOME = /build && ! -v shellHook && ! -v MISE_TEST_STREAM_CHILD ]]
[[ ! -e /proc/self/fd/3 && ! -e /proc/self/fd/9 && ! -e /proc/self/fd/117 ]]
[[ ! -w . && ! -w /workspace && ! -w message ]]
[[ $# = 3 && -z $3 ]]
echo ready
read -r line
printf '%s:%s:%s:%s\n' "$line" "$1" "$2" "$(<message)" >&2
exit 37
"#,
                "test",
                "two words",
                "$(exit 88)",
                "",
            ],
            &root,
            cwd,
        )
        .unwrap();
    assert_eq!(status.code(), Some(37));

    // O_PATH can open this directory, but the command must not run with
    // an unreadable checkout. Test effective permissions inside Bubblewrap.
    fs::set_permissions(root.join(cwd), fs::Permissions::from_mode(0o100)).unwrap();
    let status = plan
        .status_trusted_in(&["/bin/sh", "-c", "exit 0"], &root, cwd)
        .unwrap();
    fs::set_permissions(root.join(cwd), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(125));
}

#[test]
fn multi_output_and_non_out_dev_shells_plan_and_validate_outputs() {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let make_closure = |outputs_expr: &str, extra: &str| {
        let flake = format!(
            r#"{{
              outputs = {{ self }}:
                let
                  system = "{system}";
                  boot = derivation {{ name = "boot"; inherit system; builder = "/never"; }};
                  shell = "${{boot}}/bin/sh";
                  stdenv = derivation {{ name = "stdenv"; inherit system shell; builder = shell; }};
                in {{
                  devShells.{system}.default = derivation {{
                    name = "dev"; inherit system stdenv;
                    builder = shell;
                    args = [ "-c" "exit 99" ];
                    outputs = {outputs_expr};
                    {extra}
                  }};
                }};
            }}"#
        );
        let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
        let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        installable_closure(
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
            &root,
            &BTreeMap::new(),
            &system,
            Installable::DevShell(None),
        )
        .unwrap()
    };
    let make_objects = |dir: &Path, closure: &FlakeClosure| {
        let objects: Vec<_> = ["stdenv", "boot"]
            .into_iter()
            .map(|name| {
                let drv = closure
                    .derivations
                    .values()
                    .find(|drv| drv.json["name"] == name)
                    .unwrap();
                let path = dir.join(name);
                fs::create_dir_all(path.join("bin")).unwrap();
                LocalObject {
                    store_path: drv.outputs["out"].clone(),
                    nar_hash: format!("sha256:{}", "0".repeat(52)),
                    path,
                    references: Default::default(),
                }
            })
            .collect();
        fs::write(objects[1].path.join("bin/sh"), "").unwrap();
        objects
    };

    // Multiple outputs: ["out" "dev"]
    let temp = tempfile::tempdir().unwrap();
    let mut closure = make_closure(
        r#"[ "out" "dev" ]"#,
        r#"DEV_PREFIX = builtins.placeholder "dev";"#,
    );
    let objects = make_objects(temp.path(), &closure);
    let plan = DevShellPlan::new(&closure, &objects);
    assert!(plan.is_ok(), "unexpected error: {:?}", plan.err());

    // passAsFile for a declared non-`out` output must be rejected.
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
        json!("dev");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(_))
    ));

    // Single non-`out` output: ["bin"]
    let temp2 = tempfile::tempdir().unwrap();
    let mut closure2 = make_closure(r#"[ "bin" ]"#, "");
    let objects2 = make_objects(temp2.path(), &closure2);
    let plan2 = DevShellPlan::new(&closure2, &objects2);
    assert!(plan2.is_ok(), "unexpected error: {:?}", plan2.err());

    // Inconsistent root.outputs must be rejected.
    closure2
        .derivations
        .get_mut(&closure2.drv_path)
        .unwrap()
        .outputs
        .insert(
            "bin".into(),
            "/nix/store/00000000000000000000000000000000-wrong".into(),
        );
    assert!(matches!(
        DevShellPlan::new(&closure2, &objects2),
        Err(BuildError::Invalid(_))
    ));

    // Output names containing `?` and case-folded pairs plan cleanly
    // because build-directory slots are normalized. (`=` is already rejected
    // as an invalid environment variable key.)
    for expr in [r#"[ "out" "c?d" ]"#, r#"[ "dev" "Dev" ]"#] {
        let temp3 = tempfile::tempdir().unwrap();
        let closure3 = make_closure(expr, "");
        let objects3 = make_objects(temp3.path(), &closure3);
        let plan3 = DevShellPlan::new(&closure3, &objects3);
        assert!(plan3.is_ok(), "{expr}: {:?}", plan3.err());
    }

    // Relative-component output names `.` and `..` must be rejected.
    for expr in [r#"[ "." ]"#, r#"[ ".." ]"#] {
        let temp3 = tempfile::tempdir().unwrap();
        let closure3 = make_closure(expr, "");
        let objects3 = make_objects(temp3.path(), &closure3);
        assert!(
            matches!(
                DevShellPlan::new(&closure3, &objects3),
                Err(BuildError::Unsupported(_))
            ),
            "expected Unsupported for {expr}"
        );
    }
}

/// Stage /bin/bash and its shared libraries with a tiny static C launcher so
/// Bubblewrap tests run without needing an external static BusyBox binary.
fn stage_bash_with_cc(dir: &Path, boot: &LocalObject) -> bool {
    if jdix_nix_build::check_sandbox().is_err() || !Path::new("/bin/bash").is_file() {
        return false;
    }
    fs::copy("/bin/bash", boot.path.join("bash")).unwrap();
    let ldd = Command::new("/usr/bin/ldd")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("/bin/bash")
        .output()
        .unwrap();
    if !ldd.status.success() {
        return false;
    }
    let mut loader = None;
    for path in std::str::from_utf8(&ldd.stdout)
        .unwrap()
        .split_whitespace()
        .filter(|p| p.starts_with('/'))
    {
        let name = Path::new(path).file_name().unwrap();
        fs::copy(path, boot.path.join(name)).unwrap();
        if name.as_encoded_bytes().starts_with(b"ld-") {
            loader = name.to_str().map(str::to_owned);
        }
    }
    let Some(loader) = loader else {
        return false;
    };
    let launcher_c = dir.join("launcher.c");
    fs::write(
        &launcher_c,
        format!(
            "#include <unistd.h>\n\
             int main(int argc, char **argv, char **envp) {{\n\
               char *args[argc + 4];\n\
               args[0] = \"{store}/{loader}\";\n\
               args[1] = \"--library-path\";\n\
               args[2] = \"{store}\";\n\
               args[3] = \"{store}/bash\";\n\
               for (int i = 1; i <= argc; i++) args[i + 3] = argv[i];\n\
               execve(args[0], args, envp);\n\
               return 127;\n\
             }}\n",
            store = boot.store_path
        ),
    )
    .unwrap();
    let cc = Command::new("cc")
        .args(["-static", "-O2"])
        .arg(&launcher_c)
        .arg("-o")
        .arg(boot.path.join("bin/sh"))
        .status();
    if !cc.is_ok_and(|s| s.success()) {
        return false;
    }
    fs::set_permissions(boot.path.join("bin/sh"), fs::Permissions::from_mode(0o555)).unwrap();
    true
}

#[test]
fn the_setup_of_a_shell_gets_no_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1])
        || !terminal::compile_probe(&objects[2].path.join("bin/probe"))
    {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        let setup = r#""$nativeBuildInputs/bin/probe" /build/probed && kept=1"#;
        fs::write(objects[0].path.join("setup"), setup).unwrap();
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let environment = plan.environment_trusted().unwrap();
        assert!(environment.variables.contains_key("kept"));
        plan.capture_env().unwrap();
        return;
    };
    // The other way to record an environment shows nothing of a setup.
    terminal::check(&shown, 1);
}

#[test]
fn dev_shell_ignores_home_and_keeps_relocated_build_and_pass_as_file_rejected() {
    use jdix_nix_build::BuildPlan;

    let temp = tempfile::tempdir().unwrap();
    let (mut flat_closure, objects) = fixture(temp.path());
    let drv_path = flat_closure.drv_path.clone();

    // Flat-env devShell with untrusted HOME plans cleanly.
    flat_closure.derivations.get_mut(&drv_path).unwrap().json["env"]["HOME"] =
        json!("/some/untrusted/path");
    let flat_plan = DevShellPlan::new(&flat_closure, &objects).unwrap();

    // passAsFile containing HOME must still be rejected.
    let mut pass_closure = flat_closure.clone();
    pass_closure.derivations.get_mut(&drv_path).unwrap().json["env"]["passAsFile"] = json!("HOME");
    assert!(matches!(
        DevShellPlan::new(&pass_closure, &objects),
        Err(BuildError::Unsupported(m)) if m == "passAsFile for HOME"
    ));

    // A build with relocated inputs sets HOME itself and still refuses one.
    let drv_name = drv_path.strip_prefix("/nix/store/").unwrap();
    let pkg_json = json!({
        "version": 4,
        "derivations": {
            drv_name: flat_closure.derivations[&drv_path].json,
        },
    });
    let pkg_bytes = serde_json::to_vec(&pkg_json).unwrap();
    assert!(matches!(
        BuildPlan::from_json(&pkg_bytes, temp.path(), &[]),
        Err(BuildError::Unsupported(m)) if m == "HOME"
    ));

    // Structured-attrs devShell with top-level HOME and env.HOME plans cleanly.
    let mut structured_closure = flat_closure.clone();
    {
        let root = structured_closure.derivations.get_mut(&drv_path).unwrap();
        let mut attrs = root.json["env"].take();
        attrs.as_object_mut().unwrap().remove("out");
        attrs["outputs"] = json!(["out"]);
        attrs["HOME"] = json!("/some/untrusted/path");
        attrs["env"] = json!({
            "HOME": "/another/untrusted/path",
            "PLAIN": "ok",
        });
        root.json["structuredAttrs"] = attrs;
        root.json["env"] = json!({"out": root.outputs["out"]});
    }
    let structured_plan = DevShellPlan::new(&structured_closure, &objects).unwrap();

    if !stage_bash_with_cc(temp.path(), &objects[1]) {
        return;
    }

    // Flat-env: stdenv/setup sees HOME=/homeless-shelter, command sees /build,
    // and capture drops HOME.
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $HOME == /homeless-shelter ]]
export SAW_SETUP_HOME="$HOME"
export PATH="$nativeBuildInputs/bin"
"#,
    )
    .unwrap();
    let out = flat_plan
        .run_trusted(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s\n' "$SAW_SETUP_HOME" "$HOME""#,
        ])
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"/homeless-shelter|/build\n");
    let captured = flat_plan.capture_env().unwrap();
    assert_eq!(captured.variables["SAW_SETUP_HOME"], "/homeless-shelter");
    assert!(!captured.variables.contains_key("HOME"));
    assert!(captured.dropped.iter().any(|k| k == "HOME"));

    // Structured-attrs: HOME is stripped from .attrs.json and .attrs.sh,
    // stdenv/setup sees HOME=/homeless-shelter, command sees /build, and
    // capture drops HOME.
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $HOME == /homeless-shelter ]]
for k in "${!env[@]}"; do
    export "$k=${env[$k]}"
done
[[ $HOME == /homeless-shelter ]]
export SAW_SETUP_HOME="$HOME"
export PATH="${nativeBuildInputs[0]}/bin"
"#,
    )
    .unwrap();
    let out = structured_plan
        .run_trusted(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s|%s|%s\n' "$SAW_SETUP_HOME" "$HOME" "$PLAIN" "$(<"$NIX_ATTRS_JSON_FILE")""#,
        ])
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.starts_with("/homeless-shelter|/build|ok|"),
        "{stdout}"
    );
    assert!(!stdout.contains("untrusted"), "{stdout}");
    assert!(!stdout.contains("\"HOME\""), "{stdout}");
    let captured = structured_plan.capture_env().unwrap();
    assert_eq!(captured.variables["SAW_SETUP_HOME"], "/homeless-shelter");
    assert_eq!(captured.variables["PLAIN"], "ok");
    assert!(!captured.variables.contains_key("HOME"));
    assert!(captured.dropped.iter().any(|k| k == "HOME"));
}
