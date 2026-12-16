use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn strips_common_spaces_and_preserves_blank_lines() {
    let source = r#"''
      first

        second
      third
    ''"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::String("first\n\n  second\nthird\n".into()))
    );
}

#[test]
fn treats_tabs_as_content_when_stripping_spaces() {
    let source = "''\n  \tfirst\n    second\tend\n  ''";
    assert_eq!(
        evaluate(source),
        Ok(Value::String("\tfirst\n  second\tend\n".into()))
    );
}

#[test]
fn handles_quote_and_interpolation_escapes() {
    let source = r#"''say '''hello''' to ''${name}; ${"yes"}''"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::String("say ''hello'' to ${name}; yes".into()))
    );
}

#[test]
fn parses_multiline_expressions_and_nested_indented_strings() {
    let source = r#"let name = "world"; in ''
  hello ${let
    key = "message";
    parts.${key} = ''${name}!'';
  in parts.${key}}
  goodbye
''"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::String("hello world!\ngoodbye\n".into()))
    );
}

#[test]
fn rejects_unterminated_strings_and_invalid_interpolations() {
    for source in [
        "''unterminated",
        "''ends in escaped quotes'''",
        "''${}''",
        "''${\"x\"",
    ] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
}

#[test]
fn rejects_raw_nul_in_indented_text_even_when_unused() {
    for source in ["''a\0b''", "let unused = ''a\0b''; in 1", "''${\"a\"}\0b''"] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source:?}"
        );
    }
    assert_eq!(evaluate("''ab''"), Ok(Value::String("ab".into())));
}

#[test]
fn bounds_nested_indented_string_interpolation() {
    let source = format!("{}\"leaf\"{}", "''${".repeat(256), "}''".repeat(256));
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

// Expected values checked against the isolated Nix 2.36.0 evaluator.
#[test]
fn strips_decoded_lines_but_measures_only_source_indentation() {
    for (source, expected) in [
        ("''''", ""),
        ("''  \n    a\n      \n   b\n      ''", " a\n   \nb\n"),
        ("''  a  ''", "a  "),
        ("''\r\n  a\r\n  b\r\n  ''", "\r\n  a\r\n  b\r\n"),
        ("''    a''\\\nb\n    c''", "a\nb\nc"),
        ("''  a''\\\n   ''", "a\n "),
        (r#"''    a''\n''\ b''"#, "a\nb"),
        (r#"''\n''\t''\r''\λ''"#, "\\n\t\rλ"),
        (r#"''$${literal} ''$${"expr"}''"#, "$${literal} $expr"),
        ("''\n  ${\"\"}\n    b\n''", "\n  b\n"),
        ("''\n  ${\"a\\n   b\"}\n    c\n''", "a\n   b\n  c\n"),
    ] {
        assert_eq!(
            evaluate(source),
            Ok(Value::String(expected.into())),
            "{source:?}"
        );
    }
}

#[test]
fn mixed_quotes_resume_the_right_string_in_calls_and_lists() {
    let source = r#"let id = x: x; in [
        (id ''answer: ${/* } */ "42"}'')
        "prefix:${''outer ${"a${''inner''}"}!''}:end"
        ''#${# }
             "ok"}''
    ]"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::List(vec![
            Value::String("answer: 42".into()),
            Value::String("prefix:outer ainner!:end".into()),
            Value::String("#ok".into()),
        ]))
    );
}

#[test]
fn interpolation_keeps_existing_scope_type_and_resource_checks() {
    assert_eq!(
        evaluate("let unused = ''${unknown}''; in 1"),
        Err(Error::Undefined("unknown".into()))
    );
    assert!(matches!(evaluate("''${42}''"), Err(Error::Type(_))));
    assert_eq!(evaluate("let x = ''${x}''; in x"), Err(Error::Recursion));
    let too_long = format!("''{}''", " ".repeat(1024 * 1024));
    assert_eq!(evaluate(&too_long), Err(Error::Limit));
    let too_many_tokens = format!("''{}''", "${\"\"}".repeat(65_536));
    assert_eq!(evaluate(&too_many_tokens), Err(Error::Limit));
    let expand = format!(
        "let dup = x: ''${{x}}${{x}}''; in {} ''a'' {}",
        "dup (".repeat(24),
        ")".repeat(24)
    );
    assert_eq!(evaluate(&expand), Err(Error::Limit));
}

#[test]
fn locked_package_script_is_data_and_preserves_shell_substitutions() {
    let source = r#"{
        outputs = { self }: let name = "sample"; in {
            packages.x86_64-linux.default = builtins.derivation {
                inherit name;
                system = "x86_64-linux";
                builder = "/bin/sh";
                args = [ "-c" ''
                    echo "${name}"
                    echo "''${HOME}" > "$out"
                '' ];
            };
        };
    }"#;
    let plan = mise_pkg_nix_eval::plan_locked_package(
        source,
        include_str!("fixtures/locked/flake.lock"),
        "x86_64-linux",
        "default",
    )
    .unwrap();
    assert_eq!(
        plan.args,
        ["-c", "echo \"sample\"\necho \"${HOME}\" > \"$out\"\n"]
    );
}

// Nix 2.36.0 permits an indented expression inside a computed name, but
// rejects an indented string in the grammar position for a quoted name.
#[test]
fn attribute_names_require_the_computed_form() {
    for source in ["{ ''name'' = 1; }", "{ name = 1; }.''name''"] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
    assert_eq!(
        evaluate("{ ${''name''} = 42; }.${''name''}"),
        Ok(Value::Int(42))
    );
}
