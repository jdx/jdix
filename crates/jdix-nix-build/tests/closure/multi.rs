//! Derivations with several outputs: `app` (`out`, `doc`) uses `dev` of
//! `lib` (`out`, `dev`), whose header refers to `out`.
use super::*;

const SCRIPT2: &str = "/nix/store/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk-multi.sh";
const LIB_DRV: &str = "/nix/store/dddddddddddddddddddddddddddddddd-lib.drv";
const LIB: &str = "/nix/store/ffffffffffffffffffffffffffffffff-lib";
/// Another object with the name of lib's `out`.
const LIB2: &str = "/nix/store/llllllllllllllllllllllllllllllll-lib";
const LIB_DEV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-lib-dev";
const APP_DRV: &str = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-app.drv";
const APP: &str = "/nix/store/iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii-app";
const APP_DOC: &str = "/nix/store/jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj-app-doc";

const MULTI_SCRIPT: &str = r#"set -eu
bin=/nix/store/11111111111111111111111111111111-busybox/bin
case "$role" in
lib)
  $bin/mkdir -p "$out/lib" "$dev/include"
  echo 'built lib' > "$out/lib/libx"
  printf '#define LIBX "%s/lib/libx"\n' "$out" > "$dev/include/x.h"
  ;;
app)
  $bin/mkdir -p "$out/share" "$doc"
  IFS= read -r line < "$libdev/include/x.h"
  printf '%s\n' "$line" > "$out/share/x.h"
  printf 'docs for %s\n' "$out" > "$doc/README"
  ;;
esac
"#;

/// A derivation with the given outputs, built by `MULTI_SCRIPT`.
fn multi(name: &str, outputs: &[(&str, &str)], env: Value, drvs: &[(&str, &[&str])]) -> Value {
    let mut drv = derivation(name, Some(outputs[0].1), env, &[], &[SCRIPT2]);
    drv["args"] = json!([SCRIPT2]);
    let names: Vec<_> = outputs.iter().map(|(name, _)| *name).collect();
    drv["env"]["outputs"] = json!(names.join(" "));
    let mut declared = serde_json::Map::new();
    for (output, path) in outputs {
        drv["env"][*output] = json!(path);
        declared.insert((*output).into(), json!({ "path": base(path) }));
    }
    drv["outputs"] = Value::Object(declared);
    let mut inputs = serde_json::Map::new();
    for (input, outputs) in drvs {
        inputs.insert(
            base(input).into(),
            json!({ "outputs": outputs, "dynamicOutputs": {} }),
        );
    }
    drv["inputs"]["drvs"] = Value::Object(inputs);
    drv
}

/// `app` uses these outputs of `lib`.
fn multi_closure(lib_outputs: &[&str]) -> FlakeClosure {
    let mut closure = closure();
    let entry = |outputs: &[(&str, &str)], json: Value| ClosureDerivation {
        outputs: outputs
            .iter()
            .map(|(name, path)| ((*name).to_owned(), (*path).to_owned()))
            .collect(),
        json,
    };
    let lib_outputs_list = [("out", LIB), ("dev", LIB_DEV)];
    let lib = multi(
        "lib",
        &lib_outputs_list,
        json!({ "role": "lib" }),
        &[(BUSYBOX_DRV, &["out"])],
    );
    let app_outputs = [("out", APP), ("doc", APP_DOC)];
    let app = multi(
        "app",
        &app_outputs,
        json!({ "role": "app", "stdenv": STDENV, "libdev": LIB_DEV }),
        &[
            (BUSYBOX_DRV, &["out"]),
            (STDENV_DRV, &["out"]),
            (LIB_DRV, lib_outputs),
        ],
    );
    closure
        .derivations
        .insert(LIB_DRV.into(), entry(&lib_outputs_list, lib));
    closure
        .derivations
        .insert(APP_DRV.into(), entry(&app_outputs, app));
    closure.drv_path = APP_DRV.into();
    closure.sources.insert(SCRIPT2.into());
    closure
}

fn populate_multi(cache: &mut FakeCache, shell: &[u8], wanted: &[&str]) {
    populate(cache, shell, wanted);
    if wanted.contains(&SCRIPT2) {
        cache.add(SCRIPT2, Node::File(MULTI_SCRIPT.into(), false), &[]);
    }
    if wanted.contains(&LIB) {
        let lib = Node::Dir(vec![("libx", Node::File(b"cached lib\n".to_vec(), false))]);
        cache.add(LIB, Node::Dir(vec![("lib", lib)]), &[]);
    }
    if wanted.contains(&LIB2) {
        cache.add(LIB2, Node::File(b"elsewhere\n".to_vec(), false), &[]);
    }
    if wanted.contains(&LIB_DEV) {
        let header = format!("#define LIBX \"{LIB}/lib/libx\"\n");
        let include = Node::Dir(vec![("x.h", Node::File(header.into(), false))]);
        cache.add(LIB_DEV, Node::Dir(vec![("include", include)]), &[LIB]);
    }
}

fn plan_multi(
    closure: &FlakeClosure,
    output: Option<&str>,
    cache: &FakeCache,
    dirs: &Dirs,
) -> Result<ClosurePlan, BuildError> {
    ClosurePlan::new(
        closure,
        output,
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new(),
        |key| cache.fetch(key),
    )
}

fn cached(plan: &ClosurePlan) -> Vec<(&str, &str, &str)> {
    let cached = plan.cached().iter();
    cached
        .map(|c| (c.drv.as_str(), c.output.as_str(), c.store_path.as_str()))
        .collect()
}

#[test]
fn a_cached_dev_output_substitutes_with_its_sibling() {
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, b"", &[BUSYBOX, STDENV, SCRIPT2, LIB, LIB_DEV]);
    let dirs = Dirs::new();
    let closure = multi_closure(&["dev"]);
    let plan = plan_multi(&closure, None, &cache, &dirs).unwrap();
    assert_eq!(plan.builds(), [APP_DRV]);
    // Only `dev` was needed. Its reference brought `out` along.
    assert!(cached(&plan).contains(&(LIB_DRV, "dev", LIB_DEV)));
    assert!(
        !cached(&plan)
            .iter()
            .any(|(drv, output, _)| (*drv, *output) == (LIB_DRV, "out"))
    );
    assert!(plan.objects().any(|o| o.store_path == LIB));
    // The requested output defaults to the package's `outputName`.
    assert_eq!((plan.output(), plan.store_path()), ("out", APP));
    let doc = plan_multi(&closure, Some("doc"), &cache, &dirs).unwrap();
    assert_eq!(doc.store_path(), APP_DOC);
    let mut named = closure.clone();
    named.output_name = Some("doc".into());
    let doc = plan_multi(&named, None, &cache, &dirs).unwrap();
    assert_eq!((doc.output(), doc.store_path()), ("doc", APP_DOC));
    // Without a usable outputName, only a named output plans.
    named.output_name = None;
    assert!(matches!(
        plan_multi(&named, None, &cache, &dirs),
        Err(BuildError::Unsupported(m)) if m.contains("outputName")
    ));
    let out = plan_multi(&named, Some("out"), &cache, &dirs).unwrap();
    assert_eq!(out.store_path(), APP);
    assert!(plan_multi(&closure, Some("man"), &cache, &dirs).is_err());
}

#[test]
fn a_partially_cached_derivation_builds_and_keeps_its_cached_outputs() {
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, b"", &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let dirs = Dirs::new();
    let closure = multi_closure(&["dev", "out"]);
    let plan = plan_multi(&closure, None, &cache, &dirs).unwrap();
    assert_eq!(plan.builds(), [LIB_DRV, APP_DRV]);
    // Like Nix, the cached `out` is installed even though lib is built.
    assert!(cached(&plan).contains(&(LIB_DRV, "out", LIB)));
    assert!(plan.objects().any(|o| o.store_path == LIB));

    // The cached output must be the one the derivation declares.
    let mut moved = closure.clone();
    let lib = moved.derivations.get_mut(LIB_DRV).unwrap();
    lib.outputs.insert("out".into(), LIB2.into());
    populate_multi(&mut cache, b"", &[LIB2]);
    let dirs = Dirs::new();
    let error = plan_multi(&moved, None, &cache, &dirs).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.contains("binding")),
        "{error}"
    );

    // Building a content-addressed output is still unsupported.
    let mut floating = closure.clone();
    let lib = floating.derivations.get_mut(LIB_DRV).unwrap();
    lib.json["outputs"]["dev"] = json!({ "method": "nar", "hashAlgo": "sha256" });
    let dirs = Dirs::new();
    let error = plan_multi(&floating, None, &cache, &dirs).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("content-addressed")),
        "{error}"
    );
}

#[test]
fn a_cached_output_reached_through_another_closure_is_reported() {
    // Only lib's missing `dev` is needed, so lib is built. Its cached `out`
    // comes in stdenv's closure, is kept, and is reported as cached once.
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, b"", &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let setup = Node::File(b"stdenv setup\n".to_vec(), false);
    cache.add(STDENV, Node::Dir(vec![("setup", setup)]), &[BUSYBOX, LIB]);
    let dirs = Dirs::new();
    let plan = plan_multi(&multi_closure(&["dev"]), None, &cache, &dirs).unwrap();
    assert_eq!(plan.builds(), [LIB_DRV, APP_DRV]);
    let lib: Vec<_> = cached(&plan)
        .into_iter()
        .filter(|(drv, _, _)| *drv == LIB_DRV)
        .collect();
    assert_eq!(lib, [(LIB_DRV, "out", LIB)]);
}

#[test]
fn a_cached_output_in_the_sandbox_shell_fails_planning_clearly() {
    // Only lib's `dev` is needed and it is missing, so lib is built. Its
    // cached `out` enters the store only with the sandbox shell. The build
    // would have to recreate it where the shell's copy is mounted, so
    // planning fails with that reason rather than an ambiguous output.
    const SHELL: &str = "/nix/store/mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm-shell";
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, b"", &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let sh = Node::Dir(vec![("sh", Node::File(Vec::new(), true))]);
    cache.add(SHELL, Node::Dir(vec![("bin", sh)]), &[LIB]);
    let mut closure = multi_closure(&["dev"]);
    closure.sources.insert(SHELL.into());
    let stdenv = closure.derivations.get_mut(STDENV_DRV).unwrap();
    stdenv.json["env"]["shell"] = json!(format!("{SHELL}/bin/sh"));
    let dirs = Dirs::new();
    let error = plan_multi(&closure, None, &cache, &dirs).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(LIB) && m.contains("own inputs")),
        "{error}"
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builds_missing_outputs_and_relocates_the_requested_one() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, &shell, &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let closure = multi_closure(&["dev", "out"]);
    for (output, path) in [(None, APP), (Some("doc"), APP_DOC)] {
        let dirs = Dirs::new();
        let plan = plan_multi(&closure, output, &cache, &dirs).unwrap();
        let report = plan
            .execute_trusted(
                &mut BuildCache::default(),
                no_upstream,
                &dirs.prefix,
                &dirs.prefix,
            )
            .unwrap();
        let built: Vec<_> = report
            .built
            .iter()
            .map(|b| (b.drv.as_str(), b.output.as_str(), b.store_path.as_str()))
            .collect();
        // The rebuilt `out` of lib is discarded for the cached one.
        assert_eq!(
            built,
            [
                (LIB_DRV, "dev", LIB_DEV),
                (APP_DRV, "doc", APP_DOC),
                (APP_DRV, "out", APP),
            ]
        );
        assert_eq!(report.relocation.objects[0].source.store_path, path);
        let local = |store_path: &str| -> PathBuf {
            let objects = report.relocation.objects.iter();
            let mut found = objects.filter(|o| o.source.store_path == store_path);
            found.next().unwrap().path.clone()
        };
        if output.is_none() {
            // app -> lib (cached), through the built dev header.
            assert_eq!(report.origins[LIB], Origin::Cache);
            assert!(matches!(report.origins[APP], Origin::Built { .. }));
            let header = fs::read_to_string(local(APP).join("share/x.h")).unwrap();
            let lib = local(LIB);
            assert_eq!(
                header,
                format!("#define LIBX \"{}/lib/libx\"\n", lib.display())
            );
            assert_eq!(
                fs::read_to_string(lib.join("lib/libx")).unwrap(),
                "cached lib\n"
            );
        } else {
            // doc -> app -> lib: the sibling comes along.
            let readme = fs::read_to_string(local(APP_DOC).join("README")).unwrap();
            assert_eq!(readme, format!("docs for {}\n", local(APP).display()));
            assert!(report.origins.contains_key(LIB));
        }
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn replay_rechecks_rebuilt_siblings_but_retains_signed_cache_origins() {
    use jdix_nix_build::{LocalBuildReceipt, LocalFlake};
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, &shell, &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let closure = multi_closure(&["dev", "out"]);
    let dirs = Dirs::new();
    let client = cache.client();
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let plan = root
        .plan_recorded(
            &closure,
            "doc",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let (first, receipt) = plan.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
    let path = dirs.builds.parent().unwrap().join("receipt");
    let pin = receipt.publish(&path).unwrap();
    let saved = LocalBuildReceipt::open(&path, pin).unwrap();
    assert_eq!(saved.store_path(), APP_DOC);
    let wrong = Dirs::new();
    assert!(matches!(
        saved.replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&wrong.prefix, &wrong.prefix),
        ),
        Err(BuildError::Invalid(reason)) if reason.contains("selection mismatch")
    ));
    assert_eq!(wrong.prefix.read_dir().unwrap().count(), 0);
    let replay = |dst: &Dirs| {
        saved.replay(
            &root,
            (&closure, "doc"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dst.prefix, &dst.prefix),
        )
    };
    let dst = Dirs::new();
    let second = replay(&dst).unwrap();
    assert_eq!(second.relocation.objects[0].source.store_path, APP_DOC);
    assert_eq!(second.origins[LIB], Origin::Cache);
    assert_eq!(second.origins, first.origins);
    assert_eq!(second.built, first.built);
    assert_eq!(second.cached, first.cached);
    assert_eq!(second.built.len(), 3);
    let discarded = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path().join(base(LIB)).join("lib/libx"))
        .find(|p| p.is_file())
        .unwrap();
    assert_eq!(fs::read(&discarded).unwrap(), b"built lib\n");
    fs::set_permissions(&discarded, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&discarded, b"changed\n").unwrap();
    fs::set_permissions(&discarded, fs::Permissions::from_mode(0o444)).unwrap();
    let dst = Dirs::new();
    assert!(matches!(replay(&dst), Err(BuildError::Output(_))));
    assert_eq!(dst.prefix.read_dir().unwrap().count(), 0);
}

#[test]
fn recording_checks_unrequested_outputs_before_authorizing_a_build() {
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, b"", &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let mut closure = multi_closure(&["dev", "out"]);
    let dirs = Dirs::new();
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = jdix_nix_build::LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let plan = |closure: &FlakeClosure| {
        root.plan_recorded(
            closure,
            "out",
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
    };
    assert_eq!(plan(&closure).unwrap().plan().builds(), [LIB_DRV, APP_DRV]);
    let policy = jdix_nix_build::PublicGoProxy::default();
    let record = |name| {
        root.plan_recorded(
            &closure,
            name,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new().with_public_go_proxy(&policy),
            |key| cache.fetch(key),
        )
    };
    assert_eq!(record("doc").unwrap().plan().store_path(), APP_DOC);
    assert!(record("missing").is_err());
    closure
        .derivations
        .get_mut(APP_DRV)
        .unwrap()
        .outputs
        .remove("doc");
    assert!(plan(&closure).is_err());
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn captures_the_requested_build_output_without_relocating_sibling_references() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, &shell, &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let closure = multi_closure(&["dev", "out"]);
    let dirs = Dirs::new();
    let plan = plan_multi(&closure, Some("doc"), &cache, &dirs).unwrap();
    let snapshot = plan
        .execute_source_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    assert_eq!(plan.store_path(), APP_DOC);
    let source = snapshot.index().unwrap();
    assert_eq!(
        source.file("README").unwrap(),
        format!("docs for {APP}\n").as_bytes()
    );
    assert!(source.file("share/x.h").is_err());
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn directory_replay_reopens_named_sibling_in_a_fresh_process() {
    use jdix_nix_build::{LocalBuildReceipt, LocalFlake, RecordedPlan};
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let mut producer = multi_closure(&["dev", "out"]);
    producer.output_name = Some("doc".into());
    if let Some(pin) = std::env::var_os("MISE_PKG_TEST_DIRECTORY_PIN") {
        let pin = hex::decode(pin.as_encoded_bytes())
            .unwrap()
            .try_into()
            .unwrap();
        let dir = std::env::current_dir().unwrap();
        let saved = LocalBuildReceipt::open(&dir.join("receipt"), pin).unwrap();
        assert_eq!(saved.store_path(), APP_DOC);
        let client = FakeCache::new().client();
        let store = dir.join("store");
        let builds = dir.join("builds");
        let replay = |closure| {
            saved.replay_source(
                &root,
                closure,
                &client,
                BuildDirs::new(&store, &builds),
                PlanOptions::new(),
            )
        };
        let mut sibling = producer.clone();
        sibling.output_name = Some("out".into());
        assert!(replay(&sibling).is_err());
        let snapshot = replay(&producer).unwrap();
        let source = snapshot.index().unwrap();
        assert_eq!(
            source.file("README").unwrap(),
            format!("docs for {APP}\n").as_bytes()
        );
        assert!(source.file("share/x.h").is_err());
        fs::write(dir.join("verified"), snapshot.nar()).unwrap();
        return;
    }
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate_multi(&mut cache, &shell, &[BUSYBOX, STDENV, SCRIPT2, LIB]);
    let dirs = Dirs::new();
    let client = cache.client();
    let plan = RecordedPlan::for_source(
        &root,
        &producer,
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(plan.plan().output(), "doc");
    let (snapshot, receipt) = plan.execute_source_trusted().unwrap();
    let dir = dirs.store.parent().unwrap();
    let pin = receipt.publish(&dir.join("receipt")).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "multi::directory_replay_reopens_named_sibling_in_a_fresh_process",
        ])
        .env_clear()
        .env("MISE_PKG_TEST_DIRECTORY_PIN", hex::encode(pin))
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(dir.join("verified")).unwrap(), snapshot.nar());
    assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);

    let path = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(APP_DOC)))
        .find(|p| p.is_dir())
        .unwrap();
    // A finished output is read-only.
    jdix_core::sealed::rename(&path, &dir.join("moved")).unwrap();
    assert!(
        receipt
            .replay_source(
                &root,
                &producer,
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
            )
            .is_err()
    );
    assert!(!path.exists());
}
