use mise_pkg_nix_eval::locked_inputs::{Error, FetchPin, Forge, Location, fetch_pins};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const NAR_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn lock(locked: Value) -> String {
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"dep": "dep"}},
        "dep": {"flake": false, "locked": locked, "original": {"type": "indirect", "id": "dep"}},
    }})
    .to_string()
}

fn pin(locked: Value) -> Result<FetchPin, Error> {
    fetch_pins(&lock(locked)).map(|mut pins| pins.remove("dep").unwrap())
}

#[test]
fn lists_forge_and_tarball_pins() {
    let input = json!({"version": 7, "root": "top", "nodes": {
        "top": {"inputs": {"a": "a", "b": "b", "c": "c", "d": ["a"]}},
        "a": {"locked": {
            "type": "github", "owner": "o", "repo": "r", "rev": REV,
            "narHash": NAR_HASH, "lastModified": 1, "dir": "sub/flake",
        }},
        "b": {"flake": false, "locked": {
            "type": "github", "host": "git.example.com", "owner": "o", "repo": "r",
            "rev": REV, "narHash": NAR_HASH,
        }},
        "c": {"flake": false, "locked": {
            "type": "tarball", "url": "https://example.com/a/b.tar.gz?x=1",
            "narHash": NAR_HASH, "rev": REV, "revCount": 3,
        }},
    }});
    let pins = fetch_pins(&input.to_string()).unwrap();
    assert_eq!(pins.keys().collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(
        pins["a"].location,
        Location::Forge {
            forge: Forge::Github,
            host: None,
            owner: "o".into(),
            repo: "r".into(),
            rev: REV.into(),
        }
    );
    assert!(matches!(
        &pins["b"].location,
        Location::Forge { host: Some(host), .. } if host == "git.example.com"
    ));
    assert_eq!(
        pins["c"].location,
        Location::Tarball {
            url: "https://example.com/a/b.tar.gz?x=1".into()
        }
    );
    assert_eq!(pins["c"].nar_hash, NAR_HASH);
}

#[test]
fn normalizes_default_hosts() {
    let found = pin(json!({
        "type": "gitlab", "host": "gitlab.com", "owner": "group%2Fsub", "repo": "r",
        "rev": REV, "narHash": NAR_HASH,
    }))
    .unwrap();
    assert!(matches!(
        found.location,
        Location::Forge { forge: Forge::Gitlab, host: None, ref owner, .. } if owner == "group%2Fsub"
    ));
}

#[test]
fn rejects_other_input_types() {
    for kind in ["git", "path", "indirect", "mercurial", "file", "sourcehut"] {
        let err = pin(json!({"type": kind, "url": "https://example.com", "narHash": NAR_HASH}))
            .unwrap_err();
        assert!(
            matches!(&err, Error::AtNode { node, error }
                if node == "dep" && **error == Error::UnsupportedType(kind.into())),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains(&format!("unsupported input type {kind:?}"))
        );
    }
}

#[test]
fn rejects_unsafe_or_unpinned_sources() {
    let github = json!({
        "type": "github", "owner": "o", "repo": "r", "rev": REV, "narHash": NAR_HASH,
    });
    let tarball =
        json!({"type": "tarball", "url": "https://example.com/x.tar.gz", "narHash": NAR_HASH});
    let edit = |base: &Value, key: &str, value: Value| {
        let mut locked = base.clone();
        if value.is_null() {
            locked.as_object_mut().unwrap().remove(key);
        } else {
            locked[key] = value;
        }
        pin(locked)
    };
    assert!(pin(github.clone()).is_ok());
    assert!(pin(tarball.clone()).is_ok());
    for (base, key, value) in [
        (&github, "narHash", Value::Null),
        (&github, "rev", Value::Null),
        (&tarball, "narHash", Value::Null),
    ] {
        assert!(matches!(edit(base, key, value), Err(Error::Unlocked(_))));
    }
    for (base, key, value) in [
        (&github, "narHash", json!("sha512-abc")),
        (&github, "rev", json!("HEAD")),
        (&github, "owner", json!("..")),
        (&github, "repo", json!("a/b")),
        (&github, "host", json!("evil.com/x")),
        (&github, "host", json!("user@evil.com")),
        (&github, "dir", json!("../x")),
        (&tarball, "lastModified", json!("1")),
    ] {
        assert!(
            matches!(edit(base, key, value.clone()), Err(Error::InvalidSource(_))),
            "{key} = {value}"
        );
    }
    for (base, key, value) in [
        (&github, "submodules", json!(true)),
        (&github, "ref", json!("main")),
        (&tarball, "url", json!("http://example.com/x.tar.gz")),
        (&tarball, "url", json!("file:///etc/x.tar.gz")),
        (
            &tarball,
            "url",
            json!("https://user:pw@example.com/x.tar.gz"),
        ),
        (&tarball, "url", json!("https:///x.tar.gz")),
        (&tarball, "url", json!("https://example.com/x y")),
        (&tarball, "unpack", json!(false)),
    ] {
        assert!(
            matches!(
                edit(base, key, value.clone()),
                Err(Error::UnsupportedSource(_))
            ),
            "{key} = {value}"
        );
    }
}
