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
        r#""${./.}/sub""#,
        r#""${./.}/../elsewhere""#,
        r#""${./sub}""#,
        "./sub",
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
    for expr in [
        r#"import "${./.}""#,
        r#"builtins.readFile { outPath = "${./.}"; }"#,
    ] {
        assert!(matches!(
            Nix2_36.evaluate_archive(expr, &source),
            Err(Error::Unsupported(_))
        ));
    }
}
