use super::*;

#[test]
fn development_commands_reject_pass_as_file_for_setup_bindings_and_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    for key in ["shellHook", "out", "stdenv"] {
        closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
            json!(key);
        assert!(matches!(
            DevShellPlan::new(&closure, &objects),
            Err(BuildError::Unsupported(reason)) if reason == format!("passAsFile for {key}")
        ));
    }
}

#[test]
fn ordinary_values_can_be_planned_as_files_without_executing_setup() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
        json!("MESSAGE BIN_DIR");
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(plan.shell_hook(), Some(HOOK));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn each_shell_gets_literal_files_before_setup_without_exporting_their_contents() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let env = &mut closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"];
    env["passAsFile"] = json!("MESSAGE BIN_DIR LONG");
    env["LONG"] = json!("x".repeat(140_000));
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ -z ${MESSAGE+x} && -z ${LONG+x} && -z ${BIN_DIR+x} ]]
[[ $MESSAGEPath == /build/.attr-* && $(<"$MESSAGEPath") == 'literal $(exit 77)' ]]
[[ $(<"$BIN_DIRPath") == /build/out/bin ]]
long=$(<"$LONGPath")
[[ ${#long} -eq 140000 ]]
printf '%s' changed > "$MESSAGEPath"
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    for _ in 0..2 {
        let result = plan
            .run_trusted(&["/bin/sh", "-c", r#"printf '%s' "$(<"$MESSAGEPath")""#])
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"changed");
    }
}

#[test]
fn development_commands_plan_reference_graphs_and_reject_names_a_shell_uses() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, mut objects) = fixture(temp.path());
    let root = closure.drv_path.clone();
    let tool = objects[2].store_path.clone();
    let mut set = |json: serde_json::Value| {
        closure.derivations.get_mut(&root).unwrap().json = json;
        closure.clone()
    };
    let (original, _) = fixture(temp.path());
    let original = original.derivations[&root].json.clone();

    let mut json = original.clone();
    json["env"]["exportReferencesGraph"] = json!(format!("graph {tool}"));
    DevShellPlan::new(&set(json.clone()), &objects).unwrap();
    // The shell creates its output there.
    json["env"]["exportReferencesGraph"] = json!(format!("out {tool}"));
    assert!(matches!(
        DevShellPlan::new(&set(json), &objects),
        Err(BuildError::Unsupported(reason)) if reason == "exportReferencesGraph named out"
    ));

    let structured = |graphs: serde_json::Value| {
        let mut json = original.clone();
        let mut attrs = json["env"].take();
        let out = attrs.as_object_mut().unwrap().remove("out").unwrap();
        attrs["outputs"] = json!(["out"]);
        attrs["exportReferencesGraph"] = graphs;
        json["structuredAttrs"] = attrs;
        json["env"] = json!({ "out": out });
        json
    };
    for name in [
        "shellHook",
        "HOME",
        "env",
        "stdenv",
        "outputs",
        "TMPDIR",
        "TMP",
        "TEMP",
        "TEMPDIR",
    ] {
        let expected = format!("exportReferencesGraph named {name}");
        assert!(matches!(
            DevShellPlan::new(&set(structured(json!({ name: tool }))), &objects),
            Err(BuildError::Unsupported(reason)) if reason == expected
        ));
    }
    for (name, expected) in [
        ("PATH", "PATH"),
        ("BASH_ENV", "shell startup variable BASH_ENV"),
    ] {
        assert!(matches!(
            DevShellPlan::new(&set(structured(json!({ name: tool }))), &objects),
            Err(BuildError::Unsupported(reason)) if reason == expected
        ));
    }
    // The exported object must be the verified one.
    let closure = set(structured(json!({ "graph": tool })));
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(error) if error.to_string().contains("does not have its NAR hash")
    ));
    fs::remove_dir_all(&objects[2].path).unwrap();
    fs::write(&objects[2].path, "hi\n").unwrap();
    objects[2].nar_hash = "sha256:1xmr8jicvzszfzpz46g37mlpvbzjl2wpwvl2b05psipssyp1sm8h".into();
    // Its derivation is part of the closure and input-addressed.
    DevShellPlan::new(&closure, &objects).unwrap();
}
