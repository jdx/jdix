use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package_bundle};

#[test]
fn map_attrs_demands_the_set_before_even_checking_the_callback() {
    for callback in [
        r#"(throw "callback")"#,
        "1",
        r#"(name: throw "first call")"#,
    ] {
        let expr = format!(
            r#"builtins.attrNames (builtins.mapAttrs {callback} {{ x = throw "value"; }})"#
        );
        assert_eq!(
            evaluate(&expr),
            Ok(Value::List(vec![Value::String("x".into())])),
            "{expr}"
        );
    }
    assert_eq!(
        evaluate("builtins.mapAttrs 1 {}"),
        Ok(Value::Attrs(Default::default()))
    );
    assert_eq!(
        evaluate(r#"builtins.mapAttrs (throw "callback") (throw "set")"#),
        Err(Error::Throw("set".into()))
    );
    assert!(matches!(
        evaluate(r#"builtins.mapAttrs (throw "callback") []"#),
        Err(Error::Type(_))
    ));
}

#[test]
fn selection_applies_the_name_then_the_lazy_original_value() {
    let expr =
        r#"builtins.mapAttrs (name: value: name) { "" = throw "empty"; "ü" = throw "unicode"; }"#;
    assert_eq!(evaluate(expr), evaluate(r#"{ "" = ""; "ü" = "ü"; }"#));
    let expr = r#"let
        x = builtins.mapAttrs (n: v: if n == "a" then x.b else v + n)
            { a = throw "ignored"; b = "key-"; c = throw "unselected"; };
    in x.a"#;
    assert_eq!(evaluate(expr), Ok(Value::String("key-b".into())));
    let cycle = "let x = builtins.mapAttrs (n: v: x.a) { a = 1; }; in x.a";
    assert_eq!(evaluate(cycle), Err(Error::Recursion));
    let growing = "let f = x: (builtins.mapAttrs (n: v: f v) { a = x; }).a; in f 1";
    assert_eq!(evaluate(growing), Err(Error::Limit));
    for callback in ["1", "(name: 1)"] {
        let expr = format!(r#"(builtins.mapAttrs {callback} {{ a = throw "input"; }}).a"#);
        assert!(matches!(evaluate(&expr), Err(Error::Type(_))), "{expr}");
    }
    let first = r#"(builtins.mapAttrs (name: throw "first") { a = throw "input"; }).a"#;
    assert_eq!(evaluate(first), Err(Error::Throw("first".into())));
}

#[test]
fn removal_ignores_duplicate_and_absent_names_and_shares_retained_values() {
    let expr = r#"let
        f = x: x;
        xs = { a = throw "removed"; b = f; c = throw "removed"; d = 4; };
    in (builtins.removeAttrs xs [ "c" "a" "a" "d" "absent" "c" ]) == { b = f; }"#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
    let keys = r#"builtins.attrNames (removeAttrs { x = throw "kept"; } [ "other" ])"#;
    assert_eq!(
        evaluate(keys),
        Ok(Value::List(vec![Value::String("x".into())]))
    );
    let scope = r#"let h = { removeAttrs = _: _: false; }; in with h;
        [ (removeAttrs {} []) (h.removeAttrs {} []) ]"#;
    assert_eq!(evaluate(scope), evaluate("[ {} false ]"));
    assert_eq!(
        evaluate("mapAttrs"),
        Err(Error::Undefined("mapAttrs".into()))
    );
}

#[test]
fn removal_demands_the_set_then_every_string_name_in_order() {
    for (expr, message) in [
        (r#"removeAttrs (throw "set") (throw "names")"#, "set"),
        (
            r#"removeAttrs {} [ (throw "first") (throw "last") ]"#,
            "first",
        ),
        (
            r#"removeAttrs { x = throw "removed"; } [ "x" (throw "last") ]"#,
            "last",
        ),
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw(message.into())), "{expr}");
    }
    for expr in [
        r#"removeAttrs 1 (throw "names")"#,
        "removeAttrs {} {}",
        r#"removeAttrs {} [ 1 (throw "later") ]"#,
        r#"removeAttrs {} [ { __toString = _: "x"; } ]"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
    for expr in ["builtins.mapAttrs 1 builtins", "removeAttrs builtins []"] {
        assert!(
            matches!(evaluate(expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn repeated_transforms_and_duplicate_long_names_consume_work() {
    let fields = (0..1000)
        .map(|i| format!("p{i} = null; "))
        .collect::<String>();
    for expr in ["builtins.mapAttrs 1 xs", r#"removeAttrs xs [ "missing" ]"#] {
        let source = format!(
            "let xs = {{ {fields} }}; in map (_: builtins.isAttrs ({expr})) [ {} ]",
            "0 ".repeat(80)
        );
        assert_eq!(evaluate(&source), Err(Error::Limit));
    }
    let source = format!(
        r#"let name = "{}"; in removeAttrs {{}} [ {} ]"#,
        "a".repeat(4096),
        "name ".repeat(1024)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

#[test]
fn multi_system_flake_only_demands_the_requested_package() {
    let files = [
        (
            "flake.nix".into(),
            include_str!("fixtures/multi-system/flake.nix").into(),
        ),
        (
            "package.nix".into(),
            include_str!("fixtures/multi-system/package.nix").into(),
        ),
    ]
    .into();
    let plan = |system| {
        plan_locked_package_bundle(
            &files,
            include_str!("fixtures/locked/flake.lock"),
            system,
            "default",
        )
    };
    for (system, arch, name) in [
        ("x86_64-linux", "amd64", "tool-1-amd64"),
        ("aarch64-linux", "arm64", "tool-2-arm64"),
    ] {
        assert_eq!(
            plan(system),
            Ok(PackagePlan {
                name: name.into(),
                system: system.into(),
                builder: "/bin/echo".into(),
                args: vec![
                    "--target".into(),
                    system.into(),
                    "--arch".into(),
                    arch.into()
                ],
            })
        );
    }
    assert_eq!(
        plan("aarch64-darwin"),
        Err(Error::Missing("aarch64-darwin".into()))
    );
    assert_eq!(
        plan("riscv64-linux"),
        Err(Error::Throw("unconfigured".into()))
    );
}

#[test]
fn wide_mapped_sets_only_apply_the_selected_keys() {
    let fields = (0..1000)
        .map(|i| format!("p{i} = null; "))
        .collect::<String>();
    // Charging two additional application thunks for every unused key would
    // exhaust the work budget even though only one field per set is needed.
    let source = format!(
        "let xs = {{ {fields} }}; in map (_: (builtins.mapAttrs (k: v: k) xs).p999) [ {} ]",
        "0 ".repeat(28)
    );
    assert_eq!(
        evaluate(&source),
        Ok(Value::List(vec![Value::String("p999".into()); 28]))
    );
}

#[test]
fn mapped_fields_detect_recursion_during_the_first_application() {
    for expr in [
        "builtins.mapAttrs (key: xs.a) { a = 1; }",
        "builtins.zipAttrsWith (key: xs.a) [ { a = 1; } ]",
    ] {
        assert_eq!(
            evaluate(&format!("let xs = {expr}; in xs.a")),
            Err(Error::Recursion)
        );
    }
}

#[test]
fn declared_and_generated_names_share_order_and_collision_rules() {
    let expr = r#"
        let
          declared = { a = 1; c = 3; };
          aKey = "a";
          bKey = "b";
          generated = { ${bKey} = 2; ${aKey} = 4; };
          merged = declared // generated;
          grouped = builtins.zipAttrsWith (k: vs: [k vs]) [ declared generated ];
          names = builtins.mapAttrs (k: _: k) merged;
        in merged == { a = 4; b = 2; c = 3; }
            && (generated // declared).a == 1
            && grouped.a == ["a" [1 4]]
            && builtins.attrValues names == ["a" "b" "c"]
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
    assert_eq!(
        evaluate(r#"let key = "a"; in { a = 1; ${key} = 2; }"#),
        Err(Error::Duplicate("a".into()))
    );
}
