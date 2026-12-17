use super::{LargeSource, Nix2_36, PIN, Value, fixture};

const PRELUDE: &str = r#"
  let p = toString ./.;
      ctx = { ${p}.path = true; };
      c = builtins.appendContext "x" ctx;
      has = builtins.hasContext;
      get = builtins.getContext;
  in "#;

#[test]
fn verified_context_round_trips_independently_of_text() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = format!(
        r#"{PRELUDE}
      !has p && has c && c == "x" && builtins.isString c && builtins.typeOf c == "string"
      && builtins.stringLength c == 1 && builtins.lessThan c "y"
      && get c == ctx && __getContext (__appendContext c ctx) == ctx
      && __hasContext c && get (builtins.unsafeDiscardStringContext c) == {{}}
      && get (builtins.appendContext "" {{ ${{p}}.path = false; }}) == {{}}
      && __unsafeDiscardStringContext c == "x"
    "#
    );
    assert_eq!(
        Nix2_36.evaluate_archive(&expr, &source),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        Nix2_36.evaluate_archive(&format!("{PRELUDE} c"), &source),
        Ok(Value::String("x".into()))
    );
    for name in ["appendContext", "getContext", "hasContext"] {
        assert!(Nix2_36.evaluate(&format!("builtins.{name}")).is_err());
    }
}

#[test]
fn contexts_survive_coercion_and_follow_used_strings() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for term in [
        r#""${c}""#,
        r#""${{outPath=c;}}""#,
        r#""prefix" + c + c"#,
        "toString [c c]",
        "toString { __toString = _: c; }",
        "builtins.substring 100 0 c",
        "baseNameOf c",
        "dirOf c",
        "builtins.concatStringsSep c []",
        r#"builtins.concatStringsSep "" [c]"#,
        r#"builtins.replaceStrings ["x"] [""] c"#,
        r#"builtins.replaceStrings ["x"] [c] "x""#,
        r#"builtins.head (builtins.split "-" c)"#,
    ] {
        let expr = format!("{PRELUDE} get ({term}) == ctx");
        assert_eq!(
            Nix2_36.evaluate_archive(&expr, &source),
            Ok(Value::Bool(true)),
            "{term}"
        );
    }
    for term in [
        r#"builtins.replaceStrings [c] ["y"] "x""#,
        r#"builtins.replaceStrings ["x"] [c] "unused""#,
        r#"builtins.head (builtins.split "-" (c + "-"))"#,
        "builtins.unsafeDiscardStringContext {outPath=c;}",
    ] {
        let expr = format!("{PRELUDE} has ({term})");
        assert_eq!(
            Nix2_36.evaluate_archive(&expr, &source),
            Ok(Value::Bool(false)),
            "{term}"
        );
    }
}

#[test]
fn context_never_authenticates_a_path_or_derivation() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for term in [
        r#"__appendContext "" { "/nix/store/00000000000000000000000000000000-other".path = true; }"#,
        r#"__appendContext "" { "${p}/lib".path = false; }"#,
        r#"__appendContext "" { ${p}.outputs = ["out"]; }"#,
        r#"__appendContext "" { ${p}.allOutputs = true; }"#,
        r#"__appendContext "" { ${p}.path = 1; }"#,
        "get {outPath=c;}",
        "has {__toString = _: c;}",
        "import (__appendContext p ctx)",
        "builtins.readFile (__appendContext p ctx)",
        "./. + (__appendContext \"/lib\" ctx)",
    ] {
        assert!(
            Nix2_36
                .evaluate_archive(&format!("{PRELUDE} {term}"), &source)
                .is_err(),
            "{term}"
        );
    }
}
