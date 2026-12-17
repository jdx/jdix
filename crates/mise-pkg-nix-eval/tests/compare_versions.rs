use mise_pkg_nix_eval::{CompatibilityTarget, Error, Value, evaluate};

#[test]
fn orders_nix_components_instead_of_semver() {
    // Independent probes against Nix 2.36.0, including the boundary at
    // which an all-digit component starts comparing as ordinary text.
    for (left, right, expected) in [
        ("2.9", "2.18", -1),
        ("01-000", "1.0", 0),
        ("...", "--", 0),
        ("1..2", "1-2-", 0),
        ("1", "1.0", -1),
        ("1.2pre", "1.2", -1),
        ("1.2pre2", "1.2-pre10", -1),
        ("pre", "!", -1),
        ("1.pre", "1.alpha", -1),
        ("1", "1-rc", -1),
        ("1.rc", "1.0", -1),
        ("1.π", "1.ε", 1),
        ("1.2+build", "1.2", 1),
        ("2147483647", "2147483648", 1),
        ("2147483648", "10000000000", 1),
        ("00000000000000000000000000000001", "1", 0),
    ] {
        for (a, b, n) in [(left, right, expected), (right, left, -expected)] {
            let expr = format!(r#"builtins.compareVersions "{a}" "{b}""#);
            assert_eq!(evaluate(&expr), Ok(Value::Int(n)), "{expr}");
        }
    }
}

#[test]
fn compares_strings_only_when_fully_applied() {
    assert_eq!(
        evaluate(r#"builtins.isFunction (builtins.compareVersions (throw "unused"))"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(r#"map (builtins.compareVersions "1.2") ["1" "1-02" "1.3"]"#),
        Ok(Value::List(vec![
            Value::Int(1),
            Value::Int(0),
            Value::Int(-1)
        ]))
    );
    for source in [
        r#"builtins.compareVersions 1 (throw "unused")"#,
        r#"builtins.compareVersions "1" null"#,
        r#"builtins.compareVersions { __toString = _: "1"; } "2""#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(r#"builtins.compareVersions (throw "left") (throw "right")"#),
        Err(Error::Throw("left".into()))
    );
    let source = format!(
        r#"let v = "{}"; in builtins.all (_: builtins.compareVersions v v == 0) (builtins.genList (x: x) 100)"#,
        "1.".repeat(32_000)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

#[test]
fn version_gates_are_explicit_and_report_unmet_requirements() {
    let gate = r#"
        let
          requirements = [
            { key = "reports"; ok = builtins ? nixVersion; }
            { key = "minimum"; ok = builtins ? nixVersion &&
                builtins.compareVersions "2.18" builtins.nixVersion != 1; }
          ];
          check = builtins.partition ({ ok, ... }: ok) requirements;
          missing = map (x: x.key) check.wrong;
        in if missing == [] then map (x: x.key) check.right
           else abort (builtins.concatStringsSep "," missing)
    "#;
    assert!(matches!(
        evaluate(gate),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
    let target = CompatibilityTarget::Nix2_36;
    for requirement in ["2.18", "2.36.0pre", "2.36.0"] {
        assert_eq!(
            target.evaluate(&gate.replace("2.18", requirement)),
            Ok(Value::List(vec![
                Value::String("reports".into()),
                Value::String("minimum".into())
            ]))
        );
    }
    for requirement in ["2.36.0a", "2.37", "3"] {
        assert_eq!(
            target.evaluate(&gate.replace("2.18", requirement)),
            Err(Error::Abort("minimum".into()))
        );
    }
    assert_eq!(
        target.evaluate(r#"builtins.getAttr "nixVersion" builtins"#),
        Ok(Value::String("2.36.0".into()))
    );
    assert!(matches!(
        target.evaluate(r#"builtins.readFile "manifest""#),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
    assert!(matches!(
        evaluate("builtins.nixVersion"),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
}

#[test]
fn only_the_explicit_target_reports_the_language_version() {
    // Nix 2.36.0 reports the integer 6. Nixpkgs checks the language
    // version before constructing closure metadata.
    let target = CompatibilityTarget::Nix2_36;
    for expr in [
        "assert builtins.langVersion >= 5; builtins.langVersion",
        r#"builtins.getAttr "langVersion" builtins"#,
        "with builtins; langVersion",
        "(builtins.tryEval builtins.langVersion).value",
    ] {
        assert_eq!(target.evaluate(expr), Ok(Value::Int(6)), "{expr}");
    }
    assert_eq!(
        target.evaluate("builtins ? langVersion"),
        Ok(Value::Bool(true))
    );
    assert!(target.evaluate("langVersion").is_err());
    for expr in [
        "builtins.langVersion",
        "builtins.langVersion or 0",
        "builtins ? langVersion",
    ] {
        assert!(
            matches!(evaluate(expr), Err(Error::UnsupportedBuiltin(name)) if name == "langVersion"),
            "{expr}"
        );
    }
}

#[test]
fn abort_is_distinct_from_throw_and_does_not_coerce_scalars() {
    assert_eq!(
        evaluate(r#"builtins.abort { __toString = _: "stop"; }"#),
        Err(Error::Abort("stop".into()))
    );
    assert_eq!(
        evaluate(r#"abort (throw "stop")"#),
        Err(Error::Throw("stop".into()))
    );
    assert!(matches!(evaluate("abort 1"), Err(Error::Type(_))));
}
