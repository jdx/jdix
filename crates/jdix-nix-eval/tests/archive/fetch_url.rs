use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};

const PRELUDE: &str = r#"
  let fetch = import <nix/fetchurl.nix>;
      url = "https://example.invalid/test.tar";
      h = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
  in "#;

#[test]
fn fetch_url_returns_lazy_derivation_metadata() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |term| Nix2_36.evaluate_archive(&format!("{PRELUDE} {term}"), &source);
    let check = r#"
      let d = fetch { inherit url; hash = h; sha256 = ""; system = throw "unused"; };
      in d.type == "derivation" && d.outputName == "out" && d.drvAttrs == {
        builder = "builtin:fetchurl"; name = "test.tar"; system = "builtin";
        outputHash = h; outputHashAlgo = ""; outputHashMode = "flat";
        preferLocalBuild = true; executable = false; unpack = false;
        impureEnvVars = ["http_proxy" "https_proxy" "ftp_proxy" "all_proxy" "no_proxy"];
        inherit url; urls = [ url ];
      }
    "#;
    assert_eq!(run(check), Ok(Value::Bool(true)));
    for term in [
        r#"(fetch { url=throw "unused"; name="ok"; hash=throw "unused"; }).name == "ok""#,
        r#"(fetch { inherit url; hash=""; sha256=h; }).outputHashAlgo == "sha256""#,
        r#"(fetch { inherit url; executable=true; hash=h; }).outputHashMode == "recursive""#,
        r#"(fetch { inherit url; unpack=true; executable=throw "unused"; }).outputHashMode == "recursive""#,
        r#"(fetch { inherit url; hash=throw "unused"; outputHash=h; }).outputHash == h"#,
        r#"(fetch { inherit url; sha256=throw "unused"; }).outputHashAlgo == "sha256""#,
        r#"(fetch { inherit url; sha1="a"; sha512="b"; md5="c"; }).outputHash == "b""#,
        r#"(builtins.functionArgs fetch).hash && !(builtins.functionArgs fetch).url"#,
    ] {
        assert_eq!(run(term), Ok(Value::Bool(true)), "{term}");
    }
    assert_eq!(
        run("(fetch { inherit url; hash=h; }).outPath"),
        Ok(Value::String(
            "/nix/store/cscdw58bfs15rm1yfpqmr4mcilwv6q6q-test.tar".into()
        ))
    );
    assert_eq!(
        run("(fetch { inherit url; hash=h; }).drvPath"),
        Ok(Value::String(
            "/nix/store/4anyvv0qdrl2d2sk7mai4lbyhgrgl6v7-test.tar.drv".into()
        ))
    );
    for term in [
        "(fetch { inherit url; impure=true; }).type",
        "(fetch { inherit url; unexpected=true; }).type",
        "(fetch {}).type",
    ] {
        assert!(run(term).is_err(), "{term}");
    }
    assert_eq!(
        run("let d = fetch {inherit url; hash=d.outputHash;}; in d.outputHash"),
        Err(Error::Recursion)
    );
}

#[test]
fn exact_import_never_enables_general_search_paths() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    let import = "builtins.isFunction (builtins.import <nix/fetchurl.nix>)";
    assert_eq!(run(import), Ok(Value::Bool(true)));
    assert!(Nix2_36.evaluate(import).is_err());
    // In Nix 2.36 the global search builtins outrank dynamic with
    // scopes. Even a throwing scope remains unevaluated.
    for scope in [
        r#"with { __findFile = _: _: throw "shadow"; };"#,
        r#"with { __nixPath = throw "shadow"; };"#,
        r#"with (throw "forced");"#,
    ] {
        let expr = format!("{scope} builtins.isFunction (import <nix/fetchurl.nix>)");
        assert_eq!(run(&expr), Ok(Value::Bool(true)), "{expr}");
    }
    assert_eq!(
        run("let import = _: 7; in import <nix/fetchurl.nix>"),
        Ok(Value::Int(7))
    );
    for expr in [
        "import <nixpkgs>",
        "import <nix/../nix/fetchurl.nix>",
        "import <nix/fetchurl.nix/extra>",
        "builtins.readFile <nix/fetchurl.nix>",
        "toString <nix/fetchurl.nix>",
        r#"import "<nix/fetchurl.nix>""#,
        // Text that a replaced __findFile returns grants no file access.
        r#"let __findFile = _: _: "/nix/fetchurl.nix"; in import <nix/fetchurl.nix>"#,
        "let __nixPath = []; in import <nix/fetchurl.nix>",
    ] {
        assert!(run(expr).is_err(), "{expr}");
    }
    // A lexical __findFile picks the file instead, for this name as well.
    for scope in ["let __findFile = _: _: ./lib; in", "(__findFile:"] {
        let end = if scope.starts_with('(') {
            ") (_: _: ./lib)"
        } else {
            ""
        };
        let expr = format!("{scope} import <nix/fetchurl.nix>{end}");
        let version = run(&format!("({expr}).version"));
        assert_eq!(version, Ok(Value::String("test".into())), "{expr}");
    }
    assert_eq!(
        run("let __findFile = _: name: name; in <nix/fetchurl.nix>"),
        Ok(Value::String("nix/fetchurl.nix".into()))
    );
}
