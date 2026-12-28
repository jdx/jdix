#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_nix_build::{BuildError, BuildPlan, Input, StagedInput};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use tempfile::TempDir;

#[path = "support/terminal.rs"]
mod terminal;

const DRV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo.drv";
const TOOL_DRV: &str = "ffffffffffffffffffffffffffffffff-tool.drv";
const TOOL: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
const SCRIPT: &str = "cccccccccccccccccccccccccccccccc-script";
/// `builtins.placeholder "out"` in official Nix 2.36.
const PLACEHOLDER: &str = "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9";

// A concurrent fork can briefly inherit the writable descriptor while
// another test copies its shell. Linux then rejects exec with ETXTBSY.
static SHELL_FIXTURE: Mutex<()> = Mutex::new(());

// Recent macOS releases kill a copy of a platform binary such as /bin/sh at
// exec with SIGKILL. An ad hoc signature lets the copy run like any local tool.
#[cfg(target_os = "macos")]
fn sign_copied_platform_binary(path: &std::path::Path) {
    let status = std::process::Command::new("/usr/bin/codesign")
        .env_clear()
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "codesign failed for {}", path.display());
}

#[cfg(not(target_os = "macos"))]
fn sign_copied_platform_binary(_: &std::path::Path) {}

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    _tmp: TempDir,
    store: PathBuf,
    json: Value,
    inputs: Vec<StagedInput>,
}

impl Fixture {
    fn new(script: &str) -> Self {
        // One failed test must not fail every later fixture with PoisonError.
        let guard = SHELL_FIXTURE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let tool = store.join("tool");
        fs::create_dir_all(tool.join("bin")).unwrap();
        fs::copy("/bin/sh", tool.join("bin/sh")).unwrap();
        sign_copied_platform_binary(&tool.join("bin/sh"));
        let source = store.join("script");
        fs::write(&source, script).unwrap();
        let os = if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        let system = format!("{}-{os}", std::env::consts::ARCH);
        let json = serde_json::from_str(
            &include_str!("fixtures/simple.json").replace("x86_64-linux", &system),
        )
        .unwrap();
        let inputs = vec![
            StagedInput {
                input: Input::Output {
                    drv: TOOL_DRV.into(),
                    output: "out".into(),
                },
                store_name: TOOL.into(),
                path: tool,
                closure: Default::default(),
                receipt_sha256: [1; 32],
            },
            StagedInput {
                input: Input::Source(SCRIPT.into()),
                store_name: SCRIPT.into(),
                path: source,
                closure: Default::default(),
                receipt_sha256: [2; 32],
            },
        ];
        Self {
            _guard: guard,
            _tmp: tmp,
            store,
            json,
            inputs,
        }
    }

    fn plan(&self) -> Result<BuildPlan, BuildError> {
        BuildPlan::from_json(
            &serde_json::to_vec(&self.json).unwrap(),
            &self.store,
            &self.inputs,
        )
    }
}

#[test]
fn a_builder_gets_no_terminal() {
    let Some(shown) = terminal::rerun() else {
        let f = Fixture::new(&format!("{}\necho > \"$out\"", terminal::PROBE));
        f.plan().unwrap().execute_trusted().unwrap();
        return;
    };
    terminal::check(&shown, 1);
}

#[test]
fn builds_at_final_path_and_rewrites_child_invocations() {
    let mut f = Fixture::new(
        r#"
        test "$PWD" = "$TMPDIR"
        test "$NIX_BUILD_TOP" = "$PWD"
        test -z "${USER+x}"
        test "$HOME" = /homeless-shelter
        test "$PATH" = /path-not-set
        test "$DEP" = "$NIX_STORE/tool"
        test "$builder" = "$DEP/bin/sh"
        test "$1" = "$DEP:$out"
        "$DEP/bin/sh" -c 'printf "%s" "$out" > "$out"'
    "#,
    );
    let drv = &mut f.json["derivations"][DRV];
    let arg = json!(format!(
        "/nix/store/{TOOL}:{}",
        drv["env"]["out"].as_str().unwrap()
    ));
    drv["args"].as_array_mut().unwrap().push(arg);
    let plan = f.plan().unwrap();
    let path = plan.output_path();
    let id = plan.recipe_id().to_owned();
    assert!(!path.exists());
    let built = plan.execute_trusted().unwrap();
    assert_eq!(built.path, path);
    assert_eq!(built.recipe_id, id);
    assert_eq!(fs::read_to_string(&path).unwrap(), path.to_str().unwrap());
    assert!(!path.parent().unwrap().join("work").exists());
    assert!(matches!(
        f.plan().unwrap().execute_trusted(),
        Err(BuildError::Occupied(_))
    ));
    assert!(path.exists());
}

#[test]
fn resolves_the_output_placeholder_to_the_private_output() {
    let mut f = Fixture::new(
        r#"
        test "$1" = "$out"
        test "$prefix" = "$out/bin"
        printf "%s" "$1" > "$1"
    "#,
    );
    let drv = &mut f.json["derivations"][DRV];
    drv["args"].as_array_mut().unwrap().push(json!(PLACEHOLDER));
    drv["env"]["prefix"] = json!(format!("{PLACEHOLDER}/bin"));
    let plan = f.plan().unwrap();
    let path = plan.output_path();
    plan.execute_trusted().unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), path.to_str().unwrap());
}

#[test]
fn identity_covers_staging_prefix_receipts_and_plan_but_ignores_input_order() {
    let other = Fixture::new(":").plan().unwrap();
    let mut f = Fixture::new(":");
    let plan = f.plan().unwrap();
    assert_eq!(plan.recipe_id().len(), 64);
    assert_ne!(other.recipe_id(), plan.recipe_id());
    f.inputs.reverse();
    assert_eq!(f.plan().unwrap().output_path(), plan.output_path());
    f.inputs[0].receipt_sha256[31] ^= 1;
    let changed = f.plan().unwrap();
    assert_ne!(changed.recipe_id(), plan.recipe_id());
    f.json["derivations"][DRV]["env"]["attr"] = json!("changed");
    assert_ne!(f.plan().unwrap().recipe_id(), changed.recipe_id());
}

#[test]
fn hashes_contents_and_accepts_links_into_staged_inputs() {
    fn build(value: &str) -> [u8; 32] {
        let f = Fixture::new(&format!(
            r#"
            /bin/mkdir "$out"
            printf '%s' '{value}' > "$out/file"
            /bin/ln -s file "$out/link"
        "#
        ));
        f.plan().unwrap().execute_trusted().unwrap().tree_sha256
    }
    assert_eq!(build("one"), build("one"));
    assert_ne!(build("one"), build("two"));
    let f = Fixture::new(r#"/bin/mkdir "$out"; /bin/ln -s "$DEP/bin/sh" "$out/tool""#);
    f.plan().unwrap().execute_trusted().unwrap();
    drop(f);
    for target in [
        "/dev/null",
        "/proc/mounts",
        "/etc/zoneinfo/UTC",
        "/var/lib/cups",
        "/run/systemd/resolve/stub-resolv.conf",
        "/run/systemd/resolve/resolv.conf",
        "/run/opengl-driver/share/egl/egl_external_platform.d/",
        "/etc/environment",
    ] {
        let f = Fixture::new(&format!(
            r#"/bin/mkdir "$out"; /bin/ln -s {target} "$out/link""#
        ));
        let built = f.plan().unwrap().execute_trusted().unwrap();
        let kept = fs::read_link(built.path.join("link")).unwrap();
        assert_eq!(kept.as_os_str(), target);
    }
    for script in [
        r#"/bin/ln -s "$DEP/bin/sh" "$out""#,
        r#"/bin/ln -s "$DEP" "$out""#,
    ] {
        let f = Fixture::new(script);
        let built = f.plan().unwrap().execute_trusted().unwrap();
        assert!(built.path.symlink_metadata().unwrap().is_symlink());
    }
}

#[test]
fn failures_never_publish_or_keep_partial_results() {
    for script in [
        r#"echo partial > "$out"; exit 7"#,
        ":",
        r#"/bin/mkdir "$out"; /bin/ln -s /bin/sh "$out/escape""#,
        r#"/bin/ln -s /bin/sh "$out""#,
        r#"/bin/ln -s /dev/null "$out""#,
        r#"/bin/ln -s /etc/environment "$out""#,
        // Never at /nix/store, so it would lead somewhere else.
        r#"/bin/mkdir "$out"; /bin/ln -s ../../../etc/environment "$out/link""#,
        r#"/bin/mkdir "$out"; /bin/ln -s /dev//null "$out/unit""#,
        r#"/bin/ln -s ../tool/bin/sh "$out""#,
        r#"printf '%s' "$NIX_BUILD_TOP/file" > "$out""#,
        r#"printf '%s' '/nix/store/unavailable' > "$out""#,
    ] {
        let f = Fixture::new(script);
        let plan = f.plan().unwrap();
        let path = plan.output_path();
        let error = plan.execute_trusted().unwrap_err();
        assert!(
            matches!(error, BuildError::Failed(_) | BuildError::Output(_)),
            "{script}: {error:?}"
        );
        assert!(!path.parent().unwrap().exists());
    }
}

#[test]
fn rejects_missing_mismatched_and_extra_bindings() {
    let mut f = Fixture::new(":");
    let original = f.inputs.clone();
    f.inputs.pop();
    assert!(f.plan().is_err());
    f.inputs = original.clone();
    f.inputs[1].store_name = TOOL.into();
    assert!(f.plan().is_err());
    f.inputs = original.clone();
    f.inputs[0].input = Input::Output {
        drv: TOOL_DRV.into(),
        output: "dev".into(),
    };
    assert!(f.plan().is_err());
    f.inputs = original.clone();
    f.inputs.push(original[0].clone());
    assert!(f.plan().is_err());
    f.inputs = original;
    f.inputs[0].path = "/bin".into();
    assert!(f.plan().is_err());
}

#[test]
fn rejects_unsupported_derivations_during_planning() {
    let mut f = Fixture::new(":");
    let json = f.json.clone();
    for (field, value) in [
        ("/version", json!(3)),
        ("/system", json!("foreign-system")),
        ("/outputs/dev", json!({"path": "other"})),
        ("/outputs/out/hash", json!("sha256:fixed")),
        ("/outputs/out/path", json!(null)),
        ("/structuredAttrs", json!({})),
        ("/env/out", json!("/tmp/elsewhere")),
        ("/env/passAsFile", json!("attr")),
        (
            "/env/exportReferencesGraph",
            json!(format!("graph /nix/store/{TOOL}")),
        ),
        ("/env/allowedReferences", json!("")),
        ("/env/allowedRequisites", json!("")),
        ("/env/disallowedReferences", json!("out")),
        ("/env/disallowedRequisites", json!("out")),
        ("/env/__noChroot", json!("1")),
        // Seatbelt cannot confine it to loopback, see the README.
        ("/env/__darwinAllowLocalNetworking", json!("1")),
        ("/env/__structuredAttrs", json!("1")),
        ("/env/__unknown", json!("1")),
        ("/env/__combined", json!("1")),
        ("/env/__CRANE_HOST_CC", json!("cc")),
        ("/env/__EGL_VENDOR_LIBRARY", json!("/share")),
        ("/env/requiredSystemFeatures", json!("recursive-nix")),
        ("/env/DEP", json!(format!("/nix/store/{TOOL}-unknown"))),
        ("/args/1", json!("/nix/store/not-bound")),
        ("/builder", json!("/bin/sh")),
        (
            "/builder",
            json!(format!("/nix/store/{TOOL}/../tool/bin/sh")),
        ),
    ] {
        f.json = json.clone();
        let (parent, key) = field.rsplit_once('/').unwrap();
        let drv = &mut f.json["derivations"][DRV];
        if key == "builder" {
            drv["env"]["builder"] = value.clone();
        }
        let parent = drv.pointer_mut(parent).unwrap();
        if parent.is_array() {
            parent[key.parse::<usize>().unwrap()] = value;
        } else {
            parent[key] = value;
        }
        assert!(f.plan().is_err(), "unexpectedly supported {field}");
    }
    f.json = json;
    f.json["derivations"][DRV]["inputs"]["drvs"][TOOL_DRV]["dynamicOutputs"] = json!({"out":{}});
    assert!(f.plan().is_err());
}

#[test]
fn accepts_empty_reference_denylists() {
    let mut f = Fixture::new(":");
    let env = &mut f.json["derivations"][DRV]["env"];
    env["disallowedReferences"] = json!("");
    env["disallowedRequisites"] = json!("");
    f.plan().unwrap();
}

#[test]
fn accepts_a_disabled_no_chroot() {
    // Nix 2.36 lowers __noChroot = false to "", as nixpkgs github-runner
    // does on Linux. "1" stays unsupported.
    let mut f = Fixture::new(":");
    f.json["derivations"][DRV]["env"]["__noChroot"] = json!("");
    f.plan().unwrap();
}

#[test]
fn accepts_attributes_only_nixpkgs_builders_read() {
    // nixpkgs' TeX Live environments set these for their build script.
    let mut f = Fixture::new(":");
    for (combine, format) in [("1", ""), ("", "pdftex")] {
        let env = &mut f.json["derivations"][DRV]["env"];
        env["__combine"] = json!(combine);
        env["__formatsOf"] = json!(format);
        f.plan().unwrap();
    }
}

#[test]
fn passes_on_plain_attributes_that_start_with_two_underscores() {
    // As a Nix 2.36 probe showed for each: the builder gets the variable.
    let names = [
        "__EGL_VENDOR_LIBRARY_DIRS",
        "__CRANE_EXPORT_CARGO_BUILD_TARGET",
        "__CRANE_EXPORT_CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER",
        "__structuredArgs",
        "__structuredAttres",
        "__darwinAlowLocalNetworking",
    ];
    let script: String = names
        .iter()
        .map(|name| format!(r#"echo "{name}=${name}" >> "$out"; "#))
        .collect();
    let mut f = Fixture::new(&script);
    let mut expected = String::new();
    for name in names {
        let value = format!("value of {name}");
        expected += &format!("{name}={value}\n");
        f.json["derivations"][DRV]["env"][name] = json!(value);
    }
    let built = f.plan().unwrap().execute_trusted().unwrap();
    assert_eq!(fs::read_to_string(built.path).unwrap(), expected);
}

#[test]
fn rejects_references_crossing_a_read_boundary() {
    let f = Fixture::new(":");
    let work = f.plan().unwrap().output_path().with_file_name("work");
    // Start the reference four bytes before the first buffer fills.
    let width = 16384 + work.as_os_str().len() - 5;
    fs::write(
        f.store.join("script"),
        format!(r#"printf '%{width}s/nix/store/missing' x > "$out""#),
    )
    .unwrap();
    assert!(matches!(
        f.plan().unwrap().execute_trusted(),
        Err(BuildError::Output(_))
    ));
}

#[test]
fn tree_digest_tracks_directory_permissions() {
    fn build(mode: &str) -> [u8; 32] {
        let f = Fixture::new(&format!(
            r#"/bin/mkdir -p "$out/bin"; /bin/chmod {mode} "$out/bin""#
        ));
        f.plan().unwrap().execute_trusted().unwrap().tree_sha256
    }
    assert_eq!(build("755"), build("755"));
    assert_ne!(build("755"), build("700"));
}

#[test]
fn shared_artifact_requires_matching_name_path_and_receipt() {
    let mut f = Fixture::new(r#"echo ok > "$out""#);
    let second = "11111111111111111111111111111111-alternate.drv";
    let drvs = &mut f.json["derivations"][DRV]["inputs"]["drvs"];
    drvs[second] = drvs[TOOL_DRV].clone();
    let mut alias = f.inputs[0].clone();
    alias.input = Input::Output {
        drv: second.into(),
        output: "out".into(),
    };
    f.inputs.push(alias.clone());
    f.plan().unwrap().execute_trusted().unwrap();

    f.inputs[2].receipt_sha256[0] ^= 1;
    assert!(f.plan().is_err());
    f.inputs[2] = alias.clone();
    f.inputs[2].store_name = format!("{TOOL}-other");
    assert!(f.plan().is_err());
    f.inputs[2] = alias;
    f.inputs[2].path = f.store.join("tool/bin");
    assert!(f.plan().is_err());
}

#[test]
fn follows_builder_and_output_links_only_through_verified_closure() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new(r#"/bin/mkdir "$out"; /bin/ln -s "$DEP/bin/sh" "$out/sh""#);
    let shell = f.store.join("tool/bin/sh");
    let runtime = f.store.join("runtime");
    fs::rename(&shell, &runtime).unwrap();
    symlink("../../runtime", &shell).unwrap();
    assert!(f.plan().is_err());
    f.inputs[0].closure.insert(runtime.clone());
    let built = f.plan().unwrap().execute_trusted().unwrap();
    assert_eq!(built.path.join("sh").canonicalize().unwrap(), runtime);
}

#[test]
fn accepts_a_direct_input_that_is_itself_a_verified_link() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new(r#"echo ok > "$out""#);
    let target = f.store.join("shell-package");
    fs::rename(&f.inputs[0].path, &target).unwrap();
    symlink(&target, &f.inputs[0].path).unwrap();
    assert!(f.plan().is_err());
    f.inputs[0].closure.insert(target);
    f.plan().unwrap().execute_trusted().unwrap();
}

#[test]
fn rejects_alias_outside_closure_even_when_final_target_is_allowed() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new(r#"/bin/mkdir "$out"; /bin/ln -s "$NIX_STORE/alias/bin/sh" "$out/sh""#);
    symlink(&f.inputs[0].path, f.store.join("alias")).unwrap();
    assert!(matches!(
        f.plan().unwrap().execute_trusted(),
        Err(BuildError::Output(_))
    ));

    let shell = f.store.join("tool/bin/sh");
    fs::rename(&shell, f.store.join("tool/bin/real")).unwrap();
    symlink("../../alias/bin/real", &shell).unwrap();
    assert!(f.plan().is_err());
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_plan_checks_metadata_and_keeps_isolation_distinct() {
    let f = Fixture::new("exit 1");
    let derivation = f.json["derivations"][DRV].clone();
    let mut runtime = jdix_nix_runtime::DerivationPlan {
        drv_path: format!("/nix/store/{DRV}"),
        outputs: [(
            "out".into(),
            derivation["env"]["out"].as_str().unwrap().to_owned(),
        )]
        .into(),
        derivation,
    };
    let prepare = |plan: &jdix_nix_runtime::DerivationPlan| {
        BuildPlan::from_runtime(plan, &f.store, &f.inputs)
    };
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(matches!(prepare(&runtime), Err(BuildError::Unsupported(_))));
        return;
    }
    let isolated = prepare(&runtime).unwrap();
    assert_ne!(isolated.recipe_id(), f.plan().unwrap().recipe_id());
    assert!(!isolated.output_path().parent().unwrap().exists());
    assert!(BuildPlan::from_runtime(&runtime, &f.store, &[]).is_err());

    runtime.drv_path = DRV.into();
    assert!(matches!(prepare(&runtime), Err(BuildError::Invalid(_))));
    runtime.drv_path = format!("/nix/store/{DRV}");
    runtime
        .outputs
        .insert("out".into(), format!("/nix/store/{TOOL}"));
    assert!(matches!(prepare(&runtime), Err(BuildError::Invalid(_))));
    runtime.derivation["outputs"]["out"] = json!({"method":"flat","hash":"sha256:fixed"});
    assert!(matches!(prepare(&runtime), Err(BuildError::Unsupported(_))));
}

#[test]
fn binding_commits_to_complete_relocation_report() {
    use jdix_relocate::{RelocatedObject, Report, StoreObject, TRANSFORM_VERSION};
    let f = Fixture::new(":");
    let mut report = Report {
        transform_version: TRANSFORM_VERSION,
        objects: f
            .inputs
            .iter()
            .map(|input| RelocatedObject {
                source: StoreObject {
                    store_path: format!("/nix/store/{}", input.store_name),
                    nar_hash: format!("sha256:{}", "0".repeat(52)),
                },
                path: input.path.clone(),
                tree_sha256: input.receipt_sha256,
            })
            .collect(),
        ..Report::default()
    };
    let path = format!("/nix/store/{TOOL}");
    let bind =
        |report: &Report| StagedInput::from_relocation(f.inputs[0].input.clone(), &path, report);
    let staged = bind(&report).unwrap();
    assert_eq!(staged.path, f.inputs[0].path);
    assert_eq!(staged.closure, [f.inputs[1].path.clone()].into());
    report.objects.reverse();
    assert_eq!(bind(&report).unwrap().receipt_sha256, staged.receipt_sha256);
    report.objects[0].tree_sha256[31] ^= 1;
    assert_ne!(bind(&report).unwrap().receipt_sha256, staged.receipt_sha256);
    assert!(StagedInput::from_relocation(Input::Source(SCRIPT.into()), &path, &report).is_err());
    report.transform_version += 1;
    assert!(bind(&report).is_err());
    report.transform_version = TRANSFORM_VERSION;
    report.objects[0].path = report.objects[1].path.clone();
    assert!(bind(&report).is_err());
    report.objects.pop();
    assert!(bind(&report).is_err());
}
