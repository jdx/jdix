use super::{Dirs, FakeCache, Node, no_upstream};
use mise_pkg_nix_build::{BuildCache, EvaluationStep, ImportedOutput, Installable, LocalFlake};
use std::{fs, io};

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn evaluate_build_and_import_a_generated_expression_offline() {
    check(
        r#"
            ${boot}/bin/mkdir -p "$out"
            echo 'import ./name.nix' > "$out/default.nix"
            echo '"answer"' > "$out/name.nix"
    "#,
    );
    check(r#"echo '"answer"' > "$out""#);
}

fn check(generator: &str) {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        generated = derivation {
          name = "generator";
          inherit system stdenv;
          builder = shell;
          args = [ "-ec" ''
            GENERATE
          '' ];
        };
        package = name: derivation { inherit name system stdenv; builder = shell; };
      in {
        packages.SYSTEM.default = package (import generated);
        packages.SYSTEM.expected = package "answer";
      };
    }"#
    .replace("SYSTEM", &system)
    .replace("GENERATE", generator);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    root.close().unwrap();
    let sources = snapshot
        .fetch::<io::Empty>(|_| panic!("no inputs"))
        .unwrap();
    let plan = |imports: &[ImportedOutput<'_>]| {
        snapshot
            .plan_evaluation(&sources, &system, Installable::Package(""), &[], imports)
            .unwrap()
    };
    let EvaluationStep::NeedsOutput { producer, .. } = plan(&[]) else {
        panic!()
    };
    let env = &producer.derivations[&producer.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![
        ("mkdir", Node::Link("sh")),
        ("sh", Node::File(shell, true)),
    ]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot],
    );
    let dirs = Dirs::new();
    let build = snapshot
        .plan(
            &producer,
            producer.output_name.as_deref(),
            &cache.client(),
            &dirs.store,
            &dirs.builds,
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(build.builds(), [producer.drv_path.as_str()]);
    assert!(build.fetches().is_empty());
    let result = build
        .execute_source_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    let source = result.index().unwrap();
    let output =
        ImportedOutput::from_trusted_output(&producer, build.store_path(), &source).unwrap();
    let EvaluationStep::Resolved(actual) = plan(&[output]) else {
        panic!()
    };
    let expected = snapshot.closure(&sources, &system, "expected").unwrap();
    assert_eq!(actual.closure.drv_path, expected.drv_path);
    assert_eq!(actual.closure.to_json(), expected.to_json());
    assert!(matches!(plan(&[]), EvaluationStep::NeedsOutput { .. }));
}
