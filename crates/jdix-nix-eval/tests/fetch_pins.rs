use jdix_nix_eval::locked_inputs::{Error, FetchPin, Forge, Location, fetch_pins};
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
    for kind in ["path", "indirect", "mercurial", "file"] {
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

fn git() -> Value {
    json!({
        "type": "git", "url": "https://git.example.com/r.git", "ref": "refs/heads/main",
        "rev": REV, "narHash": NAR_HASH, "lastModified": 7, "revCount": 3,
        "allRefs": false, "submodules": false, "lfs": false, "exportIgnore": false,
        "dir": "sub",
    })
}

fn edit(mut locked: Value, key: &str, value: Value) -> Result<FetchPin, Error> {
    if value.is_null() {
        locked.as_object_mut().unwrap().remove(key);
    } else {
        locked[key] = value;
    }
    pin(locked)
}

#[test]
fn lists_git_pins() {
    assert_eq!(
        pin(git()).unwrap(),
        FetchPin {
            location: Location::Git {
                url: "https://git.example.com/r.git".into(),
                rev: REV.into(),
                shallow: false,
                submodules: false,
                last_modified: Some(7),
                rev_count: Some(3),
            },
            nar_hash: NAR_HASH.into(),
        }
    );
    let shallow = edit(
        json!({"type": "git", "url": "https://h/r", "rev": REV, "narHash": NAR_HASH}),
        "shallow",
        json!(true),
    )
    .unwrap();
    assert!(matches!(
        shallow.location,
        Location::Git {
            shallow: true,
            last_modified: None,
            rev_count: None,
            ..
        }
    ));
    let local = edit(git(), "url", json!("file:///srv/r.git")).unwrap();
    assert!(matches!(
        local.location,
        Location::Git {
            url,
            shallow: false,
            submodules: false,
            last_modified: Some(7),
            rev_count: Some(3),
            ..
        } if url == "file:///srv/r.git"
    ));
    // The request leaves out a directory that the URL repeats.
    let repeated = "https://git.example.com/r.git?dir=sub";
    assert_eq!(edit(git(), "url", json!(repeated)), pin(git()));
    for url in [
        "https://git.example.com/r.git?dir=other",
        "https://git.example.com/r.git?dir=sub&ref=main",
        "https://git.example.com/r.git?ref=main&dir=sub",
        "https://git.example.com/r.git?ref=main?dir=sub",
        "https://git.example.com/r.git?dir=sub?dir=sub",
        "https://user@git.example.com/r.git?dir=sub",
        "http://git.example.com/r.git?dir=sub",
    ] {
        assert!(edit(git(), "url", json!(url)).is_err(), "{url}");
    }
    let mut unnamed = git();
    unnamed["url"] = json!(repeated);
    assert!(edit(unnamed, "dir", Value::Null).is_err());
    let sub = edit(git(), "submodules", json!(true)).unwrap();
    assert!(matches!(
        sub.location,
        Location::Git {
            shallow: false,
            submodules: true,
            last_modified: Some(7),
            rev_count: Some(3),
            ..
        }
    ));
    let shallow_sub = pin(json!({
        "type": "git",
        "url": "https://github.com/example/r.git",
        "rev": REV,
        "narHash": NAR_HASH,
        "shallow": true,
        "submodules": true,
        "lastModified": 7,
    }))
    .unwrap();
    assert!(matches!(
        shallow_sub.location,
        Location::Git {
            shallow: true,
            submodules: true,
            ..
        }
    ));
    #[cfg(feature = "verified-sources")]
    assert!(shallow_sub.shallow_git_tree().is_none());
}

#[test]
fn lists_and_validates_sourcehut_pins() {
    let base = json!({
        "type": "sourcehut", "owner": "~alice", "repo": "tool", "rev": REV, "narHash": NAR_HASH,
    });
    assert_eq!(
        pin(base.clone()).unwrap(),
        FetchPin {
            location: Location::Forge {
                forge: Forge::Sourcehut,
                host: None,
                owner: "~alice".into(),
                repo: "tool".into(),
                rev: REV.into(),
            },
            nar_hash: NAR_HASH.into(),
        }
    );
    // Default host git.sr.ht normalizes to None; custom host is preserved.
    let default_host = edit(base.clone(), "host", json!("git.sr.ht")).unwrap();
    assert!(matches!(
        default_host.location,
        Location::Forge {
            forge: Forge::Sourcehut,
            host: None,
            ..
        }
    ));
    let custom_host = edit(base.clone(), "host", json!("git.example.org")).unwrap();
    assert!(matches!(
        custom_host.location,
        Location::Forge {
            forge: Forge::Sourcehut,
            host: Some(ref host),
            ..
        } if host == "git.example.org"
    ));

    for key in ["rev", "narHash"] {
        assert!(matches!(
            edit(base.clone(), key, Value::Null),
            Err(Error::Unlocked(_))
        ));
    }
    for (key, value) in [
        ("owner", json!("alice")),
        ("owner", json!("~")),
        ("owner", json!("~..")),
        ("owner", json!("~a/b")),
        ("owner", json!("~a%2Fb")),
        ("repo", json!("a/b")),
        ("rev", json!("HEAD")),
        ("rev", json!(REV.to_uppercase())),
        ("host", json!("evil.com/x")),
        ("host", json!("user@evil.com")),
        ("dir", json!("../x")),
    ] {
        assert!(
            matches!(
                edit(base.clone(), key, value.clone()),
                Err(Error::InvalidSource(_))
            ),
            "{key} = {value}"
        );
    }
    for (key, value) in [
        ("submodules", json!(true)),
        ("ref", json!("main")),
        ("extra", json!(1)),
    ] {
        assert!(
            matches!(
                edit(base.clone(), key, value.clone()),
                Err(Error::UnsupportedSource(_))
            ),
            "{key} = {value}"
        );
    }
}

#[test]
fn rejects_unsupported_git_pins() {
    for key in ["rev", "narHash"] {
        assert!(matches!(
            edit(git(), key, Value::Null),
            Err(Error::Unlocked(_))
        ));
    }
    for (key, value) in [
        ("rev", json!("0123456")),
        ("rev", json!(REV.to_uppercase())),
        ("ref", json!(1)),
        ("shallow", json!("true")),
        ("revCount", json!("3")),
        ("dir", json!("../x")),
        ("url", json!(1)),
    ] {
        assert!(
            matches!(
                edit(git(), key, value.clone()),
                Err(Error::InvalidSource(_))
            ),
            "{key} = {value}"
        );
    }
    // A shallow result has no revCount to compare with a locked one.
    assert!(matches!(
        edit(git(), "shallow", json!(true)),
        Err(Error::InvalidSource(_))
    ));
    for (key, value, feature) in [
        ("lfs", json!(true), "git LFS"),
        ("exportIgnore", json!(true), "git export-ignore filtering"),
        (
            "verifyCommit",
            json!(true),
            "git commit signature verification",
        ),
        (
            "keytype",
            json!("ssh-ed25519"),
            "git commit signature verification",
        ),
        ("url", json!("ssh://git@example.com/r.git"), "git URL"),
        ("url", json!("file://relative/r.git"), "git URL"),
        ("url", json!("file://host/r.git"), "git URL"),
        ("url", json!("file:///srv/r.git?ref=main"), "git URL"),
        ("url", json!("file:///srv/r.git#frag"), "git URL"),
        ("url", json!("http://example.com/r.git"), "git URL"),
        ("url", json!("git@example.com:r.git"), "git URL"),
        (
            "url",
            json!("https://user:token@example.com/r.git"),
            "git URL",
        ),
        (
            "url",
            json!("https://example.com/r.git?ref=main"),
            "git URL",
        ),
    ] {
        let err = edit(git(), key, value.clone()).unwrap_err();
        assert!(
            matches!(&err, Error::UnsupportedFeature { node, feature: f }
                if node == "dep" && f.starts_with(feature)),
            "{key} = {value}: {err:?}"
        );
        // Never echo a URL, which could carry credentials.
        assert!(!err.to_string().contains("token"), "{err}");
    }
    assert!(matches!(
        edit(git(), "unknown", json!(1)),
        Err(Error::UnsupportedSource(_))
    ));
    let mut local_sub = git();
    local_sub["url"] = json!("file:///srv/r.git");
    local_sub["submodules"] = json!(true);
    assert!(matches!(
        pin(local_sub),
        Err(Error::UnsupportedFeature { node, feature })
            if node == "dep" && feature == "git+file submodules"
    ));
}
