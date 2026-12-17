use super::*;
use crate::{FetchedSources, RelocatedBuildCache, derivation::host_system};
use mise_pkg_store::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;

// The pre-staged shell's producer cannot run in the sandbox. Both local
// derivations use the staged output, and only the first needs the source.
const FLAKE: &str = r#"{
  outputs = { self }:
    let
      system = "HOST";
      shell = derivation { name = "tool"; inherit system; builder = "/bin/sh"; args = []; };
      builder = "${shell}/bin/sh";
      seed = derivation {
        name = "seed"; inherit builder system;
        data = builtins.toFile "value" "41\n";
        args = [ "-eu" "-c" "read n < $data; echo $n > $out" ];
      };
    in {
      packages.HOST.default = derivation {
        name = "answer"; inherit builder system seed;
        args = [ "-eu" "-c" "test ! -e /bin/sh; read n < $seed; echo $((n+1)) > $out" ];
      };
    };
}"#;

fn evaluate(flake: &str) -> FlakeClosure {
    let system = host_system();
    let lock = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;
    let nar = nar_from_files([(
        "flake.nix",
        flake.replace("HOST", &system).as_bytes(),
        false,
    )])
    .unwrap();
    FetchedSources::fetch(
        lock,
        Sha256::digest(lock).into(),
        |_| -> std::io::Result<&[u8]> { panic!("unexpected fetch") },
    )
    .unwrap()
    .closure(&nar, &nar_hash(&nar), &system, "default")
    .unwrap()
}

fn fixture(store: &Path, shell: &[u8]) -> (FlakeClosure, [StagedInput; 2]) {
    let closure = evaluate(FLAKE);
    let tool = store.join("tool");
    fs::create_dir_all(tool.join("bin")).unwrap();
    fs::write(tool.join("bin/sh"), shell).unwrap();
    fs::set_permissions(tool.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let (drv, producer) = closure
        .derivations
        .iter()
        .find(|(_, drv)| drv.json["name"] == "tool")
        .unwrap();
    let staged = StagedInput {
        input: Input::Output {
            drv: drv.strip_prefix(STORE).unwrap().into(),
            output: "out".into(),
        },
        store_name: producer.outputs["out"].strip_prefix(STORE).unwrap().into(),
        path: tool,
        closure: Default::default(),
        receipt_sha256: Sha256::digest(shell).into(),
    };
    let path = store.join("data");
    fs::write(&path, "41\n").unwrap();
    let name = closure
        .sources
        .first()
        .unwrap()
        .strip_prefix(STORE)
        .unwrap();
    let data = StagedInput {
        input: Input::Source(name.into()),
        store_name: name.into(),
        path,
        closure: Default::default(),
        receipt_sha256: Sha256::digest(b"41\n").into(),
    };
    (closure, [staged, data])
}

#[test]
fn checks_staged_paths_and_prunes_their_producers() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let (closure, staged) = fixture(&store, b"not executed");
    let plan = |c: &FlakeClosure, inputs: &[StagedInput]| {
        RelocatedBuildGraph::from_flake_closure(c, &store, inputs)
    };
    let graph = plan(&closure, &staged).unwrap();
    let names: Vec<_> = graph.order().map(|name| &name[33..]).collect();
    assert_eq!(names, ["seed.drv", "answer.drv"]);

    assert!(plan(&closure, &staged[1..]).is_err());
    assert!(plan(&closure, &staged[..1]).is_err());
    let mut wrong = staged.clone();
    wrong[0].store_name = staged[1].store_name.clone();
    assert!(matches!(plan(&closure, &wrong), Err(Invalid(s)) if s.contains("wrong staged output")));
    let mut changed = closure.clone();
    changed.sources.clear();
    assert!(matches!(plan(&changed, &staged), Err(Invalid(s)) if s.contains("undeclared source")));
    let mut changed = closure.clone();
    let Input::Output { drv, .. } = &staged[0].input else {
        unreachable!()
    };
    changed
        .derivations
        .get_mut(&format!("{STORE}{drv}"))
        .unwrap()
        .json["outputs"]["out"]["path"] = staged[1].store_name.clone().into();
    assert!(
        matches!(plan(&changed, &staged), Err(Invalid(s)) if s.contains("inconsistent output"))
    );
    let mut changed = closure.clone();
    changed.derivations.remove(&closure.drv_path);
    assert!(matches!(plan(&changed, &staged), Err(Invalid(s)) if s.contains("missing derivation")));
    assert_eq!(fs::read_dir(store).unwrap().count(), 2);
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Bubblewrap and a trusted static MISE_PKG_TEST_STATIC_SH"
)]
fn builds_a_native_flake_with_a_staged_shell() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let store = tmp.path().canonicalize().unwrap();
    #[cfg(target_os = "macos")]
    let shell = crate::sandbox::test_shell();
    #[cfg(target_os = "linux")]
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let (closure, staged) = fixture(&store, &shell);
    let graph = RelocatedBuildGraph::from_flake_closure(&closure, &store, &staged).unwrap();
    let mut cache = RelocatedBuildCache::default();
    let output = graph.execute_trusted(&mut cache).unwrap();
    assert_eq!(fs::read_to_string(&output.path).unwrap(), "42\n");
    assert_eq!(graph.execute_trusted(&mut cache).unwrap().path, output.path);
}

#[test]
fn staged_fixed_output_must_match_the_calculated_path() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap();
    let (_, mut staged) = fixture(&store, b"not executed");
    // Same staged bytes as the toFile fixture, now from a fixed-output edge.
    let mut closure = evaluate(&FLAKE.replace(
        r#"builtins.toFile "value" "41\n""#,
        r#"derivation {
            name = "value"; inherit system; builder = "builtin:fetchurl";
            url = "https://example.invalid/value";
            outputHashMode = "flat";
            outputHash = "sha256-BAMW7KXnfbsiEsHv6LgcsjvGfOCsjLXJ2QLZi9Rd36E=";
        }"#,
    ));
    let (drv, fixed) = closure
        .derivations
        .iter()
        .find(|(_, drv)| drv.json["name"] == "value")
        .unwrap();
    let drv = drv.clone();
    staged[1].input = Input::Output {
        drv: drv.strip_prefix(STORE).unwrap().into(),
        output: "out".into(),
    };
    staged[1].store_name = fixed.outputs["out"].strip_prefix(STORE).unwrap().into();
    let plan = |c: &FlakeClosure, inputs: &[StagedInput]| {
        RelocatedBuildGraph::from_flake_closure(c, &store, inputs)
    };
    assert_eq!(plan(&closure, &staged).unwrap().order().count(), 2);
    assert!(plan(&closure, &staged[..1]).is_err());
    closure.derivations.get_mut(&drv).unwrap().json["outputs"]["out"]["hash"] =
        "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=".into();
    assert!(plan(&closure, &staged).is_err());
}
