use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn canonicalizes_absolute_paths_and_returns_a_string() {
    for (expr, expected) in [
        (r#"builtins.toPath "/a//b/./c/../d/""#, "/a/b/d"),
        (r#"builtins.toPath "/""#, "/"),
        (r#"builtins.toPath "/..""#, "/"),
        (r#"builtins.toPath "/a/b/../../..""#, "/"),
        (r#"builtins.toPath "///./.""#, "/"),
        (r#"__toPath "/a//b/./c/../d/""#, "/a/b/d"),
    ] {
        assert_eq!(evaluate(expr), Ok(Value::String(expected.into())), "{expr}");
    }
    assert_eq!(
        evaluate(r#"builtins.typeOf (builtins.toPath "/a")"#),
        Ok(Value::String("string".into()))
    );
    assert_eq!(
        evaluate(
            r#"builtins.isString (builtins.toPath "/a") && !(builtins.isPath (builtins.toPath "/a"))"#
        ),
        Ok(Value::Bool(true))
    );
}

#[test]
fn rejects_relative_empty_and_non_coercible_values() {
    for expr in [
        r#""""#,
        r#""foo/bar""#,
        r#""./foo""#,
        r#""../foo""#,
        "1",
        "true",
        "false",
        "null",
        "[]",
        "(x: x)",
        "{}",
        r#"(builtins.fromJSON "1.5")"#,
    ] {
        assert!(
            matches!(
                evaluate(&format!("builtins.toPath {expr}")),
                Err(Error::Type(_))
            ),
            "{expr}"
        );
    }
}

#[test]
fn coerces_sets_with_to_string_or_out_path() {
    assert_eq!(
        evaluate(
            r#"builtins.toPath {
                dir = "/a/b";
                __toString = self: "${self.dir}/./c/../d/";
                outPath = throw "ignored";
            }"#
        ),
        Ok(Value::String("/a/b/d".into()))
    );
    assert_eq!(
        evaluate(
            r#"builtins.toPath {
                outPath = { outPath = "/x//y/.."; };
                unused = throw "unused";
            }"#
        ),
        Ok(Value::String("/x".into()))
    );
    assert_eq!(
        evaluate(r#"__toPath { outPath = "/one/./two/"; }"#),
        Ok(Value::String("/one/two".into()))
    );
    assert!(matches!(
        evaluate(r#"builtins.toPath { outPath = "relative/path"; }"#),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate(r#"builtins.toPath { __toString = _: 1; }"#),
        Err(Error::Type(_))
    ));
}
