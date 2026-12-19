use super::{Error, LargeSource, Nix2_36, Value};
use mise_pkg_nix_eval::ArchiveProfile::{self, Nixpkgs, Standard};
use mise_pkg_store::source::{nar_from_files, nar_hash};

fn evaluate(doc: &str, profile: ArchiveProfile, expression: &str) -> Result<Value, Error> {
    let nar = nar_from_files([("Cargo.lock", doc.as_bytes(), false)]).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    Nix2_36.evaluate_archive_with_profile(expression, &source, profile)
}

const IS_DOCUMENT: &str = "builtins.isAttrs (builtins.fromTOML (builtins.readFile ./Cargo.lock))";

#[test]
fn only_nixpkgs_accepts_large_cargo_locks() {
    let package = r#"
[[package]]
name = "example"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
dependencies = [
 "dep-one",
 "dep-two",
 "dep-three",
 "dep-four",
]
"#;
    let doc = format!("version = 4\n{}", package.repeat(1300));
    let expr = r#"let lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
        in lock.version == 4 && builtins.length lock.package == 1300
        && (builtins.elemAt lock.package 1299).version == "1.2.3"
        && builtins.length (builtins.concatMap (p: p.dependencies) lock.package) == 5200"#;
    assert_eq!(evaluate(&doc, Nixpkgs, expr), Ok(Value::Bool(true)));
    assert_eq!(evaluate(&doc, Standard, expr), Err(Error::Limit));
}

#[test]
fn document_bytes_and_lexer_tokens_are_bounded_independently() {
    // Each newline is a token, whereas a comment is a single token.
    for (profile, c, limit) in [
        (Standard, '#', 64 * 1024),
        (Nixpkgs, '#', 512 * 1024),
        (Nixpkgs, '\n', 256 * 1024),
    ] {
        let mut doc = c.to_string().repeat(limit);
        assert_eq!(evaluate(&doc, profile, IS_DOCUMENT), Ok(Value::Bool(true)));
        doc.push(c);
        assert_eq!(evaluate(&doc, profile, IS_DOCUMENT), Err(Error::Limit));
    }
    let dense = format!("a = [{}]", "0,".repeat(140_000));
    assert_eq!(evaluate(&dense, Nixpkgs, IS_DOCUMENT), Err(Error::Limit));
}

#[test]
fn large_documents_cannot_hide_invalid_or_deep_values() {
    let padding = "#".repeat(100_000);
    for bad in ["[".repeat(25), format!("{}k = 1", "a.".repeat(33))] {
        let doc = format!("{padding}\n{bad}");
        assert_eq!(evaluate(&doc, Nixpkgs, IS_DOCUMENT), Err(Error::Limit));
    }
    let doc = format!("{padding}\nok = 1\ninvalid = nan");
    let expr = "(builtins.fromTOML (builtins.readFile ./Cargo.lock)).ok";
    assert!(matches!(
        evaluate(&doc, Nixpkgs, expr),
        Err(Error::Unsupported(_))
    ));
}
