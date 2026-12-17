use mise_pkg_nix_eval::{CompatibilityTarget, Error, Value, evaluate};

const PURE: CompatibilityTarget = CompatibilityTarget::Nix2_36;

#[test]
fn pure_get_env_forces_a_string_but_never_reads_the_host() {
    for name in [
        "HOME",
        "IN_NIX_SHELL",
        "NIXPKGS_CONFIG",
        "PATH",
        "",
        "=",
        "λ",
    ] {
        let source = format!(r#"builtins.getEnv "{name}""#);
        assert_eq!(PURE.evaluate(&source), Ok(Value::String(String::new())));
    }
    for value in ["1", "false", "null", "[]", r#"{ __toString = _: "HOME"; }"#] {
        let source = format!("builtins.getEnv ({value})");
        assert!(matches!(PURE.evaluate(&source), Err(Error::Type(_))));
    }
    assert_eq!(
        PURE.evaluate(r#"builtins.getEnv (throw "stop")"#),
        Err(Error::Throw("stop".into()))
    );
}

#[test]
fn absent_host_properties_allow_defaults_and_outer_scopes() {
    for name in ["currentTime", "currentSystem"] {
        for expr in [
            format!("builtins ? {name}"),
            format!(r#"builtins.hasAttr "{name}" builtins"#),
        ] {
            assert_eq!(PURE.evaluate(&expr), Ok(Value::Bool(false)));
        }
        for expr in [
            format!("builtins.{name}"),
            format!(r#"builtins.getAttr "{name}" builtins"#),
        ] {
            assert_eq!(PURE.evaluate(&expr), Err(Error::Missing(name.into())));
        }
        assert_eq!(
            PURE.evaluate(&format!("builtins.{name} or 42")),
            Ok(Value::Int(42))
        );
        assert_eq!(
            PURE.evaluate(&format!("with {{ {name} = 1; }}; with builtins; {name}")),
            Ok(Value::Int(1))
        );
        assert_eq!(
            PURE.evaluate(&format!("with builtins; {name}")),
            Err(Error::Undefined(name.into()))
        );
    }
}

#[test]
fn pure_configuration_skips_the_unreachable_filesystem_probe() {
    let source = r#"
        let
          file = builtins.getEnv "NIXPKGS_CONFIG";
          configured = file != "" && builtins.pathExists file;
          pure = !builtins ? currentSystem;
        in assert pure && !configured; builtins.getEnv "IN_NIX_SHELL" == ""
    "#;
    assert_eq!(PURE.evaluate(source), Ok(Value::Bool(true)));
    for source in [
        "builtins ? currentSystem",
        "builtins.currentTime or 0",
        "builtins ? getEnv",
        r#"builtins.getEnv "HOME""#,
    ] {
        assert!(matches!(
            evaluate(source),
            Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
        ));
    }
    for source in [
        "builtins ? pathExists",
        "builtins.readFile or null",
        "with { unknown = true; }; with builtins; unknown",
    ] {
        assert!(matches!(
            PURE.evaluate(source),
            Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
        ));
    }
}

#[test]
fn source_fetchers_are_lazy_functions_without_network_access() {
    // Checked against Nix 2.36 with flakes and pure evaluation enabled.
    for name in ["fetchGit", "fetchTarball", "fetchTree", "fetchMercurial"] {
        let lazy = format!(
            r#"let unused = {name} null; in builtins.isFunction {name} && builtins.isFunction builtins.{name}"#
        );
        assert_eq!(PURE.evaluate(&lazy), Ok(Value::Bool(true)));
        for function in [name.to_string(), format!("builtins.{name}")] {
            assert_eq!(
                PURE.evaluate(&format!("{function} null")),
                Err(Error::UnsupportedBuiltin(name.to_string()))
            );
        }
        let shadow = format!("let {name} = x: x; in {name} true");
        assert_eq!(PURE.evaluate(&shadow), Ok(Value::Bool(true)));
    }
    assert_eq!(
        PURE.evaluate("builtins.isFunction builtins.fetchurl"),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        PURE.evaluate("if false then fetchurl null else true"),
        Err(Error::Undefined("fetchurl".into()))
    );
}

#[test]
fn current_position_is_null_for_expressions_without_a_source_file() {
    for expr in [
        "__curPos",
        "let __curPos = 42; in __curPos",
        "with { __curPos = 0; }; __curPos",
        "(__curPos: __curPos) 1",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Null), "{expr}");
    }
    assert_eq!(evaluate("{ __curPos = 1; }.__curPos"), Ok(Value::Int(1)));
}
