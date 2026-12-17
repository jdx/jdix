use super::{Error, SOURCE, plan};

fn evaluate_name(fields: &str, expr: &str) -> Result<String, Error> {
    let source = SOURCE
        .replace("in {", &format!("in {{ {fields}"))
        .replace("name = tool", &format!("name = {expr}"));
    plan(&source).map(|p| p.name)
}

#[test]
fn open_patterns_project_lazy_fields_and_preserve_the_alias() {
    let fields = r#"text = "tiny"; bad = throw "unused"; _type = "user";"#;
    let expr = r#"({ x ? y, y ? text, text, bad, ... }@all:
        x + "-" + (all.x or "raw") + "-" + all._type + "-" + all.outputs._type) self"#;
    assert_eq!(evaluate_name(fields, expr).unwrap(), "tiny-raw-flake-user");
    assert_eq!(
        evaluate_name(fields, r#"({bad,...}: bad) self"#),
        Err(Error::Throw("unused".into()))
    );
    assert_eq!(
        evaluate_name(fields, r#"({missing,...}: "ok") self"#),
        Err(Error::Missing("missing".into()))
    );
    assert_eq!(
        evaluate_name(fields, r#"({x ? y, y ? x,...}: x) self"#),
        Err(Error::Recursion)
    );
}

#[test]
fn patterns_cannot_assume_absence_or_enumerate_the_flake() {
    for expr in [
        r#"({rev ? "unknown", ...}: rev) self"#,
        r#"({outPath ? null, ...}: "ok") self"#,
        r#"({packages}: "ok") self"#,
        r#"({ ... }@all: toString (builtins.attrNames all)) self"#,
    ] {
        assert!(
            matches!(evaluate_name("", expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn equality_respects_the_left_derivation_tag_before_comparing_sizes() {
    let fields = r#"type = throw "forced";"#;
    let compare = |fields, comparison: &str| {
        evaluate_name(
            fields,
            &format!(r#"if {comparison} then "equal" else "different""#),
        )
    };
    assert_eq!(
        compare(fields, "self == {}"),
        Err(Error::Throw("forced".into()))
    );
    assert_eq!(compare(fields, "{} == self").unwrap(), "different");
    assert_eq!(
        compare("", r#"self == { type = throw "unused"; foo = 1; }"#).unwrap(),
        "different"
    );
    assert_eq!(
        compare("", r#"{ type = throw "forced"; } == self"#),
        Err(Error::Throw("forced".into()))
    );
    assert_eq!(compare("", "[ self ] == [ {} ]").unwrap(), "different");
    assert!(matches!(
        compare(
            r#"type = "derivation";"#,
            r#"self == { type = "derivation"; outPath = "x"; }"#
        ),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn structural_collisions_count_once_and_unknown_sizes_stay_unsupported() {
    let fields = r#"inputs = 1; _type = 2; outputs = 3;"#;
    assert_eq!(
        evaluate_name(
            fields,
            r#"if self != { a = 1; b = 2; c = 3; } then "ok" else "wrong""#
        )
        .unwrap(),
        "ok"
    );
    assert!(matches!(
        evaluate_name(
            fields,
            r#"if self == { a = 1; b = 2; c = 3; d = 4; } then "yes" else "no""#
        ),
        Err(Error::Unsupported(_))
    ));
}
