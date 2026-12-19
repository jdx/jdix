use super::*;
use mise_pkg_nix_build::{DevEnvironment, ShellVariable};
use std::os::unix::fs::DirBuilderExt;

fn private_dir(path: &Path) -> std::path::PathBuf {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    path.canonicalize().unwrap()
}

#[test]
fn inputs_relocate_for_the_host_and_rewrite_a_captured_environment() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    fs::write(
        objects[2].path.join("bin/greet"),
        format!("#!{}/bin/sh\n", objects[1].store_path),
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let mut inputs: Vec<_> = plan.inputs().map(|o| o.store_path.clone()).collect();
    inputs.sort();
    let mut expected: Vec<_> = objects.iter().map(|o| o.store_path.clone()).collect();
    expected.sort();
    assert_eq!(inputs, expected);

    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let prefix = private_dir(&temp.path().join("p"));
    let report = plan.relocate_inputs(&prefix, &prefix).unwrap();
    report.verify_at(&prefix).unwrap();
    let host: BTreeMap<_, _> = report
        .objects
        .iter()
        .map(|o| (o.source.store_path.clone(), o.path.clone()))
        .collect();
    assert_eq!(host.len(), 3);
    let boot = &host[&objects[1].store_path];
    let tool = &host[&objects[2].store_path];
    assert!(boot.starts_with(&prefix) && tool.starts_with(&prefix));
    // Files in the relocated inputs name the other relocated objects.
    assert_eq!(
        fs::read_to_string(tool.join("bin/greet")).unwrap(),
        format!("#!{}/bin/sh\n", boot.display())
    );

    let outside = "/nix/store/cccccccccccccccccccccccccccccccc-outside";
    let tool_store = &objects[2].store_path;
    let mut environment = DevEnvironment::default();
    environment.variables.insert(
        "PATH".into(),
        ShellVariable::Exported(format!("{tool_store}/bin:{outside}/bin")),
    );
    environment
        .functions
        .insert("f".into(), format!("{{ \n    {tool_store}/bin/greet\n}}"));
    environment.relocate(&report).unwrap();
    assert_eq!(
        environment.variables["PATH"],
        ShellVariable::Exported(format!("{}/bin:{outside}/bin", tool.display()))
    );
    assert_eq!(
        environment.functions["f"],
        format!("{{ \n    {}/bin/greet\n}}", tool.display())
    );
    mise_pkg_relocate::remove_tree(&prefix).unwrap();
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn captures_the_environment_setup_left_without_running_the_hook() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
# Setup sees the hook, as with nix print-dev-env, and may extend it.
[[ $shellHook == "echo should-not-run; exit 42" && $mise_dev_hook == "from derivation" ]]
shellHook+="; echo from-setup"
export PATH="$nativeBuildInputs/bin"
export QUOTED='it'\''s "$(exit 7)" `x` $HOME'
plain=$'two\nlines \\ $PATH'
declare -a list=('a b' '' $'c\nd' '$(exit 8)')
declare -a none=()
declare -A map=([@]=at [$'new\nline']='$x' ['a b']="$out")
greet() { printf '%s\n' "hi \"$1\" \$PATH"; }
trap 'echo debug-trap' DEBUG
echo setup-diagnostic
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    for _ in 0..2 {
        let environment = plan.environment_trusted().unwrap();
        let variables = &environment.variables;
        let exported = |value: &str| ShellVariable::Exported(value.into());
        let text = |value: &str| value.to_owned();
        assert_eq!(
            variables["shellHook"],
            exported(&format!("{HOOK}; echo from-setup"))
        );
        assert_eq!(variables["IN_NIX_SHELL"], exported("pure"));
        assert_eq!(variables["INSTALL_PREFIX"], exported("/build/out"));
        assert_eq!(variables["BIN_DIR"], exported("/build/out/bin"));
        assert_eq!(variables["MESSAGE"], exported("literal $(exit 77)"));
        assert_eq!(variables["mise_dev_hook"], exported("from derivation"));
        assert_eq!(variables["HOME"], exported("/build"));
        assert_eq!(
            variables["PATH"],
            exported(&format!("{}/bin", objects[2].store_path))
        );
        assert_eq!(
            variables["QUOTED"],
            exported(r#"it's "$(exit 7)" `x` $HOME"#)
        );
        assert_eq!(
            variables["plain"],
            ShellVariable::Var(text("two\nlines \\ $PATH"))
        );
        assert_eq!(
            variables["list"],
            ShellVariable::Array(vec![text("a b"), text(""), text("c\nd"), text("$(exit 8)")])
        );
        assert_eq!(variables["none"], ShellVariable::Array(vec![]));
        assert_eq!(
            variables["map"],
            ShellVariable::Associative(BTreeMap::from([
                (text("@"), text("at")),
                (text("new\nline"), text("$x")),
                (text("a b"), text("/build/out")),
            ]))
        );
        for internal in ["RANDOM", "BASHPID", "mise_dev_argv", "mise_capture_fd"] {
            assert!(!variables.contains_key(internal), "{internal}");
        }
        assert_eq!(
            environment.functions,
            BTreeMap::from([(
                text("greet"),
                text("{ \n    printf '%s\\n' \"hi \\\"$1\\\" \\$PATH\"\n}")
            )])
        );
        let out = &environment.outputs["out"];
        assert_eq!(out.path, "/build/out");
        assert_eq!(
            out.store_path,
            closure.derivations[&closure.drv_path].outputs["out"]
        );
    }

    // Redirecting stdout in setup does not reach the record stream.
    fs::write(objects[0].path.join("setup"), "exec >/dev/null; kept=1").unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let environment = plan.environment_trusted().unwrap();
    assert_eq!(
        environment.variables["kept"],
        ShellVariable::Var("1".into())
    );

    // Setup that fails, exits early or replaces the shell captures nothing.
    for setup in ["set +e; return 31", "exit 0", "exec /bin/sh -c 'exit 0'"] {
        fs::write(objects[0].path.join("setup"), setup).unwrap();
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let result = plan.environment_trusted();
        assert!(
            matches!(
                result,
                Err(BuildError::Failed(_)) | Err(BuildError::Invalid(_))
            ),
            "{setup}: {result:?}"
        );
    }
}
