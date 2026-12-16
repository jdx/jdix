use mise_pkg_nix_eval::{Error, plan_locked_package};

fn args(expression: &str) -> Result<Vec<String>, Error> {
    let source = format!(
        r#"{{
          outputs = {{ self }}: {{
            packages.x86_64-linux.default = builtins.derivation {{
              name = "sample";
              system = "x86_64-linux";
              builder = "/never/run";
              args = {expression};
            }};
          }};
        }}"#
    );
    plan_locked_package(
        &source,
        include_str!("fixtures/locked/flake.lock"),
        "x86_64-linux",
        "default",
    )
    .map(|plan| plan.args)
}

// Expected argv observed with isolated Nix 2.36.0 derivation show.
#[test]
fn each_outer_item_is_one_argument_even_when_empty() {
    assert_eq!(
        args(r#"[ 0 (-7) 9223372036854775807 true false null "" "  " [] [ true 42 false null ] ]"#)
            .unwrap(),
        [
            "0",
            "-7",
            "9223372036854775807",
            "1",
            "",
            "",
            "",
            "  ",
            "",
            "1 42  "
        ]
    );
    assert_eq!(
        args(r#"let x = 1 + 2; in [ x (if true then false else null) ] ++ [ [ [ x ] 4 ] ]"#)
            .unwrap(),
        ["3", "", "3 4"]
    );
}

#[test]
fn only_empty_sublists_suppress_their_following_separator() {
    assert_eq!(
        args(
            r#"[ [ [] "x" ] [ "x" [] ] [ "x" [] "y" ] [ [ [] ] "x" ] [ "" "" ] [ null null 2 ] ]"#
        )
        .unwrap(),
        ["x", "x ", "x y", " x", " ", "  2"]
    );
    assert_eq!(
        args(r#"[ [ "a" [ 1 [ true null ] 2 ] "b" ] [ "a" [] [ false ] "b" ] ]"#).unwrap(),
        ["a 1 1  2 b", "a  b"]
    );
}

#[test]
fn rejects_non_lists_sets_functions_and_embedded_nul() {
    for expression in [
        "true",
        "1",
        "null",
        r#""x""#,
        "[ {} ]",
        "[ [ { outPath = \"x\"; } ] ]",
        "[ (x: x) ]",
        "[ { __toString = self: \"x\"; } ]",
    ] {
        assert!(
            matches!(args(expression), Err(Error::Type(_))),
            "{expression}"
        );
    }
    assert!(matches!(
        args("[ [ \"bad\0arg\" ] ]"),
        Err(Error::InvalidPackage(_))
    ));
}

#[test]
fn coercion_respects_materialization_limits() {
    let shared = format!(
        "let dup = x: [ x x ]; in {} [ 1 ] {}",
        "dup (".repeat(20),
        ")".repeat(20)
    );
    assert_eq!(args(&shared), Err(Error::Limit));
    let deep = format!("{} true {}", "[".repeat(70), "]".repeat(70));
    assert_eq!(args(&deep), Err(Error::Limit));
}
