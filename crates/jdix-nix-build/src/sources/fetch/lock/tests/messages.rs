//! Errors about a lock name the file and the input. They are about no derivation,
//! although [BuildError] has no variant of their own for them.
use super::*;
use crate::sources::fetch::authenticated_pins;
use serde_json::json;

const HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

// A lock with the input `dep` in the node `dep_2`, and its input `sub` in `sub_9`.
fn lock(sub: Value) -> String {
    json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "dep": "dep_2" } },
            "dep_2": {
                "inputs": { "sub": "sub_9" },
                "locked": { "type": "github", "owner": "o", "repo": "r", "rev": REV_A, "narHash": HASH },
                "original": { "type": "github", "owner": "o", "repo": "r" },
            },
            "sub_9": sub,
        },
    })
    .to_string()
}

fn parse_error(text: &str) -> BuildError {
    Graph::parse(text).err().unwrap()
}

fn pin_error(lock: &str) -> BuildError {
    let digest = Sha256::digest(lock).into();
    authenticated_pins(lock, digest, false).err().unwrap()
}

#[test]
fn a_broken_lock_is_named() {
    let version = parse_error(r#"{"version":8}"#);
    assert!(matches!(version, BuildError::Unsupported(_)));
    assert_eq!(
        version.to_string(),
        "flake.lock has version 8, but jdix reads versions 5 to 7"
    );
    assert_eq!(parse_error("{}").to_string(), "flake.lock has no version");
    let broken = parse_error("{");
    assert!(matches!(broken, BuildError::Invalid(_)));
    assert!(
        broken.to_string().starts_with("flake.lock: EOF"),
        "{broken}"
    );
    let original = json!({ "type": "github", "owner": "o", "repo": "r" });
    for (sub, message) in [
        (json!(1), "not an object"),
        (json!({ "original": original }), "not locked"),
        (json!({ "locked": 1 }), "bad 'locked'"),
        (json!({ "flake": 1 }), "bad 'flake'"),
        (json!({ "inputs": 1 }), "bad inputs"),
        (json!({ "inputs": { "x": 1 } }), "bad value of 'x'"),
        (json!({ "inputs": { "x": [1] } }), "bad follows path of 'x'"),
        (
            json!({ "inputs": { "x": "a\u{1b}b" } }),
            "'x' refers to a missing node 'a\\u{1b}b'",
        ),
    ] {
        assert_eq!(
            parse_error(&lock(sub)).to_string(),
            format!("flake.lock: input 'dep/sub' (node 'sub_9'): {message}")
        );
    }
}

#[test]
fn the_lock_of_an_input_is_named() {
    let path = ["dep".to_owned(), "sub".to_owned()];
    assert_eq!(
        in_lock_of(&path, parse_error(r#"{"version":8}"#)).to_string(),
        "flake.lock of input 'dep/sub' has version 8, but jdix reads versions 5 to 7"
    );
    let broken = in_lock_of(&path, parse_error("{")).to_string();
    assert!(
        broken.starts_with("flake.lock of input 'dep/sub': EOF"),
        "{broken}"
    );
}

#[test]
fn a_source_that_cannot_be_fetched_is_named() {
    let source = |locked: Value| lock(json!({ "locked": locked, "original": locked }));
    let hg = pin_error(&source(json!({
        "type": "hg", "url": "https://example.com/r", "rev": REV_A, "narHash": HASH
    })));
    assert!(matches!(hg, BuildError::Unsupported(_)), "{hg:?}");
    assert_eq!(
        hg.to_string(),
        r#"flake.lock: input 'dep/sub' (node 'sub_9'): unsupported input type "hg""#
    );
    let rev = pin_error(&source(json!({
        "type": "git", "url": "https://example.com/r", "rev": "bad", "narHash": HASH
    })));
    assert!(matches!(rev, BuildError::Invalid(_)), "{rev:?}");
    assert_eq!(
        rev.to_string(),
        "flake.lock: input 'dep/sub' (node 'sub_9'): invalid locked source"
    );
}

// jdix asks the evaluator about one entry in a lock of its own, with labels that the
// user does not know.
#[test]
fn an_error_about_one_entry_names_the_input_once() {
    let entry = |changes: Value| {
        let mut locked = json!({
            "type": "github", "owner": "o", "repo": "r", "rev": REV_A, "narHash": HASH
        });
        let locked = locked.as_object_mut().unwrap();
        locked.extend(changes.as_object().unwrap().clone());
        // `null` leaves an attribute out.
        locked.retain(|_, value| !value.is_null());
        downloaded::fetch_pin("dep/sub", locked).err().unwrap()
    };
    let long = "a".repeat(2 << 20);
    for (changes, reason) in [
        // Without a label in the evaluator's error.
        (json!({ "rev": {} }), "invalid flake lock structure"),
        (json!({ "owner": long }), "flake lock exceeds a limit: "),
        // With one.
        (json!({ "type": "hg" }), r#"unsupported input type "hg""#),
        (json!({ "rev": "bad" }), "invalid locked source"),
        (
            json!({ "narHash": null }),
            "missing narHash or other source pin",
        ),
        (json!({ "x": 1 }), "unsupported locked source"),
        (
            json!({ "type": "git", "owner": null, "repo": null, "verifyCommit": true }),
            "unsupported locked source: git commit",
        ),
    ] {
        let err = entry(changes).to_string();
        assert!(
            err.starts_with(&format!("flake.lock: input 'dep/sub': {reason}")),
            "{err}"
        );
        assert_eq!(err.matches("dep/sub").count(), 1, "{err}");
        assert!(!err.contains("source\""), "{err}");
    }
}

#[test]
fn an_error_about_the_whole_lock_names_no_input() {
    for (lock, message) in [
        ("{", "flake.lock: invalid flake lock structure"),
        (
            r#"{"version":8,"root":"root","nodes":{}}"#,
            "flake.lock: unsupported flake lock version 8",
        ),
    ] {
        assert_eq!(pin_error(lock).to_string(), message);
    }
}

#[test]
fn only_errors_about_a_flake_lose_the_derivation() {
    for (message, invalid, unsupported) in [
        ("flake.lock: x", "flake.lock: x", "flake.lock: x"),
        (
            "input 'a': x",
            "input 'a': x",
            "not supported: input 'a': x",
        ),
        (
            "flake.nix: x",
            "flake.nix: x",
            "not supported: flake.nix: x",
        ),
        (
            "flake package: checking flake inputs: x",
            "flake package: checking flake inputs: x",
            "flake package: checking flake inputs: x",
        ),
        (
            "source node \"a\": x",
            "flake.lock: source node \"a\": x",
            "flake.lock: source node \"a\": x",
        ),
        (
            "flake package: x",
            "invalid build input: flake package: x",
            "unsupported derivation: flake package: x",
        ),
        (
            "builder x",
            "invalid build input: builder x",
            "unsupported derivation: builder x",
        ),
    ] {
        assert_eq!(BuildError::Invalid(message.into()).to_string(), invalid);
        assert_eq!(
            BuildError::Unsupported(message.into()).to_string(),
            unsupported
        );
    }
}
