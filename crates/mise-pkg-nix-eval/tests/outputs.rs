use mise_pkg_nix_eval::{Error, Value, evaluate_output};

#[test]
fn select_a_package_from_explicit_inputs_without_forcing_unrelated_outputs() {
    let source = r#"
        {
          description = "synthetic package catalogue";
          outputs = { catalog, self, ... }:
            let package = name: {
              name = name;
              revision = self.rev;
              storePath = catalog.jq;
            };
            in {
              packages.x86_64-linux."jq.bin" = package "jq";
              packages.x86_64-linux.other = throw "unavailable";
              checks = throw "no builder";
            };
        }
    "#;
    let rev = Value::String("test-rev".into());
    let path = Value::String("fixture-path".into());
    let inputs = [
        (
            "catalog".into(),
            Value::Attrs([("jq".into(), path.clone())].into()),
        ),
        (
            "self".into(),
            Value::Attrs([("rev".into(), rev.clone())].into()),
        ),
    ]
    .into();
    assert_eq!(
        evaluate_output(source, &inputs, &["packages", "x86_64-linux", "jq.bin"]),
        Ok(Value::Attrs(
            [
                ("name".into(), Value::String("jq".into())),
                ("revision".into(), rev),
                ("storePath".into(), path),
            ]
            .into()
        ))
    );
    assert_eq!(
        evaluate_output(source, &inputs, &["checks"]),
        Err(Error::Throw("no builder".into()))
    );
}

#[test]
fn report_missing_outputs_inputs_and_paths_without_fallback() {
    let inputs = Default::default();
    for (source, name) in [
        ("{}", "outputs"),
        ("{ outputs = { catalog }: catalog; }", "catalog"),
        ("{ outputs = args: {}; }", "package"),
    ] {
        assert_eq!(
            evaluate_output(source, &inputs, &["package"]),
            Err(Error::Missing(name.into()))
        );
    }
}
