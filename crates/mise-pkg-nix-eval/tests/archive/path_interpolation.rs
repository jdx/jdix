use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

#[test]
fn interpolated_absolute_paths_require_a_verified_base() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    // These fallback selections also return 42 with Nix 2.36. Without a
    // source path base, each is the inert absolute path it spells.
    for (path, literal) in [
        (r#"/x${"y"}"#, "/xy"),
        (r#"/${"y"}"#, "/y"),
        (r#"/${"x"}${"y"}a"#, "/xya"),
        (r#"/${let x = { y = "z"; }; in x.y}/tail"#, "/z/tail"),
        (r#"/${"one"}/sub/${"two"}"#, "/one/sub/two"),
    ] {
        let fallback = format!("{{ x = 42; }}.x or {path}");
        assert_eq!(eval(&fallback), Ok(Value::Int(42)), "{path}");
        assert!(Nix2_36.evaluate(&fallback).is_err(), "{path}");
        assert_eq!(
            eval(&format!("toString {path}")),
            Ok(Value::String(literal.into())),
            "{path}"
        );
        assert_eq!(eval(path), eval(literal), "{path}");
    }
    // Pure evaluation reads no absolute path outside the store.
    for (expr, literal) in [
        (r#"import /${"lib"}/n"#, "import /lib/n"),
        (
            r#"builtins.readFile /lib/${"version"}"#,
            "builtins.readFile /lib/version",
        ),
    ] {
        assert!(eval(expr).is_err(), "{expr}");
        assert_eq!(eval(expr), eval(literal), "{expr}");
    }
    // The text matches Nix, but a string never names an archive to read.
    assert_eq!(
        eval(r#"builtins.toString /${toString ./lib}/n"#),
        Ok(Value::String(format!(
            "{}/lib/n",
            source.source_path().unwrap()
        )))
    );
    assert!(eval(r#"import /${toString ./lib}/n"#).is_err());
    for expr in [
        r#"import /${./lib}/../../lib/n"#,
        r#"import /${./lib}/${./lib}"#,
        r#"import /${./lib}/${"${./lib}"}"#,
        r#"import /${./lib}n"#,
        r#"import /ignored${./lib}/n"#,
    ] {
        assert_eq!(eval(expr), Err(Error::InvalidSourcePath), "{expr}");
    }
    assert_eq!(
        eval(r#"{ok=42;}.ok or /${throw "unused"}/n"#),
        Ok(Value::Int(42))
    );
    assert_eq!(
        eval(r#"let p = { path = ./lib; }; name = "n"; in import /${p.path}/${name}"#),
        Ok(Value::Int(42))
    );
    // Nix 2.36 resolves `..` lexically within the tree.
    for expr in [
        r#"import /${./lib}/../lib/n"#,
        r#"import /${./lib}/${"../lib/n"}"#,
    ] {
        assert_eq!(eval(expr), Ok(Value::Int(42)), "{expr}");
    }
    assert_eq!(
        eval(r#"builtins.readFile /${./.}/lib/${"ver"}sion"#),
        Ok(Value::String("test".into()))
    );
    assert_eq!(
        eval(r#"toString /${./lib}"#),
        Ok(Value::String(format!(
            "{}/lib",
            source.source_path().unwrap()
        )))
    );
    // The forged spelling is the inert path of the literal store path.
    let store = source.source_path().unwrap();
    let forged = format!(r#"import /${{"{store}"}}/lib/n"#);
    assert!(eval(&forged).is_err());
    assert_eq!(eval(&forged), eval(&format!("import {store}/lib/n")));
}

#[test]
fn unused_paths_still_check_syntax_scope_and_length() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    for bad in ["/${1 + }", "/${}", "/${1", "/x${1}/${}"] {
        assert!(
            matches!(
                eval(&format!("if true then 42 else {bad}")),
                Err(Error::Syntax { .. })
            ),
            "{bad}"
        );
    }
    assert_eq!(
        eval("if true then 42 else /${missing}"),
        Err(Error::Undefined("missing".into()))
    );
    let piece = "x".repeat(256);
    let long = format!("if true then 42 else /{piece}${{1}}{piece}");
    assert_eq!(eval(&long), Err(Error::InvalidSourcePath));
    let expanded = format!(r#"toString /${{./lib}}/${{"{}"}}"#, "n".repeat(512));
    assert_eq!(eval(&expanded), Err(Error::InvalidSourcePath));
}

#[test]
fn relative_interpolation_stays_below_its_defining_directory() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(eval(r#"import ./${"lib"}/n"#), Ok(Value::Int(42)));
    assert_eq!(
        eval(r#"builtins.readFile ./lib/${""}ver${"sion"}"#),
        Ok(Value::String("test".into()))
    );
    assert_eq!(
        eval(r#"builtins.readFile ./lib/v${"ers"}ion"#),
        Ok(Value::String("test".into()))
    );
    assert_eq!(eval(r#"import ./lib/${"../lib"}/n"#), Ok(Value::Int(42)));
    for expr in [
        r#"import ./lib/${"../.."}/lib/n"#,
        r#"import ./${"/etc"}/passwd"#,
        r#"import ./${"escape"}"#,
        r#"import ./lib/${./lib}"#,
        r#"import ./lib/${"n"}/"#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    assert!(matches!(
        eval("if true then 1 else ./lib/${1 + }"),
        Err(Error::Syntax { .. })
    ));
}

#[test]
fn filename_addition_preserves_the_verified_tree_and_path_type() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);

    // The same expressions against a synthetic directory in Nix 2.36.
    assert_eq!(
        eval(r#"builtins.readFile (./lib/v + "ers" + "ion")"#),
        Ok(Value::String("test".into()))
    );
    assert_eq!(eval(r#"import (./li + "b/n")"#), Ok(Value::Int(42)));
    assert_eq!(
        eval(r#"(./lib/v + "ersion") == ./lib/version"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(eval(r#"(./lib + "") == ./lib"#), Ok(Value::Bool(true)));
    assert_eq!(
        eval(r#"builtins.typeOf (./lib/v + "ersion")"#),
        Ok(Value::String("path".into()))
    );

    for expr in [
        r#"toString (./. + "extra")"#,
        r#"toString (./li + "b/../lib/n")"#,
        r#"toString (./li + "b//n")"#,
        r#"builtins.readFile (./esc + "ape")"#,
    ] {
        assert_eq!(eval(expr), Err(Error::InvalidSourcePath), "{expr}");
    }
    // As in Nix 2.36, extending a name past 255 bytes gives a path that no
    // file can have: it stays lexical, and reading it fails.
    let suffix = "x".repeat(255);
    assert_eq!(
        eval(&format!(
            r#"builtins.isPath (./v + "{suffix}")
            && toString (./v + "{suffix}") == toString ./. + "/v{suffix}""#
        )),
        Ok(Value::Bool(true))
    );
    assert!(eval(&format!(r#"builtins.readFile (./v + "{suffix}")"#)).is_err());
}
