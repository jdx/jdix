use super::{Error, LargeSource, Nix2_36, Value, entry, file, tokens};

// Nix 2.36 fetchTree with this pin reports the path below and import of
// that input with { n = 1; } returns 43.
const PIN: &str = "sha256-m3uraDInHBGbiUvTHdFRMjGPOstlOsDDgosLHVbP/gQ=";
const ROOT: &str = "/nix/store/lhz5d3z8xsgn2axn2ii7vs3jjwr2l6g3-source";

fn fixture() -> Vec<u8> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "default.nix", b"{ n ? 0 }: n + import ./sub");
    entry(&mut nar, "sub", b"directory");
    file(&mut nar, "default.nix", b"42");
    tokens(&mut nar, &[b")", b")", b")"]);
    nar
}

#[test]
fn import_input_uses_the_verified_root_and_preserves_its_context() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let root = ./.;
            info = { outPath = "${root}"; };
            nixpkgs = info // { _type = "flake"; outputs = throw "unused"; };
        in [
            (import nixpkgs { n = 1; })
            (import { outPath = root; } {})
            nixpkgs.outPath
            (builtins.getContext nixpkgs.outPath == { ${toString root}.path = true; })
        ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(vec![
            Value::Int(43),
            Value::Int(42),
            Value::String(ROOT.into()),
            Value::Bool(true),
        ]))
    );
}

#[test]
fn import_input_rejects_forged_context_and_other_paths() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for term in [
        r#""/etc/passwd""#,
        "toString ./.",
        "builtins.unsafeDiscardStringContext p",
        "builtins.appendContext (toString ./.) (builtins.getContext p)",
        "builtins.appendContext (builtins.unsafeDiscardStringContext p) (builtins.getContext p)",
        r#"builtins.path { path = ./.; name = "source"; }"#,
        r#""${./.}/../elsewhere""#,
        r#""${./.}/./../elsewhere""#,
        r#"builtins.unsafeDiscardStringContext "${./.}/./sub""#,
        r#""${./sub}""#,
        r#""${./.}${builtins.substring 0 0 "${./sub}"}""#,
    ] {
        let expr = format!(r#"let p = "${{./.}}"; in import {{ outPath = {term}; }}"#);
        assert!(
            matches!(
                Nix2_36.evaluate_archive(&expr, &source),
                Err(Error::Unsupported("unverified archive input outPath"))
            ),
            "{term}"
        );
    }
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"import { outPath = "${./.}"; __toString = _: throw "hook"; }"#,
            &source
        ),
        Err(Error::Unsupported("custom import coercion"))
    );
    assert_eq!(
        Nix2_36.evaluate_archive("let x = { outPath = x.outPath; }; in import x", &source),
        Err(Error::Recursion)
    );
    // Nix fails on reading a directory as a file.
    assert!(
        Nix2_36
            .evaluate_archive(r#"builtins.readFile { outPath = "${./.}"; }"#, &source)
            .is_err()
    );
}

#[test]
fn issued_root_strings_reach_paths_inside_the_verified_root_like_nix() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // Nix 2.36 returns these values for the same fixture.
    let expr = r#"
        let root = "${./.}"; in [
          (import { outPath = "${root}/sub"; })
          (import { outPath = ./sub; })
          ((import root) { n = 1; })
          (import (root + "/sub"))
          (builtins.readFile "${root}/sub/default.nix")
          (builtins.pathExists (root + "/sub"))
          (builtins.pathExists "${root}/absent")
          (builtins.readDir "${root}/sub" == { "default.nix" = "regular"; })
          (builtins.readFile (builtins.unsafeDiscardStringContext "${./.}/sub/default.nix"))
        ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(vec![
            Value::Int(42),
            Value::Int(42),
            Value::Int(43),
            Value::Int(42),
            Value::String("42".into()),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::String("42".into()),
        ]))
    );
    // Discarding context keeps the same text, so the same authority.
    // Reconstructed or plain text never gains it.
    for expr in [
        r#"builtins.readFile (toString ./sub/default.nix)"#,
        r#"let p = "${./.}/sub/default.nix"; in builtins.readFile (builtins.appendContext (builtins.unsafeDiscardStringContext p) (builtins.getContext p))"#,
        r#"import "${./sub}""#,
    ] {
        assert!(Nix2_36.evaluate_archive(expr, &source).is_err(), "{expr}");
    }
}

#[test]
fn rebuilt_archive_root_matches_the_source_without_granting_access() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // dirOf three times gives /., the base used by lib.path.append.
    let bindings = r#"let
        root = dirOf (dirOf (dirOf ./.));
        p = root + ("/." + toString ./.);
        in "#;
    let eval = |body: &str| Nix2_36.evaluate_archive(&format!("{bindings}{body}"), &source);
    assert_eq!(
        eval(
            r#"p == ./. && ./. == p && p != ./sub && p == root + toString ./.
            && builtins.isPath p && toString p == toString ./.
            && dirOf p == dirOf ./. && !(builtins.hasContext (toString p))"#
        ),
        Ok(Value::Bool(true))
    );
    for expr in [
        "import p",
        "builtins.readDir p",
        "builtins.readFile p",
        "builtins.pathExists p",
        "builtins.path { path = p; }",
        r#""${p}""#,
        r#"import (p + "/sub")"#,
        r#"toString (root + "${./.}")"#,
        r#"builtins.readFile (root + "/etc/passwd")"#,
        r#"builtins.readFile (root + (toString ./. + "/sub/default.nix"))"#,
        r#"import (root + (toString ./. + "/sub"))"#,
        r#"builtins.readDir (root + (toString ./. + "/../"))"#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    // Any other text joins lexically, as in Nix 2.36, into an inert path.
    assert_eq!(
        eval(
            r#"toString (root + "/etc") == "/etc"
            && toString (root + "/nix/store/unverified") == "/nix/store/unverified"
            && toString (root + (toString ./. + "/sub")) == toString ./sub
            && toString (root + (toString ./. + "/../")) == "/nix/store"
            && builtins.isPath (root + "/etc")"#
        ),
        Ok(Value::Bool(true))
    );
}
