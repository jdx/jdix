use super::{Error, FlakeClosure, closure, json, lock};

fn plan(expression: &str) -> Result<FlakeClosure, Error> {
    let flake = r#"{
      outputs = { self }: let
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = "/never-run";
          outputs = [ "out" "dev" ];
        };
      in {
        packages.x86_64-linux.default = EXPR;
      };
    }"#
    .replace("EXPR", expression);
    closure(&flake, &lock(json!({}), json!({})), &[], "default")
}

#[test]
fn identifies_the_requested_derivation_and_output_without_building() {
    let drv_path = plan("generated").unwrap().drv_path;
    for (expr, output) in [
        ("import generated", "out"),
        (r#"import "${generated.dev}/default.nix""#, "dev"),
        ("builtins.readFile generated.dev.outPath", "dev"),
    ] {
        let error = plan(expr).expect_err(expr);
        assert_eq!(
            error.root(),
            &Error::UnrealizedOutput {
                drv_path: drv_path.clone(),
                output: output.into()
            }
        );
        assert!(error.to_string().contains(&format!("{drv_path}^{output}")));
    }
}

#[test]
fn ignores_lazy_imports_and_does_not_infer_dependencies_from_text() {
    plan("let ignored = import generated; in generated").unwrap();
    for expr in [
        "import (builtins.unsafeDiscardStringContext generated.outPath)",
        r#"import "${generated}/../default.nix""#,
        r#"import "${generated}/${generated.dev}""#,
        r#"import ("${generated}" + "other")"#,
    ] {
        let error = plan(expr).expect_err(expr);
        assert!(
            matches!(
                error.root(),
                Error::Unsupported("import requires a relative path value")
            ),
            "{expr}: {error}"
        );
    }
}

use super::{LargeSource, SYSTEM, archive};
use jdix_nix_eval::verified::{
    EvaluationStep, ImportedOutput, Installable, OutputRealizer, ResolvedInstallable,
    SourceOptions, plan_installable_at,
};
use std::collections::BTreeMap;

fn step(expression: &str) -> Result<EvaluationStep, Error> {
    with_imports(expression, &[])
}

fn with_imports(expression: &str, imports: &[ImportedOutput<'_>]) -> Result<EvaluationStep, Error> {
    with_options(
        expression,
        SourceOptions {
            imports,
            ..Default::default()
        },
    )
}

fn with_options(expression: &str, options: SourceOptions<'_>) -> Result<EvaluationStep, Error> {
    let flake = r#"{
      nixConfig.extra-substituters = [ "https://ignored.invalid" ];
      outputs = { self }: let
        mk = name: derivation {
          inherit name;
          system = "x86_64-linux";
          builder = "/never-run";
        };
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = mk "dependency";
          src = ./input;
          outputs = [ "out" "dev" ];
        };
      in {
        packages.x86_64-linux.default = EXPR;
      };
    }"#
    .replace("EXPR", expression);
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", &flake),
        ("flake.lock", &lock),
        ("input", "abc"),
    ]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    plan_installable_at(
        &lock,
        &source,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package(""),
        options,
    )
}

#[test]
fn plans_only_the_demanded_producer_and_its_inputs() {
    let EvaluationStep::Resolved(direct) = step("generated.dev").unwrap() else {
        panic!("a direct selection needs no intermediate build")
    };
    let EvaluationStep::NeedsOutput {
        producer,
        reason,
        ignored_nix_config,
    } = step(r#"builtins.seq (mk "unrelated").drvPath (import "${generated.dev}/default.nix")"#)
        .unwrap()
    else {
        panic!("the intermediate output must not become the selected package")
    };
    assert_eq!(
        reason.root(),
        &Error::UnrealizedOutput {
            drv_path: direct.closure.drv_path.clone(),
            output: "dev".into(),
        }
    );
    assert_eq!(ignored_nix_config, ["extra-substituters"]);
    assert_eq!(
        producer.attribute,
        format!("{}^dev", direct.closure.drv_path)
    );
    assert_eq!(producer.output_name.as_deref(), Some("dev"));
    assert_eq!(producer.derivations.len(), 2);
    assert_eq!(producer.generated_sources.len(), 1);
    assert_eq!(
        producer,
        FlakeClosure {
            attribute: producer.attribute.clone(),
            ..direct.closure
        }
    );
}

#[test]
fn planning_respects_laziness_and_does_not_promote_unrelated_errors() {
    assert!(matches!(
        step("let unused = import generated; in mk \"ok\""),
        Ok(EvaluationStep::Resolved(_))
    ));
    let err = step("import (builtins.unsafeDiscardStringContext generated.outPath)").unwrap_err();
    assert!(matches!(err.root(), Error::Unsupported(_)), "{err}");
}

#[test]
fn replays_a_directory_import_with_the_producer_output_as_its_logical_root() {
    let expr = "mk (import generated.dev)";
    let EvaluationStep::NeedsOutput { producer, .. } = step(expr).unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    let nar = archive(&[
        ("default.nix", "if builtins.baseNameOf (toString ./.) == \"EXPECTED\" then import ./name.nix else abort \"bad origin\"".replace("EXPECTED",path.rsplit('/').next().unwrap()).as_str()),
        ("name.nix", "\"generated-package\""),
        ("data", "generated-package")
    ]);
    let source = LargeSource::verify(&nar.nar, &nar.hash).unwrap();
    let bound = ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
    let inputs = &[bound];
    let mut expected = step(r#"mk "generated-package""#).unwrap();
    let EvaluationStep::Resolved(selected) = &mut expected else {
        panic!()
    };
    selected
        .closure
        .imported_outputs
        .insert(path.clone(), source.nix_nar_hash());
    assert_eq!(with_imports(expr, inputs).unwrap(), expected);
    assert_eq!(
        with_imports(r#"mk (builtins.readFile "${generated.dev}/data")"#, inputs).unwrap(),
        expected
    );
    assert_eq!(
        with_imports(r#"mk (import "${generated.dev}/name.nix")"#, inputs).unwrap(),
        expected
    );
    for (scope, file) in [
        ("{ }", "generated.dev"),
        ("builtins", "generated.dev"),
        (
            "(builtins // { extra = 1; })",
            r#""${generated.dev}/name.nix""#,
        ),
    ] {
        let scoped = format!("mk (builtins.scopedImport {scope} {file})");
        assert_eq!(with_imports(&scoped, inputs).unwrap(), expected);
        assert!(matches!(
            step(&scoped).unwrap(),
            EvaluationStep::NeedsOutput { .. }
        ));
    }
    // crane's findCargoFiles walks a generated source through discarded
    // strings once the output is imported, as Nix 2.36 does.
    let walk = r#"let
        dir = builtins.unsafeDiscardStringContext (toString generated.dev);
        file = builtins.unsafeDiscardStringContext ((toString generated.dev) + "/data");
      in mk (if (builtins.readDir generated.dev).data == "regular"
        && (builtins.readDir dir) ? "name.nix"
        then builtins.readFile file
        else "unexpected")"#;
    assert_eq!(with_imports(walk, inputs).unwrap(), expected);
}

#[test]
fn never_exposes_the_archive_to_plain_strings_or_another_output() {
    let EvaluationStep::NeedsOutput { producer, .. } = step("import generated.dev").unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    let nar = archive(&[("default.nix", "abort \"do not read this\"")]);
    let source = LargeSource::verify(&nar.nar, &nar.hash).unwrap();
    let bind = || ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
    assert!(
        ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &source)
            .is_err()
    );
    assert!(matches!(
        with_imports("import generated.dev", &[bind(), bind()]),
        Err(Error::InvalidPackage(_))
    ));
    for expr in ["import generated", "import (mk \"other\")"] {
        assert!(matches!(
            with_imports(expr, &[bind()]),
            Ok(EvaluationStep::NeedsOutput { .. })
        ));
    }
    for expr in [
        format!("import \"{path}/default.nix\""),
        format!(r#"builtins.path {{ path = "{path}/default.nix"; }}"#),
        "import (builtins.unsafeDiscardStringContext generated.dev.outPath)".into(),
        r#"import "${generated.dev}/../default.nix""#.into(),
    ] {
        let err = with_imports(&expr, &[bind()]).unwrap_err();
        assert!(
            matches!(err.root(), Error::Unsupported(_) | Error::InvalidSourcePath),
            "{expr}: {err}"
        );
    }
}

#[test]
fn a_second_demand_uses_a_distinct_graph_and_archive() {
    let expr = r#"mk (import (mk (import generated.dev)))"#;
    let EvaluationStep::NeedsOutput {
        producer: first, ..
    } = step(expr).unwrap()
    else {
        panic!()
    };
    let name = archive(&[("default.nix", "\"second\"")]);
    let value = archive(&[("default.nix", "\"answer\"")]);
    let source = LargeSource::verify(&name.nar, &name.hash).unwrap();
    let answer = LargeSource::verify(&value.nar, &value.hash).unwrap();
    let first_import =
        ImportedOutput::from_trusted_output(&first, &first.outputs()["dev"], &source).unwrap();
    let EvaluationStep::NeedsOutput {
        producer: second, ..
    } = with_imports(expr, std::slice::from_ref(&first_import)).unwrap()
    else {
        panic!()
    };
    assert_ne!(first.drv_path, second.drv_path);
    assert_eq!(second.derivations.len(), 1);
    let second_import =
        ImportedOutput::from_trusted_output(&second, &second.outputs()["out"], &answer).unwrap();
    let mut expected = step(r#"mk "answer""#).unwrap();
    let EvaluationStep::Resolved(selected) = &mut expected else {
        panic!()
    };
    assert_eq!(
        second.imported_outputs,
        [(first.outputs()["dev"].clone(), source.nix_nar_hash())].into()
    );
    selected.closure.imported_outputs = [
        (first.outputs()["dev"].clone(), source.nix_nar_hash()),
        (second.outputs()["out"].clone(), answer.nix_nar_hash()),
    ]
    .into();
    assert_eq!(
        with_imports(expr, &[second_import, first_import]).unwrap(),
        expected
    );
}

#[test]
fn a_build_cannot_choose_another_realization_of_an_import() {
    let EvaluationStep::NeedsOutput { producer, .. } = step("import generated.dev").unwrap() else {
        panic!()
    };
    let path = producer.outputs()["dev"].clone();
    let nar = archive(&[("default.nix", "\"answer\"")]);
    let source = LargeSource::verify(&nar.nar, &nar.hash).unwrap();
    let other_nar = archive(&[("default.nix", "\"answer\""), ("extra", "different")]);
    let other_source = LargeSource::verify(&other_nar.nar, &other_nar.hash).unwrap();
    assert_ne!(source.nix_nar_hash(), other_source.nix_nar_hash());
    let imports = &[ImportedOutput::from_trusted_output(&producer, &path, &source).unwrap()];
    // Even if the output is available, lazy branches never ask to read it.
    assert_eq!(
        with_imports("let unused = import generated.dev; in generated", imports).unwrap(),
        step("generated").unwrap()
    );
    let consumer = r#"derivation {
        name = import generated.dev;
        src = generated.dev;
        system = "x86_64-linux";
        builder = "/never-run";
    }"#;
    let EvaluationStep::Resolved(found) = with_imports(consumer, imports).unwrap() else {
        panic!("expected consumer closure")
    };
    assert_eq!(
        found.closure.derivations[&found.closure.drv_path].json["name"],
        "answer"
    );
    assert!(found.closure.derivations.contains_key(&producer.drv_path));
    assert_eq!(
        found.closure.imported_outputs,
        [(path.clone(), source.nix_nar_hash())].into()
    );

    // An intermediate producer graph that also depends on an earlier imported
    // output carries the evaluated NAR digest forward for its own build.
    let EvaluationStep::NeedsOutput {
        producer: chained, ..
    } = with_imports(&format!("mk (import ({consumer}))"), imports).unwrap()
    else {
        panic!("expected chained producer")
    };
    assert_eq!(chained.drv_path, found.closure.drv_path);
    assert!(chained.derivations.contains_key(&producer.drv_path));
    assert_eq!(
        chained.imported_outputs,
        [(path.clone(), source.nix_nar_hash())].into()
    );

    // Another realization of the same input-addressed path records a distinct
    // evaluated NAR digest in FlakeClosure.imported_outputs, even when the Nix
    // expression read from it yields the exact same derivation graph.
    let other_imports =
        &[ImportedOutput::from_trusted_output(&producer, &path, &other_source).unwrap()];
    let EvaluationStep::Resolved(other_found) = with_imports(consumer, other_imports).unwrap()
    else {
        panic!("expected consumer closure")
    };
    assert_eq!(other_found.closure.drv_path, found.closure.drv_path);
    assert_eq!(other_found.closure.to_json(), found.closure.to_json());
    assert_ne!(
        other_found.closure.imported_outputs,
        found.closure.imported_outputs
    );
    assert_eq!(
        other_found.closure.imported_outputs,
        [(path, other_source.nix_nar_hash())].into()
    );
}

#[test]
fn copied_import_sources_survive_evaluation_without_granting_plain_text_access() {
    let expr = r#"derivation {
        name = "consumer";
        system = "x86_64-linux";
        builder = "/never-run";
        src = import generated.dev;
    }"#;
    let EvaluationStep::NeedsOutput { producer, .. } = step(expr).unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    for (module, name) in [
        ("./.", path.rsplit('/').next().unwrap()),
        ("./data", "data"),
        (
            r#"builtins.path { name = "copied"; path = toString ./data; }"#,
            "copied",
        ),
    ] {
        let nar = archive(&[("default.nix", module), ("data", "contents")]);
        let source = LargeSource::verify(&nar.nar, &nar.hash).unwrap();
        let bound = ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
        let EvaluationStep::Resolved(found) = with_imports(expr, &[bound]).unwrap() else {
            panic!()
        };
        let subpath = if module == "./." { "" } else { "data" };
        let copied = source
            .named_path_metered(subpath, name, |_| Ok(()))
            .unwrap();
        assert!(found.closure.sources.contains(&copied), "{module}");
        let expected = if subpath.is_empty() {
            nar.nar
        } else {
            source
                .copied_nar_metered(subpath, |_| Ok(()))
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            found.closure.generated_sources.get(&copied),
            Some(&expected),
            "{module}"
        );
    }
}

#[test]
fn a_named_copy_follows_a_long_import_link_but_a_standalone_link_fails_closed() {
    use super::nar::{entry, file, link, tokens};
    let expr = r#"derivation { name = "pkg"; system = "x86_64-linux";
        builder = "/never"; src = import generated.dev; }"#;
    let EvaluationStep::NeedsOutput { producer, .. } = step(expr).unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    let directory = "x".repeat(180);
    let target = format!("{directory}/{directory}/{directory}/file");
    let evaluate = |module: &str| {
        let mut nar = vec![];
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        file(&mut nar, "default.nix", module.as_bytes());
        link(&mut nar, "link", target.as_bytes());
        for _ in 0..3 {
            entry(&mut nar, &directory, b"directory");
        }
        file(&mut nar, "file", b"contents");
        tokens(&mut nar, &[b")".as_slice(); 7]);
        let source = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
        let bound = ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
        with_imports(expr, &[bound])
    };
    assert!(matches!(
        evaluate("./link").unwrap_err().root(),
        Error::Unsupported("imported symlink as a standalone source")
    ));
    let EvaluationStep::Resolved(found) = evaluate("builtins.path { path = ./link; }").unwrap()
    else {
        panic!()
    };
    let archive = archive(&[("link", "contents")]);
    let source = LargeSource::verify(&archive.nar, &archive.hash).unwrap();
    let copied = source.copied_path_metered("link", |_| Ok(())).unwrap();
    let expected = source
        .copied_nar_metered("link", |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        found.closure.generated_sources.get(&copied),
        Some(&expected)
    );
}

#[test]
fn equivalent_project_link_is_available_in_either_evaluation_order() {
    use super::nar::{file, link, tokens};
    let linked = |name: &str, contents: &str, target: &str| {
        let mut nar = vec![];
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        file(&mut nar, name, contents.as_bytes());
        link(&mut nar, "link", target.as_bytes());
        tokens(&mut nar, &[b")"]);
        nar
    };
    let nar = linked("default.nix", "./link", "target");
    let generated = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let lock = lock(json!({}), json!({}));
    let evaluate = |first: &str, target: &str| {
        let flake = r#"{
          outputs = { self }: let
            generated = derivation {
              name = "make"; system = "x86_64-linux"; builder = "/never";
            };
            remote = import generated;
            local = ./link;
          in {
            packages.x86_64-linux.default = builtins.seq "${FIRST}" (derivation {
              name = "use"; system = "x86_64-linux"; builder = "/never";
              inherit remote local;
            });
          };
        }"#
        .replace("FIRST", first);
        let root = linked("flake.nix", &flake, target);
        let source = LargeSource::verify(&root, &super::nar_hash(&root)).unwrap();
        let resolve = |imports: &[ImportedOutput<'_>]| {
            plan_installable_at(
                &lock,
                &source,
                "",
                &BTreeMap::new(),
                SYSTEM,
                Installable::Package(""),
                jdix_nix_eval::verified::SourceOptions {
                    imports,
                    ..Default::default()
                },
            )
        };
        let EvaluationStep::NeedsOutput { producer, .. } = resolve(&[]).unwrap() else {
            panic!("expected a generator")
        };
        let imported =
            ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &generated)
                .unwrap();
        resolve(&[imported])
    };
    let local = evaluate("local", "target").unwrap();
    assert_eq!(evaluate("remote", "target").unwrap(), local);
    assert!(matches!(
        evaluate("remote", "different").unwrap_err().root(),
        Error::Unsupported("imported symlink as a standalone source")
    ));
}

// Stock Nix 2.36.0. opam-nix reads a directory of a built output, drops the
// context of its string and copies the path it names. The copy depends on its
// own content instead of the derivation.
#[test]
fn a_path_spelled_from_a_read_output_is_copied_by_content() {
    let consumer = r#"derivation { name = "consumer"; system = "x86_64-linux";
        builder = "/never"; src = "${SRC}"; }"#;
    let discarded = r#"/. + builtins.unsafeDiscardStringContext "${generated.dev}/files""#;
    let read =
        format!(r#"builtins.deepSeq (builtins.readDir "${{generated.dev}}/files") ({discarded})"#);
    let expr = consumer.replace("SRC", &read);
    let EvaluationStep::NeedsOutput { producer, .. } = step(&expr).unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    let nar = {
        use super::nar::{entry, file, tokens};
        let mut nar = vec![];
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        entry(&mut nar, "files", b"directory");
        file(&mut nar, "a", b"hi\n");
        tokens(&mut nar, &[b")", b")", b")"]);
        nar
    };
    let source = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let evaluate = |expr: &str| {
        let bound = ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
        with_imports(expr, &[bound])
    };
    let EvaluationStep::Resolved(found) = evaluate(&expr).unwrap() else {
        panic!("expected a closure")
    };
    let copied = source
        .named_path_metered("files", "files", |_| Ok(()))
        .unwrap();
    let closure = found.closure;
    let drv = &closure.derivations[&closure.drv_path].json;
    assert_eq!(drv["env"]["src"], copied.as_str());
    assert!(closure.sources.contains(&copied));
    assert_eq!(
        closure.generated_sources.get(&copied),
        source
            .copied_nar_metered("files", |_| Ok(()))
            .unwrap()
            .as_ref()
    );
    // Nix forbids the path until the evaluation has built the output, and
    // plain text never names it.
    for src in [discarded.to_owned(), format!(r#"/. + "{path}/files""#)] {
        assert!(evaluate(&consumer.replace("SRC", &src)).is_err(), "{src}");
    }
}

#[test]
fn copies_of_an_imported_output_keep_links_that_leave_the_copied_root() {
    use super::nar::{entry, file, link, tokens};
    let expr = r#"derivation { name = "pkg"; system = "x86_64-linux";
        builder = "/never"; src = import generated.dev; }"#;
    let EvaluationStep::NeedsOutput { producer, .. } = step(expr).unwrap() else {
        panic!()
    };
    let path = &producer.outputs()["dev"];
    let evaluate = |module: &str| {
        let mut nar = vec![];
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        file(&mut nar, "default.nix", module.as_bytes());
        entry(&mut nar, "sub", b"directory");
        link(&mut nar, "unvisited", b"../default.nix");
        tokens(&mut nar, &[b")", b")", b")"]);
        let source = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
        let bound = ImportedOutput::from_trusted_output(&producer, path, &source).unwrap();
        with_imports(expr, &[bound])
    };
    assert!(matches!(evaluate("./."), Ok(EvaluationStep::Resolved(_))));
    let mut sub = vec![];
    tokens(&mut sub, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut sub, "unvisited", b"../default.nix");
    tokens(&mut sub, &[b")"]);
    for module in [
        "./sub",
        "builtins.path { path = ./sub; filter = _: _: true; }",
    ] {
        let EvaluationStep::Resolved(ResolvedInstallable { closure, .. }) =
            evaluate(module).unwrap()
        else {
            panic!("{module}: expected a closure")
        };
        let src = closure.derivations[&closure.drv_path].json["env"]["src"]
            .as_str()
            .unwrap();
        assert_eq!(closure.generated_sources[src], sub, "{module}");
    }
}

// A project's own source can hold links meant for another root, such as an
// OS image's /etc. Filtering it with builtins.path keeps them, whether or not
// evaluation also imported a build output.
#[test]
fn an_import_does_not_reject_unrelated_absolute_links() {
    use super::nar::{file, link, tokens};
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "localtime", b"/usr/share/zoneinfo/UTC");
    tokens(&mut nar, &[b")"]);
    let data = super::Archive {
        hash: super::nar_hash(&nar),
        nar,
    };
    let data_source = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let lock = super::linked_input_lock(&data);
    let inputs = BTreeMap::from([("data".to_owned(), &data_source)]);
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", br#""imported""#);
    tokens(&mut nar, &[b")"]);
    let generated = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let resolve = |import: &str| {
        let flake = format!(
            r#"{{
  inputs.data = {{ url = "github:example/data"; flake = false; }};
  outputs = {{ self, data }}: let
    generated = derivation {{ name = "make"; system = "x86_64-linux"; builder = "/never"; }};
  in {{ packages.x86_64-linux.default = builtins.seq ({import}) (derivation {{
    name = "fixture";
    system = "x86_64-linux";
    builder = "/ignore";
    src = builtins.path {{ path = data; name = "src"; filter = _: _: true; }};
  }}); }};
}}"#
        );
        let root = super::archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
        let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let plan = |imports: &[ImportedOutput<'_>]| {
            plan_installable_at(
                &lock,
                &source,
                "",
                &inputs,
                SYSTEM,
                Installable::Package("default"),
                jdix_nix_eval::verified::SourceOptions {
                    imports,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let step = match plan(&[]) {
            EvaluationStep::NeedsOutput { producer, .. } => {
                let path = &producer.outputs()["out"];
                plan(&[ImportedOutput::from_trusted_output(&producer, path, &generated).unwrap()])
            }
            resolved => resolved,
        };
        let EvaluationStep::Resolved(ResolvedInstallable { closure, .. }) = step else {
            panic!("expected a closure")
        };
        let src = closure.derivations[&closure.drv_path].json["env"]["src"]
            .as_str()
            .unwrap();
        (src.to_owned(), closure.generated_sources[src].clone())
    };
    let plain = resolve("null");
    assert_eq!(plain.1, data.nar);
    assert_eq!(resolve("import generated"), plain);
}

// The same link copied on its own from an imported build output and from a
// filtered view of a locked input. The input view is a persistent copy, so
// the link is returned as a source without an archive, as from the input
// alone, whichever copy is evaluated first.
#[test]
fn an_imported_copy_of_a_filtered_input_view_link_is_returned_in_either_order() {
    use super::nar::{file, link, tokens};
    let data = super::linked_source();
    let data_source = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let lock = super::linked_input_lock(&data);
    let inputs = BTreeMap::from([("data".to_owned(), &data_source)]);
    // The build output holds the same link and interpolates it the same way,
    // so both copies have one store path.
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", br#""${./link}""#);
    file(&mut nar, "keep", b"one");
    link(&mut nar, "link", b"keep");
    tokens(&mut nar, &[b")"]);
    let generated = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    for order in [
        "builtins.seq imported viewed",
        "builtins.seq viewed imported",
    ] {
        let flake = format!(
            r#"{{
  inputs.data = {{ url = "github:example/data"; flake = false; }};
  outputs = {{ self, data }}: let
    view = builtins.path {{ path = data.outPath; name = "view"; filter = p: t: true; }};
    viewed = import "${{view}}/src.nix";
    imported = import (derivation {{ name = "make"; system = "x86_64-linux"; builder = "/never"; }});
  in {{ packages.x86_64-linux.default = derivation {{
    name = "fixture";
    system = "x86_64-linux";
    builder = "/ignore";
    src = {order};
  }}; }};
}}"#
        );
        let root = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
        let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let resolve = |imports: &[ImportedOutput<'_>]| {
            plan_installable_at(
                &lock,
                &source,
                "",
                &inputs,
                SYSTEM,
                Installable::Package("default"),
                jdix_nix_eval::verified::SourceOptions {
                    imports,
                    ..Default::default()
                },
            )
        };
        let EvaluationStep::NeedsOutput { producer, .. } = resolve(&[]).unwrap() else {
            panic!("expected a generator")
        };
        let imported =
            ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &generated)
                .unwrap();
        let EvaluationStep::Resolved(ResolvedInstallable { closure, .. }) =
            resolve(&[imported]).unwrap_or_else(|e| panic!("{order}: {e}"))
        else {
            panic!("{order}: expected a closure")
        };
        let src = super::linked_src(&closure);
        assert!(closure.sources.contains(&src), "{order}");
        assert!(!closure.generated_sources.contains_key(&src), "{order}");
    }
}

// A copy of a locked input's subtree whose link escapes it is exported, as
// without imported outputs. Build stores keep the link verbatim.
#[test]
fn unconfined_locked_input_copies_are_exported() {
    use super::nar::{entry, file, link, tokens};
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "src.nix", br#""${./sub}""#);
    entry(&mut nar, "sub", b"directory");
    link(&mut nar, "unvisited", b"../src.nix");
    tokens(&mut nar, &[b")", b")", b")"]);
    let data = super::Archive {
        hash: super::nar_hash(&nar),
        nar,
    };
    let data_source = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let lock = super::linked_input_lock(&data);
    let inputs = BTreeMap::from([("data".to_owned(), &data_source)]);
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", br#""imported""#);
    tokens(&mut nar, &[b")"]);
    let generated = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let flake = r#"{
  inputs.data = { url = "github:example/data"; flake = false; };
  outputs = { self, data }: let
    imported = import (derivation { name = "make"; system = "x86_64-linux"; builder = "/never"; });
  in { packages.x86_64-linux.default = builtins.seq imported (derivation {
    name = "fixture";
    system = "x86_64-linux";
    builder = "/ignore";
    src = import "${data}/src.nix";
  }); };
}"#;
    let root = super::archive(&[("flake.nix", flake), ("flake.lock", &lock)]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let resolve = |imports: &[ImportedOutput<'_>]| {
        plan_installable_at(
            &lock,
            &source,
            "",
            &inputs,
            SYSTEM,
            Installable::Package("default"),
            jdix_nix_eval::verified::SourceOptions {
                imports,
                ..Default::default()
            },
        )
    };
    let EvaluationStep::NeedsOutput { producer, .. } = resolve(&[]).unwrap() else {
        panic!("expected a generator")
    };
    let imported =
        ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &generated)
            .unwrap();
    let EvaluationStep::Resolved(ResolvedInstallable { closure, .. }) =
        resolve(&[imported]).unwrap()
    else {
        panic!("expected a closure")
    };
    let src = data_source.copied_path_metered("sub", |_| Ok(())).unwrap();
    let nar = data_source
        .copied_nar_metered("sub", |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        closure.derivations[&closure.drv_path].json["env"]["src"],
        src
    );
    assert!(jdix_store::source::check_local_links(&nar).is_err());
    assert!(closure.sources.contains(&src));
    assert_eq!(closure.generated_sources[&src], nar);
}

#[test]
fn a_copy_an_imported_output_also_makes_is_exported_in_either_order() {
    use super::nar::{entry, file, link, tokens};
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "src.nix", br#""${./sub}""#);
    entry(&mut nar, "sub", b"directory");
    link(&mut nar, "unvisited", b"../src.nix");
    tokens(&mut nar, &[b")", b")", b")"]);
    let data = super::Archive {
        hash: super::nar_hash(&nar),
        nar,
    };
    let data_source = LargeSource::verify(&data.nar, &data.hash).unwrap();
    let lock = super::linked_input_lock(&data);
    let inputs = BTreeMap::from([("data".to_owned(), &data_source)]);
    // The imported output copies an identical `sub`, so both copies have
    // the same store path.
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", br#""${./sub}""#);
    file(&mut nar, "src.nix", br#""unused""#);
    entry(&mut nar, "sub", b"directory");
    link(&mut nar, "unvisited", b"../src.nix");
    tokens(&mut nar, &[b")", b")", b")"]);
    let generated = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    for (first, second) in [("input", "imported"), ("imported", "input")] {
        let flake = format!(
            r#"{{
  inputs.data = {{ url = "github:example/data"; flake = false; }};
  outputs = {{ self, data }}: let
    imported = import (derivation {{ name = "make"; system = "x86_64-linux"; builder = "/never"; }});
    input = import "${{data}}/src.nix";
  in {{ packages.x86_64-linux.default = derivation {{
    name = "fixture";
    system = "x86_64-linux";
    builder = "/ignore";
    src = builtins.seq {first} {second};
  }}; }};
}}"#
        );
        let root = super::archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
        let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let resolve = |imports: &[ImportedOutput<'_>]| {
            plan_installable_at(
                &lock,
                &source,
                "",
                &inputs,
                SYSTEM,
                Installable::Package("default"),
                jdix_nix_eval::verified::SourceOptions {
                    imports,
                    ..Default::default()
                },
            )
        };
        let EvaluationStep::NeedsOutput { producer, .. } = resolve(&[]).unwrap() else {
            panic!("expected a generator")
        };
        let imported =
            ImportedOutput::from_trusted_output(&producer, &producer.outputs()["out"], &generated)
                .unwrap();
        let EvaluationStep::Resolved(ResolvedInstallable { closure, .. }) =
            resolve(&[imported]).unwrap()
        else {
            panic!("{first} copied first: expected a closure")
        };
        let src = closure.derivations[&closure.drv_path].json["env"]["src"]
            .as_str()
            .unwrap();
        assert_eq!(
            closure.generated_sources[src],
            data_source
                .copied_nar_metered("sub", |_| Ok(()))
                .unwrap()
                .unwrap(),
            "{first} copied first"
        );
    }
}

// Answers each demand with the archive of the producer it equals.
struct Known<'a> {
    outputs: Vec<(&'a FlakeClosure, &'a LargeSource<'a>)>,
    demands: std::cell::Cell<usize>,
}

impl<'a> OutputRealizer<'a> for Known<'a> {
    fn realize(&self, producer: &FlakeClosure) -> Option<ImportedOutput<'a>> {
        let (known, archive) = self.outputs[self.demands.replace(self.demands.get() + 1)];
        assert_eq!(producer, known);
        let path = &known.outputs()[known.output_name.as_ref().unwrap()];
        Some(ImportedOutput::from_trusted_output(known, path, archive).unwrap())
    }
}

#[test]
fn realizing_during_evaluation_matches_a_restart_with_each_output() {
    use super::nar::{entry, file, tokens};
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    // The second output is demanded from inside the first one, and depends
    // on it through a copy of one of its files.
    let nested = br#"wrap: wrap "nested-${import (wrap "inner" ./sub/data)}" null"#;
    file(&mut nar, "default.nix", nested);
    entry(&mut nar, "sub", b"directory");
    file(&mut nar, "data", b"text");
    tokens(&mut nar, &[b")", b")", b")"]);
    let outer = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", br#""inner""#);
    tokens(&mut nar, &[b")"]);
    let inner = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let mut nar = vec![];
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "name", b"last");
    tokens(&mut nar, &[b")"]);
    let last = LargeSource::verify(&nar, &super::nar_hash(&nar)).unwrap();
    let archives = [&outer, &inner, &last];
    // Text, copied and generated sources, and recipes used as sources are
    // needed by a producer and again by the result.
    let expression = r#"let
        text = builtins.toFile "text" "see ${builtins.toFile "deep" "deep"}";
        copied = builtins.path { path = ./.; name = "all"; filter = path: type: true; };
        recipe = mk "recipe";
        shared = derivation {
          name = "shared";
          system = "x86_64-linux";
          builder = "/never-run";
          inherit text copied;
          plain = "${./input}";
          drv = recipe.drvPath;
        };
        wrap = name: input: derivation {
          inherit name input;
          system = "x86_64-linux";
          builder = "/never-run";
        };
        first = import (wrap "outer" shared) wrap;
        final = builtins.readFile "${wrap "last" first}/name";
      in derivation {
        name = final;
        system = "x86_64-linux";
        builder = "/never-run";
        inherit first shared text copied;
      }"#;

    let mut producers: Vec<FlakeClosure> = vec![];
    let restarted = loop {
        let imports: Vec<_> = producers
            .iter()
            .zip(archives)
            .map(|(producer, archive)| {
                ImportedOutput::from_trusted_output(producer, &producer.outputs()["out"], archive)
                    .unwrap()
            })
            .collect();
        let step = with_imports(expression, &imports).unwrap();
        drop(imports);
        match step {
            EvaluationStep::NeedsOutput { producer, .. } => producers.push(producer),
            resolved => break resolved,
        }
    };
    assert_eq!(producers.len(), archives.len());

    let known = Known {
        outputs: producers.iter().zip(archives).collect(),
        demands: Default::default(),
    };
    let continued = with_options(
        expression,
        SourceOptions {
            realizer: Some(&known),
            ..Default::default()
        },
    );
    assert_eq!(continued.unwrap(), restarted);
    assert_eq!(known.demands.get(), archives.len());
}

#[test]
fn a_refused_or_mismatched_output_stops_evaluation() {
    struct Refuse;
    impl<'a> OutputRealizer<'a> for Refuse {
        fn realize(&self, _: &FlakeClosure) -> Option<ImportedOutput<'a>> {
            None
        }
    }
    struct Other<'a>(&'a FlakeClosure, &'a LargeSource<'a>);
    impl<'a> OutputRealizer<'a> for Other<'a> {
        fn realize(&self, _: &FlakeClosure) -> Option<ImportedOutput<'a>> {
            let path = &self.0.outputs()["dev"];
            Some(ImportedOutput::from_trusted_output(self.0, path, self.1).unwrap())
        }
    }
    let EvaluationStep::NeedsOutput { producer, .. } = step("import generated.dev").unwrap() else {
        panic!("expected a demand")
    };
    let root = archive(&[("default.nix", "true")]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    for expression in [
        "import generated",
        "(builtins.tryEval (import generated)).value",
    ] {
        let error = with_options(
            expression,
            SourceOptions {
                realizer: Some(&Refuse),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(error.root(), Error::UnrealizedOutput { output, .. } if output == "out"),
            "{expression}: {error}"
        );
        let error = with_options(
            expression,
            SourceOptions {
                realizer: Some(&Other(&producer, &source)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                error.root(),
                Error::InvalidPackage("incorrect import from derivation output")
            ),
            "{expression}: {error}"
        );
    }
}

#[cfg(unix)]
mod closure {
    use super::*;
    use jdix_store::source::{ClosureFiles, ClosureObject, SourceSnapshot};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::symlink;

    const MID: &str = "/nix/store/00000000000000000000000000000001-mid";
    const LOW: &str = "/nix/store/00000000000000000000000000000002-low";
    const OTHER: &str = "/nix/store/00000000000000000000000000000003-other";

    // The output `top` links into `mid`, whose files mention `low`.
    const TOP: &str = r#"let
        top = derivation { name = "top"; system = "x86_64-linux"; builder = "/never"; };
        read = builtins.readFile "${top}/members";
        members = builtins.filter builtins.isString (builtins.split "\n" read);
        mid = builtins.elemAt members 0;
        low = builtins.elemAt members 1;
        paths = builtins.mapAttrs (_: value: value.path or false);
        context = value: paths (builtins.getContext value);
      in assert EXPR;
        derivation { name = "done"; system = "x86_64-linux"; builder = "/never"; }"#;

    struct Fixture {
        dir: tempfile::TempDir,
        top: SourceSnapshot,
        mid: String,
        low: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let [top, mid, low] = ["top", "mid", "low"].map(|name| dir.path().join(name));
            for path in [&top, &mid.join("lib/inner"), &low] {
                fs::create_dir_all(path).unwrap();
            }
            fs::write(top.join("members"), format!("{MID}\n{LOW}\n")).unwrap();
            fs::write(low.join("data"), "data").unwrap();
            fs::write(low.join("ld.so"), "loader").unwrap();
            fs::write(mid.join("loader"), format!("{LOW}/ld.so")).unwrap();
            fs::write(mid.join("two"), format!("{MID} {LOW} {OTHER}")).unwrap();
            for (target, link) in [
                (format!("{MID}/loader"), top.join("loader")),
                (format!("{MID}/lib"), top.join("lib")),
                (format!("{MID}/tolow/data"), top.join("chain")),
                (format!("{MID}/none"), top.join("dangling")),
                (format!("{OTHER}/file"), top.join("other")),
                ("/etc/hostname".into(), top.join("etc")),
                (LOW.into(), mid.join("tolow")),
            ] {
                symlink(target, link).unwrap();
            }
            let hash = |path| {
                let object = SourceSnapshot::capture_output(path).unwrap();
                object.index().unwrap().nix_nar_hash()
            };
            Self {
                mid: hash(&mid),
                low: hash(&low),
                top: SourceSnapshot::capture_output(&top).unwrap(),
                dir,
            }
        }

        fn files(&self, path: &str) -> ClosureFiles {
            let archive = self.top.index().unwrap();
            ClosureFiles::new(
                [
                    (path, "top", archive.nix_nar_hash(), vec![MID, LOW]),
                    (MID, "mid", self.mid.clone(), vec![MID, LOW]),
                    (LOW, "low", self.low.clone(), vec![]),
                ]
                .map(|(store_path, name, nar_hash, references)| {
                    let object = ClosureObject {
                        path: self.dir.path().join(name),
                        nar_hash,
                        references: references.into_iter().map(Into::into).collect(),
                    };
                    (store_path.into(), object)
                })
                .into(),
            )
        }
    }

    fn evaluate(assertion: &str) -> Result<BTreeMap<String, String>, Error> {
        evaluate_in(&Fixture::new(), assertion)
    }

    fn evaluate_in(fixture: &Fixture, assertion: &str) -> Result<BTreeMap<String, String>, Error> {
        let expression = TOP.replace("EXPR", assertion);
        let EvaluationStep::NeedsOutput { producer, .. } = with_imports(&expression, &[])? else {
            panic!("expected a demand for the output: {assertion}");
        };
        let path = &producer.outputs()["out"];
        let files = fixture.files(path);
        let references = BTreeSet::from([MID.to_owned(), LOW.to_owned()]);
        let archive = fixture.top.index().unwrap();
        let imported = ImportedOutput::from_trusted_output(&producer, path, &archive)
            .unwrap()
            .with_references(&references)
            .unwrap()
            .with_closure(&files)
            .unwrap();
        match with_imports(&expression, &[imported])? {
            EvaluationStep::Resolved(resolved) => {
                let mut read = resolved.closure.imported_outputs;
                assert!(read.remove(path).is_some());
                Ok(read)
            }
            EvaluationStep::NeedsOutput { .. } => panic!("repeated demand: {assertion}"),
        }
    }

    #[test]
    fn links_out_of_an_imported_output_read_the_object_they_name() {
        // Black-box answers of Nix 2.36.0. The text's context comes from the
        // object that holds the file.
        for assertion in [
            r#"builtins.readFile "${top}/loader" == "/nix/store/00000000000000000000000000000002-low/ld.so""#,
            r#"context (builtins.readFile "${top}/loader") == { ${low} = true; }"#,
            r#"builtins.readFile "${top}/chain" == "data""#,
            r#"!builtins.hasContext (builtins.readFile "${top}/chain")"#,
            r#"builtins.hashFile "sha256" "${top}/chain" == builtins.hashString "sha256" "data""#,
            r#"builtins.readFileType "${top}/loader" == "symlink""#,
            r#"builtins.readDir "${top}/lib" == { inner = "directory"; }"#,
            r#"map (p: builtins.pathExists "${top}/${p}") [ "loader" "lib" "lib/inner" "lib/none" "dangling" ]
                == [ true true true false true ]"#,
        ] {
            evaluate(assertion).unwrap_or_else(|error| panic!("{assertion}: {error}"));
        }
        let fixture = Fixture::new();
        assert_eq!(
            evaluate_in(&fixture, r#"builtins.readFile "${top}/chain" == "data""#).unwrap(),
            BTreeMap::from([
                (MID.into(), fixture.mid.clone()),
                (LOW.into(), fixture.low.clone())
            ])
        );
        for refused in [
            r#"builtins.readFile "${top}/etc" == """#,
            r#"builtins.readFile "${top}/other" == """#,
            r#"builtins.readFile "${top}/dangling" == """#,
            r#"builtins.readFile "${top}/lib" == """#,
            r#"builtins.readFileType "${top}/lib/inner" == """#,
        ] {
            assert!(evaluate(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_read_output_makes_its_closure_readable_by_path() {
        for assertion in [
            // The shape of a filter over closureInfo's store-paths.
            r#"builtins.filter (p: p != "" && builtins.pathExists (p + "/lib")
                && builtins.readFileType (p + "/lib") == "directory") members == [ mid ]"#,
            r#"!builtins.hasContext mid"#,
            r#"builtins.readFile (low + "/data") == "data""#,
            r#"builtins.readFile (mid + "/tolow/data") == "data""#,
            r#"builtins.readFile (mid + "/none/../tolow//./data") == "data""#,
            r#"builtins.readDir mid == { lib = "directory"; loader = "regular"; tolow = "symlink"; two = "regular"; }"#,
            r#"context (builtins.readFile (mid + "/two")) == { ${mid} = true; ${low} = true; }"#,
            r#"map (p: builtins.pathExists (mid + p)) [ "" "/" "/lib/" "/lib/inner" "/loader/" "/loader/x" "/none" "/tolow/" "/tolow/none" ]
                == [ true true true true false false false true false ]"#,
            r#"builtins.pathExists (builtins.readFile (mid + "/loader"))"#,
        ] {
            evaluate(assertion).unwrap_or_else(|error| panic!("{assertion}: {error}"));
        }
        let fixture = Fixture::new();
        assert_eq!(
            evaluate_in(&fixture, r#"builtins.pathExists (low + "/data")"#).unwrap(),
            BTreeMap::from([(LOW.into(), fixture.low.clone())])
        );
        for refused in [
            r#"builtins.pathExists "/nix/store/00000000000000000000000000000003-other""#,
            r#"builtins.readFile (mid + "/none") == """#,
            r#"builtins.readFile (mid + "/lib") == """#,
            r#"builtins.readFileType (mid + "/tolow/data") == "regular""#,
        ] {
            assert!(
                evaluate(&format!(r#"mid != "" && {refused}"#)).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_closure_object_that_changed_on_disk_never_gives_an_answer() {
        let queries = [
            r#"builtins.readFile "${top}/chain" != """#,
            r#"builtins.readDir low != { }"#,
            r#"builtins.pathExists (low + "/none") || true"#,
        ];
        let fixture = Fixture::new();
        let data = fixture.dir.path().join("low/data");
        for change in ["DATA", "data and more"] {
            fs::write(&data, change).unwrap();
            for query in queries {
                let error = evaluate_in(&fixture, query).unwrap_err();
                assert!(matches!(error.root(), Error::SourceRead(_)), "{error}");
            }
        }
        fs::write(&data, "data").unwrap();
        for query in queries {
            evaluate_in(&fixture, query).unwrap();
        }
        fs::remove_dir_all(fixture.dir.path().join("low")).unwrap();
        for query in queries {
            let error = evaluate_in(&fixture, query).unwrap_err();
            assert!(matches!(error.root(), Error::SourceRead(_)), "{error}");
        }
    }

    #[test]
    fn a_closure_object_beyond_the_work_left_is_not_read() {
        let fixture = Fixture::new();
        // A sparse file that would take many minutes to hash.
        let data = fs::File::options()
            .write(true)
            .open(fixture.dir.path().join("low/data"))
            .unwrap();
        data.set_len(1 << 40).unwrap();
        let query = r#"builtins.pathExists (low + "/ld.so")"#;
        let error = evaluate_in(&fixture, query).unwrap_err();
        assert_eq!(error.root(), &Error::Limit);
    }

    #[test]
    fn closure_paths_stay_unreadable_before_their_output_is_read() {
        // Nothing has read `top` when the literal path is checked, so the
        // demand for it never comes.
        let expression = TOP.replace("EXPR", &format!(r#"builtins.pathExists "{MID}""#));
        assert_eq!(
            with_imports(&expression, &[]).unwrap_err().root(),
            &Error::Unsupported("pathExists on a store path string")
        );
    }

    #[test]
    fn a_closure_must_hold_the_output_that_was_verified() {
        let fixture = Fixture::new();
        let expression = TOP.replace("EXPR", r#"read != """#);
        let EvaluationStep::NeedsOutput { producer, .. } = with_imports(&expression, &[]).unwrap()
        else {
            panic!("expected a demand for the output");
        };
        let path = &producer.outputs()["out"];
        let archive = fixture.top.index().unwrap();
        let bind = |files: &ClosureFiles| {
            ImportedOutput::from_trusted_output(&producer, path, &archive)
                .unwrap()
                .with_closure(files)
                .map(|_| ())
        };
        assert_eq!(bind(&fixture.files(path)), Ok(()));
        let missing = Err(Error::InvalidPackage(
            "import from derivation closure lacks its output",
        ));
        assert_eq!(bind(&ClosureFiles::default()), missing);
        assert_eq!(bind(&fixture.files(OTHER)), missing);
    }
}
