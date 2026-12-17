use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package};

// The reference cases use Nix 2.36 in offline, pure evaluation mode.
#[test]
fn attr_values_sorts_by_name_and_cat_attrs_keeps_list_order() {
    assert_eq!(
        evaluate(r#"builtins.attrValues { "ü" = 3; "" = 1; a = 2; }"#),
        evaluate("[ 1 2 3 ]")
    );
    assert_eq!(
        evaluate(r#"builtins.catAttrs "x" [ { x = 3; } {} { x = null; } { x = 1; } ]"#),
        evaluate("[ 3 null 1 ]")
    );
    assert_eq!(
        evaluate(r#"builtins.elemAt (builtins.attrValues { z = throw "last"; a = 1; }) 0"#),
        Ok(Value::Int(1))
    );
    assert_eq!(
        evaluate(r#"builtins.length (builtins.catAttrs "x" [ { x = throw "lazy"; } ])"#),
        Ok(Value::Int(1))
    );
}

#[test]
fn aggregation_checks_the_first_argument_before_the_list_but_only_when_complete() {
    for op in ["zipAttrsWith", "catAttrs"] {
        let partial = format!(r#"builtins.{op} (throw "first")"#);
        assert_eq!(
            evaluate(&format!("builtins.isFunction ({partial})")),
            Ok(Value::Bool(true))
        );
        for list in ["[]", r#"(throw "list")"#] {
            assert_eq!(
                evaluate(&format!("{partial} {list}")),
                Err(Error::Throw("first".into()))
            );
            assert!(matches!(
                evaluate(&format!("builtins.{op} 1 {list}")),
                Err(Error::Type(_))
            ));
        }
    }
    for expr in [
        "builtins.attrValues []",
        r#"builtins.catAttrs "field" {}"#,
        "builtins.zipAttrsWith (n: xs: xs) {}",
        r#"builtins.catAttrs "x" [ 1 (throw "later") ]"#,
        r#"builtins.zipAttrsWith (n: xs: xs) [ 1 (throw "later") ]"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn aggregation_visits_every_set_but_preserves_the_original_thunks() {
    for expr in [
        r#"builtins.elemAt (builtins.catAttrs "x" [ { x = throw "value"; } (throw "set") ]) 0"#,
        r#"(builtins.zipAttrsWith (n: throw "callback") [ { x = throw "value"; } (throw "set") ]).x"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw("set".into())));
    }
    for expr in [
        r#"builtins.catAttrs "f" [ s ]"#,
        "(builtins.zipAttrsWith (_: xs: xs) [ s ]).f",
    ] {
        let source = format!("let s = {{ f = x: x; }}; in builtins.attrValues s == {expr}");
        assert_eq!(evaluate(&source), Ok(Value::Bool(true)));
    }
}

#[test]
fn zip_groups_by_name_and_delays_both_callback_applications() {
    let grouped = r#"builtins.zipAttrsWith (name: xs: [ name xs ])
        [ { x = 1; a = 2; } {} { x = 3; } ]"#;
    assert_eq!(
        evaluate(grouped),
        evaluate(r#"{ x = [ "x" [ 1 3 ] ]; a = [ "a" [ 2 ] ]; }"#)
    );
    let lazy = r#"builtins.zipAttrsWith (key: throw "key") [ { a = throw "value"; } ]"#;
    assert_eq!(
        evaluate(&format!("builtins.attrNames ({lazy})")),
        evaluate(r#"[ "a" ]"#)
    );
    assert_eq!(
        evaluate(&format!("({lazy}).a")),
        Err(Error::Throw("key".into()))
    );
    let recursive = r#"let xs = builtins.zipAttrsWith
        (key: values: if key == "a" then xs.b else builtins.elemAt values 0)
        [ { a = throw "unused"; b = "ok"; } ]; in xs.a"#;
    assert_eq!(evaluate(recursive), Ok(Value::String("ok".into())));
    let cycle = "let xs = builtins.zipAttrsWith (key: values: xs.a) [ { a = 1; } ]; in xs.a";
    assert_eq!(evaluate(cycle), Err(Error::Recursion));
}

#[test]
fn repeated_sets_and_empty_sets_charge_work_before_expansion() {
    for expr in [
        "builtins.zipAttrsWith (n: xs: xs) many",
        r#"builtins.catAttrs "missing" many"#,
    ] {
        let forced = format!(
            "let xs = builtins.genList (_: {{}}) 512;
            many = builtins.concatLists (builtins.genList (_: xs) 512);
            in {expr}"
        );
        assert_eq!(evaluate(&forced), Err(Error::Limit));
    }
    // Reusing one already evaluated set still costs work for every field.
    for expr in [
        "builtins.attrNames (builtins.zipAttrsWith (n: xs: xs) many)",
        "builtins.foldl' (sum: set: sum + builtins.length (builtins.attrValues set)) 0 many",
    ] {
        let source = format!("let
            attrs = builtins.listToAttrs (builtins.genList (i: {{ name = toString i; value = i; }}) 256);
            many = builtins.genList (_: attrs) 2048;
            in {expr}");
        assert_eq!(evaluate(&source), Err(Error::Limit));
    }
}

#[test]
fn per_system_outputs_match_the_reference_derivations() {
    let source = include_str!("fixtures/aggregate/flake.nix");
    let lock = include_str!("fixtures/locked/flake.lock");
    for (system, name, args) in [
        ("x86_64-linux", "tool-amd64", vec!["--release", "--strip"]),
        (
            "aarch64-darwin",
            "tool-arm64",
            vec!["--release", "--sign", "--strip"],
        ),
    ] {
        assert_eq!(
            plan_locked_package(source, lock, system, "default"),
            Ok(PackagePlan {
                name: name.into(),
                system: system.into(),
                builder: "/bin/echo".into(),
                args: args.into_iter().map(String::from).collect(),
            })
        );
    }
    assert_eq!(
        plan_locked_package(source, lock, "x86_64-linux", "disabled"),
        Err(Error::Throw("disabled package".into()))
    );
}
