use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn aliases_capture_supplied_fields_without_inserting_defaults() {
    for pattern in [
        "args@{ mode ? \"fast\", ... }",
        "{ mode ? \"fast\", ... }@args",
    ] {
        let source = format!(
            r#"({pattern}: [ mode (args.mode or "missing") args.count ]) {{ count = 42; }}"#
        );
        assert_eq!(
            evaluate(&source),
            Ok(Value::List(vec![
                Value::String("fast".into()),
                Value::String("missing".into()),
                Value::Int(42)
            ]))
        );
    }
}

#[test]
fn defaults_can_read_raw_arguments_lazily() {
    assert_eq!(
        evaluate(
            r#"(args@{ result ? args.count, ... }: result) { count = 42; ignored = throw "unused"; }"#
        ),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("({ a ? args.b, b ? 2 }@args: a) {}"),
        Err(Error::Missing("b".into()))
    );
    assert_eq!(
        evaluate("({}@args: args) {}"),
        Ok(Value::Attrs(Default::default()))
    );
}

#[test]
fn reject_colliding_aliases_and_unexpected_fields() {
    for expr in ["(x@{ x }: x) {}", "({ x ? 1 }@x: x) {}"] {
        assert_eq!(evaluate(expr), Err(Error::Duplicate("x".into())));
    }
    assert_eq!(
        evaluate("({ x ? 1 }@args: args) { args = 1; }"),
        Err(Error::Unexpected("args".into()))
    );
    for expr in ["left@{ x }@right: x", "{ x }@: x", "name@: name"] {
        assert!(matches!(evaluate(expr), Err(Error::Syntax { .. })));
    }
}

#[test]
fn path_presence_forces_only_intermediate_values() {
    for expr in [
        r#"{ x = throw "unused"; } ? x"#,
        r#"{ a.b = null; } ? a.b"#,
        r#"let key = "b"; in { a.b = true; } ? a.${key}"#,
        r#"builtins.hasAttr "x" { x = throw "hidden"; }"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in [
        "null ? x",
        "{ a = 1; } ? a.b",
        r#"{} ? a.${throw "unused"}"#,
        "{ x = 1; } ? x ? y",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(false)), "{expr}");
    }
    assert_eq!(
        evaluate(r#"{ x = throw "forced"; } ? x.y"#),
        Err(Error::Throw("forced".into()))
    );
    assert!(matches!(
        evaluate(r#"builtins.hasAttr "x" 1"#),
        Err(Error::Type(_))
    ));
}

#[test]
fn presence_and_dynamic_selection_use_the_raw_argument() {
    let source = r#"let f = args@{ name ? "demo", ... }:
        if args ? name then builtins.getAttr "name" args else "default";
        in [ (f {}) (f { name = null; }) ]"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::List(vec![
            Value::String("default".into()),
            Value::Null
        ]))
    );
    assert_eq!(
        evaluate(r#"builtins.getAttr "a.b" { a.b = 1; }"#),
        Err(Error::Missing("a.b".into()))
    );
    assert_eq!(
        evaluate("let f = x: { y = x; }; in f 1 ? y == true"),
        Ok(Value::Bool(true))
    );
}

#[test]
fn demand_names_before_builtin_sets_and_stop_at_missing_path_components() {
    for builtin in ["hasAttr", "getAttr"] {
        assert!(matches!(
            evaluate(&format!(r#"builtins.{builtin} 1 (throw "set")"#)),
            Err(Error::Type(_))
        ));
        assert!(matches!(
            evaluate(&format!(r#"builtins.{builtin} "name" null"#)),
            Err(Error::Type(_))
        ));
    }
    assert_eq!(
        evaluate(r#"builtins.getAttr "x" { y = throw "unused"; }"#),
        Err(Error::Missing("x".into()))
    );
    assert_eq!(
        evaluate(r#"(throw "base") ? ${throw "key"}"#),
        Err(Error::Throw("base".into()))
    );
    assert_eq!(
        evaluate(r#"null ? ${throw "key"}"#),
        Err(Error::Throw("key".into()))
    );
    assert_eq!(
        evaluate(r#"{ a = 1; } ? a.${throw "key"}"#),
        Err(Error::Throw("key".into()))
    );
    assert_eq!(
        evaluate(r#"({ a ? 1, ... }@args: a) { a = throw "forced"; }"#),
        Err(Error::Throw("forced".into()))
    );
}

#[test]
fn plan_release_and_debug_packages_from_one_locked_flake() {
    let plan = |system, name| {
        mise_pkg_nix_eval::plan_locked_package(
            include_str!("fixtures/requests/flake.nix"),
            include_str!("fixtures/locked/flake.lock"),
            system,
            name,
        )
        .unwrap()
    };
    let release = plan("x86_64-linux", "default");
    assert_eq!(release.name, "search-release");
    assert_eq!(release.system, "x86_64-linux");
    assert_eq!(release.builder, "/bin/echo");
    assert_eq!(
        release.args,
        [
            "target=x86_64-linux\nprofile=release (preset)\n",
            "index,tls",
            "--strip"
        ]
    );
    let debug = plan("aarch64-darwin", "debug");
    assert_eq!(debug.name, "search-debug");
    assert_eq!(debug.system, "aarch64-darwin");
    assert_eq!(
        debug.args,
        ["target=aarch64-darwin\nprofile=debug (caller)\n", ""]
    );
}

#[test]
fn aliases_are_lexical_and_do_not_enable_new_builtins() {
    assert_eq!(
        evaluate("let args = {}; in ({ ... }@args: with { args = {}; }; args ? z) { z = null; }"),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(r#"({ ... }@args: args.args) { args = "field"; }"#),
        Ok(Value::String("field".into()))
    );
    for expr in [
        r#"builtins.getAttr "readFile" builtins"#,
        "builtins ? readFile",
    ] {
        assert!(matches!(
            evaluate(expr),
            Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
        ));
    }
}

#[test]
fn presence_checks_share_the_evaluation_budget() {
    let source = format!(
        r#"let k = "{}"; f = _: {{}} ? ${{k}}; in builtins.filter f [{}]"#,
        "x".repeat(100_000),
        "0 ".repeat(100)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}
