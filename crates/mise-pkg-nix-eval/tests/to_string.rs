use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package};

#[test]
fn explicit_coercion_handles_primitives_and_lists() {
    for (expr, expected) in [
        ("(-42)", "-42"),
        ("true", "1"),
        ("false", ""),
        ("null", ""),
        (r#""λ""#, "λ"),
        ("[]", ""),
        (r#"[ "" false null true ]"#, "   1"),
        ("[ [] 1 [] [] 2 ]", "1 2"),
        ("[ 1 [2 []] 3 ]", "1 2  3"),
        ("[ [1 2] [[]] 3 [] ]", "1 2  3 "),
        ("(map (x: []) [1 2])", ""),
    ] {
        assert_eq!(
            evaluate(&format!("builtins.toString {expr}")),
            Ok(Value::String(expected.into())),
            "{expr}"
        );
    }
}

#[test]
fn set_conversion_prefers_the_method_and_leaves_unrelated_fields_lazy() {
    assert_eq!(
        evaluate(
            r#"toString {
        n = 42;
        __toString = self: [ self.n true ];
        outPath = throw "ignored";
    }"#
        ),
        Ok(Value::String("42 1".into()))
    );
    assert_eq!(
        evaluate(r#"toString { outPath = { outPath = "plain"; }; unused = throw "unused"; }"#),
        Ok(Value::String("plain".into()))
    );
    assert_eq!(
        evaluate(r#"toString { __toString = self: throw "bad"; outPath = "ignored"; }"#),
        Err(Error::Throw("bad".into()))
    );
    for expr in ["{}", "(x: x)", "{ __toString = null; outPath = 42; }"] {
        assert!(matches!(
            evaluate(&format!("toString {expr}")),
            Err(Error::Type(_))
        ));
    }
}

#[test]
fn interpolation_still_requires_strings_and_never_reads_from_the_host() {
    assert_eq!(
        evaluate(r#""v${toString 42}""#),
        Ok(Value::String("v42".into()))
    );
    assert!(matches!(evaluate(r#""${42}""#), Err(Error::Type(_))));
    assert!(matches!(
        evaluate(r#""${{ outPath = "text"; }}""#),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
    assert!(matches!(
        evaluate(r#"toString { outPath = builtins.readFile "file"; }"#),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
}

#[test]
fn bound_cycles_deep_conversions_and_expansion_of_shared_strings() {
    for expr in ["[x]", "{ outPath = x; }", "{ __toString = self: self; }"] {
        assert_eq!(
            evaluate(&format!("let x = {expr}; in toString x")),
            Err(Error::Recursion)
        );
    }
    assert_eq!(
        evaluate("let x = { __toString = self: toString self; }; in toString x"),
        Err(Error::Limit)
    );
    let expr = format!(
        r#"let s = "{}"; in toString [{}]"#,
        "a".repeat(100_000),
        "s ".repeat(100)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn plan_explicitly_converted_arguments_without_coercing_derivations() {
    let source = r#"{
        outputs = { self }: {
            packages.x86_64-linux.default = builtins.derivation {
                name = "numbers";
                system = "x86_64-linux";
                builder = "/bin/echo";
                args = builtins.map builtins.toString [ 42 true null [1 2] ];
            };
        };
    }"#;
    let plan = |expr: &str| {
        plan_locked_package(
            expr,
            include_str!("fixtures/locked/flake.lock"),
            "x86_64-linux",
            "default",
        )
    };
    assert_eq!(plan(source).unwrap().args, ["42", "1", "", "1 2"]);
    let unsupported = source.replace("42 true", "(builtins.derivation {}) true");
    assert!(matches!(
        plan(&unsupported),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
}

#[test]
fn path_names_split_strings_without_normalizing_them() {
    for (text, base, parent) in [
        ("", "", "."),
        ("/", "", "/"),
        ("///", "", "//"),
        ("leaf", "leaf", "."),
        ("/leaf", "leaf", "/"),
        ("a/β/", "β", "a/β"),
        ("a/b//", "", "a/b/"),
        ("a///b", "b", "a//"),
        (".././x", "x", "../."),
        ("a\\b", "a\\b", "."),
    ] {
        for (op, expected) in [("baseNameOf", base), ("dirOf", parent)] {
            for prefix in ["", "builtins."] {
                let expr = format!("{prefix}{op} {text:?}");
                assert_eq!(
                    evaluate(&expr),
                    Ok(Value::String(expected.into())),
                    "{expr}"
                );
            }
        }
    }
}

#[test]
fn path_names_use_string_coercion_and_share_the_work_limit() {
    assert_eq!(
        evaluate(r#"baseNameOf { __toString = _: "a/b"; outPath = throw "unused"; }"#),
        Ok(Value::String("b".into()))
    );
    assert_eq!(
        evaluate(r#"dirOf { outPath = "a/b"; }"#),
        Ok(Value::String("a".into()))
    );
    for op in ["dirOf", "baseNameOf"] {
        for arg in ["1", "null", "true", "[]", "{}", "{ outPath = 0; }"] {
            assert!(matches!(
                evaluate(&format!("{op} {arg}")),
                Err(Error::Type(_))
            ));
        }
        let expr = format!(
            r#"let x = "{}/a"; in map {op} (builtins.genList (_: x) 2048)"#,
            "x".repeat(8192)
        );
        assert_eq!(evaluate(&expr), Err(Error::Limit));
    }
}
