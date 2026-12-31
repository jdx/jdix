use super::*;
use jdix_nix_build::ShellVariable;

/// As stdenv's setup, which keeps a value the derivation has.
const SETUP: &str = r#"
export PATH="${nativeBuildInputs[0]:-$nativeBuildInputs}/bin"
if [[ -v env ]]; then
    for name in "${!env[@]}"; do export "$name=${env[$name]}"; done
fi
export NIX_ENFORCE_PURITY="${NIX_ENFORCE_PURITY-1}"
export NIX_LDFLAGS="-rpath $out/lib  -L${nativeBuildInputs[0]:-$nativeBuildInputs}/lib"
echo "$NIX_ENFORCE_PURITY" >&2
"#;

/// What a command, a command after the hook and both captures see.
fn seen(plan: &DevShellPlan, inputs: &Path) -> [Option<String>; 5] {
    let show = "printf %s \"${NIX_ENFORCE_PURITY-unset}\"";
    let text = |out: std::process::Output| {
        assert!(out.status.success(), "{out:?}");
        // Setup itself always has it.
        assert_ne!(out.stderr, b"\n", "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        (text != "unset").then_some(text)
    };
    let argv = ["/bin/sh", "-c", show];
    let captured = |env: jdix_nix_build::DevShellEnv| {
        // The shell's own output is only in the sandbox, the inputs are not.
        let flags = &env.variables["NIX_LDFLAGS"];
        assert!(
            flags.starts_with("-L") && flags.ends_with("-tool/lib"),
            "{flags}"
        );
        env.variables.get("NIX_ENFORCE_PURITY").cloned()
    };
    // Setup and the command are in two sandboxes here.
    let status = |value: &str| {
        let check = format!("[[ ${{NIX_ENFORCE_PURITY-unset}} == {value} ]]");
        let status = plan.status_trusted(&["/bin/sh", "-c", &check]).unwrap();
        status.success()
    };
    let other = ["unset", "0", "1"].into_iter().find(|value| status(value));
    let other = other.expect("a value that the status shows");
    [
        text(plan.run_trusted(&argv).unwrap()),
        text(plan.run_trusted_with_hook(&argv).unwrap()),
        (other != "unset").then(|| other.to_owned()),
        captured(plan.capture_env().unwrap()),
        captured(plan.capture_env_reused(inputs).unwrap()),
    ]
}

#[test]
fn a_shell_only_has_the_purity_setting_that_it_declares() {
    use std::os::unix::fs::DirBuilderExt;

    let temp = TempDir::from(tempfile::tempdir().unwrap());
    let (mut closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1]) {
        return;
    }
    fs::write(objects[0].path.join("setup"), SETUP).unwrap();
    // Relocation needs a private chain of directories.
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let inputs = temp.path().canonicalize().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let drv_path = closure.drv_path.clone();
    let json = &mut closure.derivations.get_mut(&drv_path).unwrap().json;
    json["env"]["shellHook"] = json!(":");
    let plain = json["env"].clone();
    for value in [None, Some("0"), Some("1")] {
        let root = closure.derivations.get_mut(&drv_path).unwrap();
        root.json["env"] = plain.clone();
        if let Some(value) = value {
            root.json["env"]["NIX_ENFORCE_PURITY"] = json!(value);
        }
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let expected = value.map(str::to_owned);
        for seen in seen(&plan, &inputs) {
            assert_eq!(seen, expected, "{value:?}");
        }
        // This one records what setup left, like `nix print-dev-env`.
        assert_eq!(
            plan.environment_trusted().unwrap().variables["NIX_ENFORCE_PURITY"],
            ShellVariable::Exported(value.unwrap_or("1").into())
        );
    }

    // A hook runs like the command, and what it sets stays.
    let root = closure.derivations.get_mut(&drv_path).unwrap();
    root.json["env"] = plain.clone();
    root.json["env"]["shellHook"] =
        json!("[[ ! -v NIX_ENFORCE_PURITY ]] || exit 9; export NIX_ENFORCE_PURITY=1");
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let [command, hooked, ..] = seen(&plan, &inputs);
    assert_eq!((command, hooked.as_deref()), (None, Some("1")));

    // The same with structured attributes. One at the top counts as declared, too. That
    // it reaches the shell is not tested: this setup only exports what is in `env`.
    for (value, at_the_top) in [(None, false), (Some("1"), false), (Some("1"), true)] {
        let root = closure.derivations.get_mut(&drv_path).unwrap();
        let mut attrs = plain.clone();
        attrs.as_object_mut().unwrap().remove("out");
        attrs["outputs"] = json!(["out"]);
        attrs["env"] = json!({"PLAIN": "1"});
        if let Some(value) = value {
            let place = if at_the_top {
                &mut attrs
            } else {
                &mut attrs["env"]
            };
            place["NIX_ENFORCE_PURITY"] = json!(value);
        }
        root.json["structuredAttrs"] = attrs;
        root.json["env"] = json!({"out": root.outputs["out"]});
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let env = plan.capture_env().unwrap();
        assert_eq!(
            env.variables.get("NIX_ENFORCE_PURITY").map(String::as_str),
            value,
            "at the top: {at_the_top}"
        );
    }
}
