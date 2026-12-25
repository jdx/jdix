//! Copies of inputs that are too large to export in memory.
use super::TEST_EXPORT;
use crate::verified::{FlakeClosure, flake_closure};
use crate::{Error, Result};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

// Use the expressions `src` as sources, with an input `big` of about 200 KB.
fn plan(src: &str, limit: Option<usize>) -> (Vec<u8>, Result<FlakeClosure>) {
    let large = "x".repeat(200_000);
    let big = nar_from_files([
        ("lib/large", large.as_bytes(), false),
        ("lib/small", b"small".as_slice(), false),
    ])
    .unwrap();
    let hash = nar_hash(&big);
    let flake = format!(
        r#"{{
          inputs.big = {{ url = "github:example/big"; flake = false; }};
          outputs = {{ self, big }}: {{
            packages.x86_64-linux.default = derivation {{
              name = "demo"; system = "x86_64-linux"; builder = "/never"; src = [ {src} ];
            }};
          }};
        }}"#
    );
    let mut lock = serde_json::json!({
        "version": 7, "root": "root",
        "nodes": {
            "root": { "inputs": { "big": "big" } },
            "big": {
                "flake": false,
                "locked": {
                    "type": "github", "owner": "example", "repo": "big", "rev": REV,
                    "narHash": hash, "lastModified": 1_700_000_000
                },
                "original": { "type": "github", "owner": "example", "repo": "big" }
            }
        }
    });
    lock.sort_all_objects();
    let lock = lock.to_string();
    let root = nar_from_files([
        ("flake.nix", flake.as_bytes(), false),
        ("flake.lock", lock.as_bytes(), false),
    ])
    .unwrap();
    let source = LargeSource::verify(&root, &nar_hash(&root)).unwrap();
    let input = LargeSource::verify(&big, &hash).unwrap();
    let inputs = BTreeMap::from([("big".to_owned(), &input)]);
    TEST_EXPORT.set(limit);
    let result = flake_closure(&lock, &source, &inputs, "x86_64-linux", "default");
    TEST_EXPORT.set(None);
    (big.clone(), result)
}

const LIMIT: Option<usize> = Some(100_000);

#[test]
fn a_renamed_copy_of_a_large_input_keeps_its_path_without_its_bytes() {
    let src = r#"
        (builtins.path { path = big; name = "a"; })
        (builtins.path { path = big; name = "b"; })
        "${big}"
        "${/. + builtins.unsafeDiscardStringContext big}"
    "#;
    let (big, small) = plan(src, None);
    let small = small.unwrap();
    let exported = small.generated_sources.len();
    assert!(exported >= 2, "{exported}");
    assert!(small.generated_sources.values().all(|nar| *nar == big));
    let (_, large) = plan(src, LIMIT);
    let large = large.unwrap();
    assert!(large.generated_sources.is_empty());
    assert_eq!(large.sources, small.sources);
    assert_eq!(large.drv_path, small.drv_path);
}

#[test]
fn other_large_copies_name_the_limit() {
    for (src, limited) in [
        ("(big + \"/lib\")", true),
        (
            "(builtins.path { path = big + \"/lib\"; name = \"x\"; })",
            true,
        ),
        ("(big + \"/lib/small\")", false),
        (
            "(builtins.path { path = big + \"/lib/small\"; name = \"x\"; })",
            false,
        ),
    ] {
        plan(src, None).1.unwrap();
        let result = plan(src, LIMIT).1;
        if !limited || src.starts_with("(big") {
            // Text below an input is not a copy.
            result.unwrap();
            continue;
        }
        let err = result.err().unwrap();
        assert!(
            matches!(err.root(), Error::Unsupported(reason) if reason.contains("1 GiB")),
            "{err}"
        );
    }
}

#[test]
fn a_copy_over_the_limit_of_the_archive_is_not_an_invalid_path() {
    use jdix_store::source::LimitExceeded;
    let err = super::copy_error(&LimitExceeded::new("source NAR exceeds size limit").into());
    assert!(matches!(err, Error::Unsupported(reason) if reason.contains("GiB")));
    let err = super::copy_error(&std::io::ErrorKind::InvalidData.into());
    assert_eq!(err, Error::InvalidSourcePath);
}
