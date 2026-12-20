use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

#[test]
fn interpolation_uses_the_hook_before_out_path_only_in_archives() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let version = {
            major = "3";
            tiny = "5";
            __toString = v: "${v.major}.${v.tiny}";
            outPath = throw "unused";
        }; in "pkg-${version}"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::String("pkg-3.5".into()))
    );
    assert!(matches!(Nix2_36.evaluate(expr), Err(Error::Unsupported(_))));
    let nested =
        r#"let x = { outPath = { __toString = _: { outPath = "ok"; }; }; }; in "${x}${x}""#;
    assert_eq!(
        Nix2_36.evaluate_archive(nested, &source),
        Ok(Value::String("okok".into()))
    );
    let fail = r#""${{ __toString = _: throw "hook"; outPath = "fallback"; }}""#;
    assert_eq!(
        Nix2_36.evaluate_archive(fail, &source),
        Err(Error::Throw("hook".into()))
    );
}

#[test]
fn interpolation_keeps_strict_types_path_boundaries_and_depth_limits() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |expr| Nix2_36.evaluate_archive(expr, &source);
    for expr in [
        r#""${{ __toString = _: 42; }}""#,
        r#""${{ outPath = [ "hi" ]; }}""#,
        r#""${{ outPath = false; }}""#,
        r#""${{ __toString = null; outPath = "fallback"; }}""#,
        r#""${{}}""#,
    ] {
        assert!(matches!(run(expr), Err(Error::Type(_))), "{expr}");
    }
    assert_eq!(
        run(r#""${derivation { outPath = "fake"; }}""#),
        Err(Error::Unsupported("incomplete derivation"))
    );
    assert_eq!(
        run(r#""${{ outPath = ./lib; }}""#),
        Ok(Value::String(
            "/nix/store/zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib".into()
        ))
    );
    assert_eq!(
        run(r#""${{ __toString = self: self; }}""#),
        Err(Error::Recursion)
    );
    assert_eq!(
        run(r#""${{ __toString = self: "${self}"; }}""#),
        Err(Error::Limit)
    );
}

#[test]
fn archive_string_coercion_uses_the_left_operand_to_choose_path_copying() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let path = ./lib; lexical = toString path;
          copied = "/nix/store/zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib";
          wrapped = { outPath = path; };
      in ({ outPath="a"; } + path) == "a" + lexical
        && (wrapped + wrapped) == lexical + lexical
        && !(builtins.hasContext (wrapped + path))
        && ("" + wrapped) == copied
        && builtins.substring 0 99 path == copied
        && builtins.concatStringsSep " " [path] == copied
        && builtins.hasContext (builtins.concatStringsSep " " [path])
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        Nix2_36.evaluate_archive("abort ./lib", &source),
        Err(Error::Abort(
            "/nix/store/zpf4ci4ycd95qlkzacgc5dhq5yv8p24x-lib".into()
        ))
    );
}
