use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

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
        r#"c + { outPath = "y"; }"#,
        r#""prefix" + { __toString = _: c; }"#,
        "toString [c c]",
        "toString { __toString = _: c; }",
        "builtins.substring 100 0 c",
        "baseNameOf c",
        "dirOf c",
        r#"builtins.toPath ("/" + c + "//./sub/..")"#,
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

#[test]
fn messages_and_match_subjects_use_the_text_of_contextual_strings() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |term| Nix2_36.evaluate_archive(&format!("{PRELUDE} {term}"), &source);
    assert_eq!(run("throw c"), Err(Error::Throw("x".into())));
    assert_eq!(run("builtins.warn c 42"), Ok(Value::Int(42)));
    assert_eq!(run("has (builtins.warn c c)"), Ok(Value::Bool(true)));
    assert_eq!(run(r#"builtins.match "y" c"#), Ok(Value::Null));
    assert_eq!(
        run(r#"let part = builtins.head (builtins.match "(x)" c); in part == "x" && !has part"#),
        Ok(Value::Bool(true))
    );
}

#[test]
fn match_patterns_and_version_inputs_require_context_free_strings() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for term in [
        r#"builtins.match c "x""#,
        r#"builtins.compareVersions c "x""#,
        r#"builtins.compareVersions "x" c"#,
        "builtins.splitVersion c",
        "builtins.parseDrvName c",
    ] {
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&format!("{PRELUDE} {term}"), &source),
                Err(Error::Type(_))
            ),
            "{term}"
        );
    }
}

#[test]
fn text_objects_capture_only_plain_source_references() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |term| Nix2_36.evaluate_archive(term, &source);
    assert_eq!(
        run(r#"
        let a = builtins.toFile "tiny" "hi";
            b = builtins.toFile "other" "ref ${a}";
        in a == "/nix/store/94cwwa4ldzsi3vbar18zhyqmyja11rvx-tiny"
           && b == "/nix/store/8vap4svcklyrnpq7811h5pa80bqql2g7-other"
           && (builtins.getContext b).${builtins.unsafeDiscardStringContext b}.path
    "#),
        Ok(Value::Bool(true))
    );
    for term in [
        r#"builtins.toFile "../outside" "test""#,
        r#"builtins.readFile (builtins.toFile "tiny" "hi")"#,
        r#"let d=derivation {name="tiny";system="test";builder="/dummy";}; in builtins.toFile "text" d.outPath"#,
    ] {
        assert!(run(term).is_err(), "{term}");
    }
}

#[test]
fn json_carries_nested_path_and_derivation_dependencies() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |expr| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        run(r#"
            let p = "${./lib}";
                version = "${./lib/version}";
                hook = { __toString = _: "${./lib/n}"; };
                encoded = builtins.toJSON [ ./lib { file = version; inherit hook; } ];
            in builtins.getContext encoded == builtins.getContext "${p}${version}${hook}"
               && builtins.fromJSON (builtins.unsafeDiscardStringContext encoded)
                 == [ p { file = version; hook = "${hook}"; } ]
        "#),
        Ok(Value::Bool(true))
    );
    // Stock Nix 2.36.0. Dropping the context of payload changes both
    // parent paths even if the serialized JSON is byte-for-byte identical.
    let expr = r#"
        let drv = name: { inherit name; system = "x86_64-linux"; builder = "/no-builder"; };
            d = derivation (drv "json-src");
            payload = builtins.toJSON { z = [ d ]; a = { __toString = _: d; }; };
            parent = derivation ((drv "json-parent") // { inherit payload; });
        in [
            (builtins.getContext payload == builtins.getContext d.outPath)
            parent.drvPath parent.outPath
        ]
    "#;
    assert_eq!(
        run(expr),
        Ok(Value::List(vec![
            Value::Bool(true),
            Value::String("/nix/store/yrmis2icz01nkl6qpz9ndlvah4zlcaak-json-parent.drv".into()),
            Value::String("/nix/store/gcf0000004c7isrnyiqj3hs6gcxgszmd-json-parent".into()),
        ]))
    );
}

#[test]
fn json_hooks_preserve_lexical_paths_but_keep_explicit_copy_contexts() {
    // Nix 2.36 copies paths for JSON values, but a __toString hook
    // coerces paths returned directly or through another set as text.
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let json = builtins.toJSON;
            hook = op: json { __toString = op; };
            path = ./lib;
            text = json (toString path);
            copied = json path;
        in hook (_: path) == text
           && hook (_: { outPath = path; }) == text
           && !(builtins.hasContext (hook (_: path)))
           && json { outPath = path; } == copied
           && copied != text
           && hook (_: "${path}") == copied
           && builtins.getContext (hook (_: "${path}")) == builtins.getContext copied
           && builtins.hasContext copied
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn xml_retains_nested_string_dependencies_and_displays_paths_without_copying() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = format!(
        r#"{PRELUDE}
        let xml = builtins.toXML {{ items = [ "plain" c c ]; }};
            path = builtins.toXML ./missing;
        in get xml == ctx && !has path
           && path == "<?xml version='1.0' encoding='utf-8'?>\n<expr>\n  <path value=\"" + p + "/missing\" />\n</expr>\n"
    "#
    );
    assert_eq!(
        Nix2_36.evaluate_archive(&expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn to_path_preserves_derivation_context_and_drops_archive_origin() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |expr| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        run(r#"
            let d = derivation {
                  name = "to-path-ctx";
                  system = "x86_64-linux";
                  builder = "/no-builder";
                };
                p1 = builtins.toPath d.outPath;
                p2 = builtins.toPath (d.outPath + "/./sub/..");
                p3 = __toPath d;
            in p1 == d.outPath
               && p2 == d.outPath
               && p3 == d.outPath
               && builtins.typeOf p1 == "string"
               && builtins.getContext p1 == builtins.getContext d.outPath
               && builtins.getContext p2 == builtins.getContext d.outPath
               && builtins.getContext p3 == builtins.getContext d.outPath
               && builtins.toPath ./. == toString ./.
               && !(builtins.hasContext (builtins.toPath ./.))
        "#),
        Ok(Value::Bool(true))
    );
    // Dropping origin ensures toPath never grants archive read authority.
    assert_eq!(
        run("builtins.readFile ./lib/version"),
        Ok(Value::String("test".into()))
    );
    assert!(run("builtins.readFile (builtins.toPath ./lib/version)").is_err());
    assert!(run("import (builtins.toPath ./lib)").is_err());
}
