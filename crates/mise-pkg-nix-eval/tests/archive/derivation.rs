use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

#[test]
fn default_output_is_available_without_forcing_the_recipe() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let d = derivation {
        name = "tiny";
        system = "x86_64-linux";
        builder = throw "no build";
        extra = throw "unused";
      };
      in d.type == "derivation" && d.name == "tiny"
        && d.system == "x86_64-linux" && d.outputName == "out"
        && !(d ? outputs) && !(d.drvAttrs ? outputs)
        && d.out.name == "tiny" && d ? extra
        && (map (x: x.outputName) d.all) == [ "out" ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    assert!(Nix2_36.evaluate(expr).is_err());
    assert!(mise_pkg_nix_eval::evaluate(expr).is_err());
}

#[test]
fn named_outputs_preserve_arguments_and_override_collisions() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let d = builtins.derivation {
        outputs = [ "dev" "out" ];
        type = "original";
        outputName = "fake";
        all = throw "ignored";
        drvAttrs = throw "ignored";
        out = "overridden";
      };
      in d.outputName == "dev" && d.type == "derivation"
        && d.out.dev.outputName == "dev" && d.dev.out.outputName == "out"
        && d.drvAttrs.type == "original" && d.drvAttrs.out == "overridden"
        && (map (x: x.outputName) d.all) == d.outputs
        && (d // { name = "updated"; }).name == "updated"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn computed_paths_never_fall_back_to_user_strings() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for body in ["d.drvPath", "d.out.outPath or \"missing\"", "toString d"] {
        let expr =
            format!(r#"let d = derivation {{ drvPath = "fake"; outPath = "fake"; }}; in {body}"#);
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&expr, &source),
                Err(Error::Unsupported(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn direct_derivation_equality_needs_output_paths_even_for_the_same_binding() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |body: &str| {
        let expr = format!(
            r#"let d = derivation {{ name = "tiny"; system = "x86_64-linux"; builder = throw "forced"; }}; in {body}"#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    // Stock Nix 2.36 forces the builder expression in these comparisons.
    // Returning true by identity would conceal errors during path calculation.
    for body in ["d == d", "d.out == d"] {
        assert_eq!(
            eval(body),
            Err(Error::Unsupported("computed derivation path"))
        );
    }
    for body in ["[ d ] == [ d ]", "builtins.elem d [ d ]"] {
        assert_eq!(eval(body), Ok(Value::Bool(true)));
    }
}

#[test]
fn constructing_metadata_demands_all_output_names_and_limits_expansion() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |outputs: &str| {
        Nix2_36.evaluate_archive(
            &format!("(derivation {{ outputs = {outputs}; }}).name or \"unused\""),
            &source,
        )
    };
    for outputs in ["[]", "[1]", "null"] {
        assert!(matches!(eval(outputs), Err(Error::Type(_))));
    }
    assert_eq!(
        eval(r#"[ "out" (throw "later") ]"#),
        Err(Error::Throw("later".into()))
    );
    let expr = r#"
      let d = derivation { outputs = builtins.genList toString 1024; };
      in map (x: x.outputName) d.all
    "#;
    assert_eq!(Nix2_36.evaluate_archive(expr, &source), Err(Error::Limit));
}

#[test]
fn output_placeholders_are_plain_strings_only_in_archive_evaluation() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    // Synthetic vectors from Nix 2.36.0. This builtin accepts arbitrary
    // string arguments even if they would be invalid as store object names.
    for (name, token) in [
        (
            "out",
            "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9",
        ),
        (
            "dev",
            "/02qcpld1y6xhs5gz9bchpxaw0xdhmsp5dv88lh25r2ss44kh8dxz",
        ),
        ("", "/171rf4jhx57xqz3p7swniwkig249cif71pa08p80mgaf0mqz5bmr"),
        (
            "x/y",
            "/16imh4b5g2g1w16y1n282f9q1g8j1p0f2m8z78ank7nx1n1khd9k",
        ),
        ("λ", "/1s5jcwp1gwvypgiwmjd617vnbwbcflpp61yw3rjc7nwc5dkryyr6"),
    ] {
        for function in ["placeholder", "builtins.placeholder"] {
            let expr = format!(r#"{function} "{name}""#);
            assert_eq!(eval(&expr), Ok(Value::String(token.into())));
            assert!(Nix2_36.evaluate(&expr).is_err());
        }
    }
    for expr in [
        r#"placeholder 1"#,
        r#"placeholder { outPath = "dev"; }"#,
        r#"placeholder ./lib"#,
    ] {
        assert!(matches!(eval(expr), Err(Error::Type(_))));
    }
    assert!(eval(r#"builtins.readFile (placeholder "out")"#).is_err());
    assert_eq!(
        eval(r#"placeholder (throw "forced")"#),
        Err(Error::Throw("forced".into()))
    );
}

#[test]
fn discard_context_only_coerces_supported_archive_values() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let discard = builtins.unsafeDiscardStringContext;
      in discard "abc" == "abc"
        && discard { outPath = "abc"; } == "abc"
        && __unsafeDiscardStringContext { __toString = _: "custom"; } == "custom"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    assert!(Nix2_36.evaluate(expr).is_err());
    for value in ["1", "true", "null", "[]", "./.", "(derivation {})"] {
        let e = format!("builtins.unsafeDiscardStringContext {value}");
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&e, &source),
                Err(Error::Type(_) | Error::Unsupported(_))
            ),
            "{value}"
        );
    }
}

#[test]
fn archive_warnings_demand_the_message_only_on_full_application() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        eval(r#"builtins.isFunction (builtins.warn (throw "later"))"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        eval(r#"__warn "warning" { name = 42; }.name"#),
        Ok(Value::Int(42))
    );
    assert_eq!(
        eval(r#"builtins.warn (throw "first") (throw "body")"#),
        Err(Error::Throw("first".into()))
    );
    assert_eq!(
        eval(r#"builtins.warn "msg" (throw "body")"#),
        Err(Error::Throw("body".into()))
    );
    assert!(matches!(
        eval(r#"builtins.warn { outPath = "text"; } 42"#),
        Err(Error::Type(_))
    ));
    assert!(Nix2_36.evaluate(r#"builtins.warn "message" 42"#).is_err());
}
