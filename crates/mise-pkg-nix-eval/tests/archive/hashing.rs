use super::{Error, LargeSource, Nix2_36, PIN, Value, fixture};
use mise_pkg_store::source::{nar_from_files, nar_hash};

#[test]
fn hashes_binary_files_without_turning_them_into_text() {
    let bytes: Vec<_> = (0..=255u8).collect();
    let nar = nar_from_files([
        ("binary.dat", bytes.as_slice(), false),
        ("nul", b"ab\0cd", false),
    ])
    .unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    for (algo, digest) in [
        ("md5", "e2c865db4162bed963bfaa9ef6ac18f0"),
        ("sha1", "4916d6bdb7f78e6803698cab32d1586ea457dfc8"),
        (
            "sha256",
            "40aff2e9d2d8922e47afd4648e6967497158785fbd1da870e7110266bf944880",
        ),
        (
            "sha512",
            concat!(
                "1e7b80bc8edc552c8feeb2780e111477e5bc70465fac1a77b29b35980c3f0ce4",
                "a036a6c9462036824bd56801e62af7e9feba5c22ed8a5af877bf7de117dcac6d"
            ),
        ),
    ] {
        let expr = format!(r#"builtins.hashFile "{algo}" ./binary.dat"#);
        assert_eq!(eval(&expr), Ok(Value::String(digest.into())));
    }
    for expr in [
        "import ./binary.dat",
        "builtins.readFile ./binary.dat",
        "builtins.readFile ./nul",
    ] {
        assert!(
            eval(&format!(
                r#"builtins.seq (__hashFile "sha256" ./binary.dat) ({expr})"#
            ))
            .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn hash_file_shares_the_read_budget_and_requires_source_authority() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        eval(r#"__hashFile "sha256" ./alias == builtins.hashFile "sha256" ./big"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        eval(r#"builtins.seq (__hashFile "sha256" ./alias) (builtins.readFile ./more)"#),
        Err(Error::Limit)
    );
    for path in [
        "./escape",
        "./lib",
        "/etc/passwd",
        "../secret",
        r#""./big""#,
        r#""/etc/passwd""#,
    ] {
        assert!(
            eval(&format!(r#"builtins.hashFile "sha256" {path}"#)).is_err(),
            "{path}"
        );
    }
    assert_eq!(
        eval(r#"builtins.hashFile "unknown" (throw "unused")"#),
        Err(Error::Unsupported("hashFile algorithm"))
    );
}

#[test]
fn convert_hash_matches_nix_2_36_and_validates_the_digest() {
    let sri = "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";
    for (format, expected) in [
        ("sri", sri),
        ("base64", "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="),
        (
            "base16",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            "nix32",
            "1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s",
        ),
        (
            "base32",
            "1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s",
        ),
    ] {
        let expr = format!(
            r#"let hash = builtins.convertHash {{ hash = "{sri}"; toHashFormat = "{format}"; }}; in hash == "{expected}" && __convertHash {{ inherit hash; hashAlgo = "sha256"; toHashFormat = "sri"; }} == "{sri}""#
        );
        assert_eq!(Nix2_36.evaluate(&expr), Ok(Value::Bool(true)), "{format}");
    }
    for fields in [
        r#"hash = "bad"; hashAlgo = "sha256"; toHashFormat = "sri";"#,
        r#"hash = builtins.hashString "sha256" "abc"; toHashFormat = "sri";"#,
        r#"hash = builtins.hashString "sha256" "abc"; hashAlgo = "sha512"; toHashFormat = "sri";"#,
        r#"hash = builtins.hashString "sha256" "abc"; hashAlgo = "sha256"; toHashFormat = "hex";"#,
        r#"hash = builtins.hashString "sha256" "abc"; hashAlgo = "sha256";"#,
    ] {
        assert!(
            Nix2_36
                .evaluate(&format!("builtins.convertHash {{ {fields} }}"))
                .is_err(),
            "{fields}"
        );
    }
}
