use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package};

#[test]
fn decompose_lists_without_forcing_unselected_elements() {
    assert_eq!(
        evaluate(r#"builtins.head (builtins.tail [ (throw "first") 2 (throw "last") ])"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"builtins.length (builtins.tail [ (throw "first") (throw "last") ])"#),
        Ok(Value::Int(1))
    );
    assert_eq!(evaluate("builtins.tail [ 1 ]"), Ok(Value::List(vec![])));
    assert_eq!(
        evaluate("let xs = [ 1 xs ]; in builtins.head (builtins.head (builtins.tail xs))"),
        Ok(Value::Int(1))
    );
    let shared = "let xs = [ 0 (x: x) ]; in builtins.tail xs == builtins.tail xs";
    assert_eq!(evaluate(shared), Ok(Value::Bool(true)));
}

#[test]
fn require_a_nonempty_list_and_propagate_demanded_errors() {
    for op in ["head", "tail"] {
        for arg in ["[]", "false"] {
            assert!(matches!(
                evaluate(&format!("builtins.{op} {arg}")),
                Err(Error::Type(_))
            ));
        }
        assert_eq!(
            evaluate(&format!(r#"builtins.{op} (throw "list")"#)),
            Err(Error::Throw("list".into()))
        );
    }
    assert_eq!(
        evaluate(r#"builtins.head [ (throw "first") 2 ]"#),
        Err(Error::Throw("first".into()))
    );
    assert_eq!(
        evaluate(r#"builtins.tail [ 0 (throw "second") ]"#),
        Err(Error::Throw("second".into()))
    );
}

#[test]
fn repeated_tail_copies_share_the_work_budget() {
    let expression = r#"let xs = builtins.genList (i: i) 28000;
         in builtins.all (_: builtins.length (builtins.tail xs) == 27999)
            (builtins.genList (i: i) 32)"#;
    assert_eq!(
        evaluate(&expression.replace(") 32", ") 1")),
        Ok(Value::Bool(true))
    );
    assert_eq!(evaluate(expression), Err(Error::Limit));
}

#[test]
fn recursive_system_helper_matches_the_stock_derivations() {
    let source = include_str!("fixtures/list-systems/flake.nix");
    let lock = include_str!("fixtures/locked/flake.lock");
    for (system, arch) in [("x86_64-linux", "amd64"), ("aarch64-darwin", "arm64")] {
        for (name, profile) in [("default", "release"), ("debug", "debug")] {
            let plan = plan_locked_package(source, lock, system, name).unwrap();
            assert_eq!(plan.name, format!("search-{profile}"));
            assert_eq!(plan.system, system);
            assert_eq!(plan.builder, "/bin/echo");
            assert_eq!(plan.args, ["--arch", arch, "--profile", profile]);
        }
    }
}
