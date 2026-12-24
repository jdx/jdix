//! Locks written from the immutable link of Nix's Lockable HTTP Tarball
//! Protocol. The shapes and the metadata follow Nix 2.36.0. Nix writes the link
//! without its query, but locks in use can keep it.

use jdix_nix_eval::locked_inputs::{Error, Forge, Location, fetch_pins, reconcile};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH: &str = "sha256-NB5oMeGIWt0KOJHHbV/SfRqHjI6D/OQWHUj80Iz8glA=";
const BRANCH: &str = "https://forge.example.org/demo/lib/archive/trunk.tar.gz";
const LINK: &str = "https://forge.example.org/api/v1/repos/demo/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";

fn locked(url: &str) -> Value {
    json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":7,"rev":REV})
}

fn lock(original: Value, locked: Value) -> String {
    json!({"version":7,"root":"root","nodes":{
        "root":{"inputs":{"lib":"src"}},
        "src":{"flake":false,"original":original,"locked":locked}}})
    .to_string()
}

fn check(declared: &str, original: &str, locked: Value) -> Result<(), Error> {
    let flake = format!(
        r#"{{ inputs.lib = {{ url = "{declared}"; flake = false; }}; outputs = {{ self, lib }}: {{}}; }}"#
    );
    let lock = lock(json!({"type":"tarball","url":original}), locked);
    reconcile(&flake, &lock).map(drop)
}

#[test]
fn an_immutable_link_can_lock_a_movable_archive() {
    let encoded = HASH
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    for url in [
        LINK.to_owned(),
        format!("{LINK}?rev={REV}"),
        format!("{LINK}?rev={REV}&lastModified=7"),
        format!("{LINK}?narHash={encoded}&rev={REV}"),
        format!("{LINK}?narHash={}", encoded.replace("%2F", "%2f")),
        // The server chooses the link's host and path.
        format!("https://cdn.example.net/~demo/{REV}"),
    ] {
        check(BRANCH, BRANCH, locked(&url)).unwrap_or_else(|err| panic!("{url}: {err}"));
        // The archive is fetched exactly as the lock records it.
        let text = lock(json!({"type":"tarball","url":BRANCH}), locked(&url));
        assert_eq!(
            fetch_pins(&text).unwrap()["src"].location,
            Location::Tarball { url: url.clone() }
        );
        let flake = format!(
            r#"{{ inputs.lib = {{ type = "tarball"; url = "{BRANCH}"; flake = false; }}; outputs = {{ self, lib }}: {{}}; }}"#
        );
        let graph = reconcile(&flake, &text).unwrap();
        let pin = graph.nodes["src"].source.as_ref().unwrap();
        assert_eq!(
            (pin.forge, &pin.repo, &*pin.rev),
            (Forge::Tarball, &url, REV)
        );
    }
    let mut counted = locked(&format!("{LINK}?rev={REV}&revCount=9"));
    counted["revCount"] = json!(9);
    check(BRANCH, BRANCH, counted).unwrap();
    // A server need not name a revision.
    let bare = json!({"type":"tarball","url":LINK,"narHash":HASH});
    check(BRANCH, BRANCH, bare).unwrap();
}

// Nix 2.36.0 writes `+`, `/` and `=` in a path as upper-case escapes and sends
// them as they are. An escaped slash is checked like a plain one.
#[test]
fn an_archive_path_can_escape_the_characters_of_a_hash() {
    let latest = "https://example.org/pkgs/latest.tar.zst";
    for path in [
        "pkgs/snapshots/sha256-WL03%2Bz%2FTU%3D.tar.zst",
        "pkgs%2Fstable%2Fa.tar.zst",
        "a%20b%2C%28c%29.tar.gz",
        "a~b/c:d@e.tar.gz",
        "a%3D.tar.gz",
    ] {
        let url = format!("https://example.org/{path}");
        check(latest, latest, locked(&url)).unwrap_or_else(|err| panic!("{url}: {err}"));
        check(&url, &url, locked(&url)).unwrap_or_else(|err| panic!("{url}: {err}"));
        // The URL to fetch keeps its escapes.
        let text = lock(json!({"type":"tarball","url":latest}), locked(&url));
        assert_eq!(
            fetch_pins(&text).unwrap()["src"].location,
            Location::Tarball { url }
        );
    }
    for path in [
        "pkgs/..%2Fa.tar.gz",
        "x%2F..%2Fa.tar.gz",
        "x%2F.%2Fa.tar.gz",
        "x%2F%2Fa.tar.gz",
        "%2Fa.tar.gz",
        "x%2F",
        "%2E%2E/a.tar.gz",
        "a%3Fx.tar.gz",
        "a%23.tar.gz",
        "a%40.tar.gz",
        "a%5C.tar.gz",
        "a%00.tar.gz",
        "a%252F.tar.gz",
        "a%%2F2F.tar.gz",
        "a%3.tar.gz",
        "a%zz.tar.gz",
        // Nix writes upper-case escapes, and none of the characters bare.
        "a%3d.tar.gz",
        "a%2f.tar.gz",
        "a=.tar.gz",
        "a+.tar.gz",
    ] {
        let url = format!("https://example.org/{path}");
        assert!(check(latest, latest, locked(&url)).is_err(), "{url}");
        assert!(check(&url, &url, locked(&url)).is_err(), "{url}");
    }
    // Escapes hide neither a host nor a host's own rules.
    for url in [
        "https://example.org%2Fx/a.tar.gz".to_owned(),
        "https://user%40example.org/a.tar.gz".into(),
        "https://api.flakehub.com/f%2Fpinned/a.tar.gz".into(),
        "https://releases.nixos.org/nixos%2Funstable/nixexprs.tar.xz".into(),
        format!("https://github.com/demo/lib/archive%2F{REV}.tar.gz"),
        "https://github.com/demo/lib/archive/refs%2Ftags%2Fv1.tar.gz".into(),
    ] {
        let pin = json!({"type":"tarball","url":url,"narHash":HASH});
        assert!(check(latest, latest, pin.clone()).is_err(), "{url}");
        assert!(check(&url, &url, pin).is_err(), "{url}");
    }
}

#[test]
fn the_link_query_only_repeats_the_lock() {
    let other = "1".repeat(40);
    for query in [
        format!("rev={other}"),
        format!("rev={REV}&rev={REV}"),
        format!("rev={REV}&revCount=9"),
        format!("rev={REV}&lastModified=8"),
        "narHash=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA%3D".into(),
        format!("rev={REV}&dir=sub"),
        format!("rev={REV}&x=1"),
        format!("rev={REV}&"),
        "rev".into(),
        String::new(),
    ] {
        let url = format!("{LINK}?{query}");
        assert!(check(BRANCH, BRANCH, locked(&url)).is_err(), "{url}");
    }
    let mut absent = locked(&format!("{LINK}?rev={REV}"));
    absent.as_object_mut().unwrap().remove("rev");
    assert!(check(BRANCH, BRANCH, absent).is_err());
}

#[test]
fn an_immutable_link_still_needs_a_valid_pin() {
    for (field, value) in [
        ("narHash", json!("bad")),
        ("narHash", Value::Null),
        ("rev", json!("trunk")),
        ("rev", json!("0".repeat(40))),
        ("revCount", json!(-1)),
        ("lastModified", json!(-1)),
        ("lastModified", json!(u64::MAX)),
        ("dir", json!("sub")),
        ("unpack", json!(false)),
    ] {
        let mut bad = locked(LINK);
        bad[field] = value;
        assert!(check(BRANCH, BRANCH, bad).is_err(), "{field}");
    }
    let mut unpinned = locked(LINK);
    unpinned.as_object_mut().unwrap().remove("narHash");
    assert!(matches!(
        check(BRANCH, BRANCH, unpinned),
        Err(Error::Unlocked(id)) if id == "src"
    ));
}

#[test]
fn an_immutable_link_needs_plain_https_urls() {
    for url in [
        LINK.replace("https", "http"),
        LINK.replace("https://", "file:///"),
        LINK.replace("https://", "https://user@"),
        LINK.replace(".org", ".org:8443"),
        LINK.replace("/demo", "/.."),
        LINK.replace("/demo", "//demo"),
        LINK.replace("demo", "de%6Do"),
        format!("{LINK}#x"),
        "https://forge.example.org".into(),
    ] {
        assert!(check(BRANCH, BRANCH, locked(&url)).is_err(), "{url}");
    }
    for url in [
        BRANCH.replace("https", "http"),
        BRANCH.replace("demo", "de%6Do"),
        BRANCH.replace("demo", "de+mo"),
        format!("{BRANCH}?rev={REV}"),
        format!("{BRANCH}?x=1"),
    ] {
        assert!(check(&url, &url, locked(LINK)).is_err(), "{url}");
    }
}

#[test]
fn the_declaration_must_match_the_locked_original() {
    let main = BRANCH.replace("trunk", "main");
    assert!(check(&main, BRANCH, locked(LINK)).is_err());
    assert!(check(LINK, BRANCH, locked(LINK)).is_err());
    let extra = json!({"type":"tarball","url":BRANCH,"rev":REV});
    let flake = format!(
        r#"{{ inputs.lib = {{ url = "{BRANCH}"; flake = false; }}; outputs = {{ self, lib }}: {{}}; }}"#
    );
    assert!(reconcile(&flake, &lock(extra, locked(LINK))).is_err());
    // A lock that repeats the declared URL repeats it without a query.
    assert!(check(BRANCH, BRANCH, locked(&format!("{BRANCH}?rev={REV}"))).is_err());
}

// Without a link, Nix locks the declared URL itself.
#[test]
fn a_lock_can_repeat_the_declared_url() {
    let github = "https://github.com/demo/lib/archive";
    for url in [
        BRANCH.to_owned(),
        BRANCH.replace(".tar.gz", ".tgz"),
        BRANCH.replace(".tar.gz", ".tar.xz"),
        format!("{github}/2026-01-19.tar.gz"),
        format!("{github}/main.tar.gz"),
        format!("{github}/refs/tags/v1.0.0.tar.gz"),
        "https://github.com/demo/lib/releases/download/v1/lib.tar.xz".into(),
    ] {
        let pin = json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":7});
        let mut undated = pin.clone();
        undated.as_object_mut().unwrap().remove("lastModified");
        for pin in [&pin, &undated] {
            check(&url, &url, pin.clone()).unwrap_or_else(|err| panic!("{url}: {err}"));
        }
        let text = lock(json!({"type":"tarball","url":url}), pin.clone());
        let flake = format!(
            r#"{{ inputs.lib = {{ url = "{url}"; flake = false; }}; outputs = {{ self, lib }}: {{}}; }}"#
        );
        let graph = reconcile(&flake, &text).unwrap();
        let source = graph.nodes["src"].source.as_ref().unwrap();
        // A tag or branch in the URL is not a revision.
        assert_eq!((source.forge, &*source.rev), (Forge::Tarball, ""));
        assert_eq!(
            fetch_pins(&text).unwrap()["src"].location,
            Location::Tarball { url: url.clone() }
        );

        let mut unpinned = pin.clone();
        unpinned.as_object_mut().unwrap().remove("narHash");
        assert!(matches!(
            check(&url, &url, unpinned),
            Err(Error::Unlocked(id)) if id == "src"
        ));
        let mut bad = pin.clone();
        bad["narHash"] = json!("bad");
        assert!(check(&url, &url, bad).is_err(), "{url}");
        let other = url.replace("lib", "other");
        assert!(check(&other, &url, pin.clone()).is_err(), "{url}");
        assert!(check(&url, &other, pin).is_err(), "{url}");
    }
    // A server can also declare the URL itself immutable and name a revision.
    check(BRANCH, BRANCH, locked(BRANCH)).unwrap();
}

#[test]
fn a_repeated_url_keeps_the_strict_shapes() {
    let github = "https://github.com/demo/lib/archive/v1.tar.gz";
    for url in [
        BRANCH.replace("https", "http"),
        BRANCH.replace("https://", "https://user@"),
        BRANCH.replace(".org", ".org:8443"),
        BRANCH.replace("/demo", "/.."),
        BRANCH.replace("demo", "de%6Do"),
        format!("{BRANCH}?dir=sub"),
        github.replace("https", "http"),
        github.replace("demo", ".."),
        github.replace("demo", "de%6Do"),
        github.replace("github.com", "github.com:443"),
        github.replace("github.com", "user@github.com"),
        format!("{github}?x=1"),
        github.replace("v1", &"0".repeat(40)),
        "https://flakehub.com/f/demo/lib/0.1.tar.gz".into(),
        "https://api.flakehub.com/f/demo/lib/0.1.tar.gz".into(),
        "https://releases.nixos.org/demo/lib.tar.xz".into(),
        "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz".into(),
        "https://nixos.org/channels/nixos-unstable/nixexprs.tar.xz".into(),
    ] {
        let pin = json!({"type":"tarball","url":url,"narHash":HASH});
        assert!(check(&url, &url, pin).is_err(), "{url}");
    }
    // GitHub names no revision for a tag or branch archive.
    assert!(check(github, github, locked(github)).is_err());
    let mut counted = locked(github);
    counted.as_object_mut().unwrap().remove("rev");
    counted["revCount"] = json!(9);
    assert!(check(github, github, counted).is_err());
}

#[test]
fn hosts_with_stricter_rules_keep_them() {
    let github = format!("https://github.com/demo/lib/archive/{REV}.tar.gz");
    for own in [
        github.as_str(),
        "https://github.com/demo/lib/archive/main.tar.gz",
        "https://flakehub.com/f/demo/lib/0.1.tar.gz",
        "https://api.flakehub.com/f/demo/lib/0.1.tar.gz",
        "https://releases.nixos.org/nixos/unstable/nixos-26.11pre1.0123456789ab/nixexprs.tar.xz",
        "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz",
        "https://nixos.org/channels/nixos-unstable/nixexprs.tar.xz",
    ] {
        assert!(check(own, own, locked(LINK)).is_err(), "{own}");
        assert!(check(BRANCH, BRANCH, locked(own)).is_err(), "{own}");
    }
}

// Nix 2.36.0 exposes the lock's revision, count and time, and nothing for the
// ones that the lock omits.
#[cfg(feature = "verified-sources")]
#[test]
fn an_immutable_link_supplies_the_locked_metadata() {
    use jdix_nix_eval::Output;
    use jdix_nix_eval::verified::{Attribute, AttributeRequest, SourceOptions, evaluate_attribute};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::collections::BTreeMap;

    let input = nar_from_files([("version", b"1\n".as_slice(), false)]).unwrap();
    let hash = nar_hash(&input);
    let source = LargeSource::verify(&input, &hash).unwrap();
    let evaluate = |locked: Value| -> Value {
        let lock = lock(json!({"type":"tarball","url":BRANCH}), locked);
        let flake = format!(
            r#"{{ inputs.lib = {{ url = "{BRANCH}"; flake = false; }};
              outputs = {{ self, lib }}: {{ info = {{
                version = builtins.readFile "${{lib}}/version";
                source = removeAttrs lib.sourceInfo [ "outPath" ];
              }}; }}; }}"#
        );
        let root = nar_from_files([
            ("flake.nix", flake.as_bytes(), false),
            ("flake.lock", lock.as_bytes(), false),
        ])
        .unwrap();
        let root_hash = nar_hash(&root);
        let root = LargeSource::verify(&root, &root_hash).unwrap();
        let inputs = BTreeMap::from([("src".to_owned(), &source)]);
        let mut request = AttributeRequest::new(Attribute::Fragment(".info"));
        request.output = Output::Json;
        let result = evaluate_attribute(
            &lock,
            &root,
            "",
            &inputs,
            "x86_64-linux",
            request,
            SourceOptions::default(),
        )
        .unwrap();
        serde_json::from_str(&result.value.to_json().unwrap()).unwrap()
    };
    let url = format!("{LINK}?rev={REV}");
    assert_eq!(
        evaluate(json!({"type":"tarball","url":url,"narHash":hash,
            "lastModified":1700000000,"rev":REV,"revCount":8})),
        json!({"version":"1\n","source":{
            "lastModified":1700000000,"lastModifiedDate":"20231114221320",
            "narHash":hash,"rev":REV,"revCount":8,"shortRev":"0123456"}})
    );
    assert_eq!(
        evaluate(json!({"type":"tarball","url":LINK,"narHash":hash})),
        json!({"version":"1\n","source":{"narHash":hash}})
    );
}

// Nix 2.36.0 records the pins and the directory of a declared URL as attributes.
// Each of them has to be the locked one.
#[test]
fn declared_attributes_repeat_the_lock() {
    let encoded = HASH
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let other = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let commit = format!("https://github.com/demo/lib/archive/{REV}.tar.gz");
    let try_lock = |declared: &str, original: &Value, locked: &Value| {
        let flake = format!(
            r#"{{ inputs.lib = {{ {declared} flake = false; }}; outputs = {{ self, lib }}: {{}}; }}"#
        );
        reconcile(&flake, &lock(original.clone(), locked.clone())).map(drop)
    };
    for (kind, url) in [
        ("tarball", BRANCH),
        ("tarball", &*commit),
        ("tarball", "https://github.com/demo/lib/archive/v1.tar.gz"),
        ("file", "https://forge.example.org/data.json"),
        (
            "file",
            "https://raw.githubusercontent.com/demo/lib/main/data.json",
        ),
    ] {
        let mut options = vec![
            ("narHash", encoded.clone(), json!(HASH), json!(other)),
            ("lastModified", "7".into(), json!(7), json!(8)),
        ];
        if !url.starts_with("https://github.com/") {
            options.push(("rev", REV.into(), json!(REV), json!("1".repeat(40))));
            options.push(("revCount", "9".into(), json!(9), json!(8)));
        }
        if kind == "tarball" {
            options.push(("dir", "sub".into(), json!("sub"), json!("other")));
        }
        for (key, text, value, wrong) in options {
            let mut original = json!({"type":kind,"url":url});
            let mut locked = json!({"type":kind,"url":url,"narHash":HASH});
            let plain = (original.clone(), locked.clone());
            original[key] = value.clone();
            locked[key] = value.clone();
            let declared = format!(r#"url = "{url}?{key}={text}";"#);
            try_lock(&declared, &original, &locked)
                .unwrap_or_else(|err| panic!("{declared}: {err}"));
            let typed = format!(r#"type = "{kind}"; url = "{url}"; {key} = {value};"#);
            try_lock(&typed, &original, &locked).unwrap_or_else(|err| panic!("{typed}: {err}"));
            for (original, locked) in [
                // The lock lacks the attribute, or has another one.
                (&plain.0, &plain.1),
                (&plain.0, &locked),
                (
                    &{
                        let mut o = original.clone();
                        o[key] = wrong.clone();
                        o
                    },
                    &locked,
                ),
                (&original, &{
                    let mut l = locked.clone();
                    l[key] = wrong.clone();
                    l
                }),
            ] {
                for declared in [&declared, &typed] {
                    assert!(
                        try_lock(declared, original, locked).is_err(),
                        "{declared} {original} {locked}"
                    );
                }
            }
            // Nix reads the first one of two. Of two different pins, neither may be
            // dropped.
            let bad = wrong.to_string().replace('"', "");
            for (query, fine) in [
                (format!("{key}={text}&{key}={text}"), true),
                (
                    format!(
                        "{key}={text}&%{:02x}{}={text}",
                        key.as_bytes()[0],
                        &key[1..]
                    ),
                    true,
                ),
                (
                    format!("{key}={text}&{key}={bad}"),
                    !matches!(key, "narHash" | "rev"),
                ),
                (format!("{key}={bad}&{key}={text}"), false),
            ] {
                let declared = format!(r#"url = "{url}?{query}";"#);
                let result = try_lock(&declared, &original, &locked);
                assert_eq!(result.is_ok(), fine, "{declared}");
            }
            // The declaration lacks it or has another one.
            for declared in [
                format!(r#"url = "{url}";"#),
                format!(r#"type = "{kind}"; url = "{url}";"#),
                format!(r#"url = "{url}?{key}={bad}";"#),
                format!(r#"type = "{kind}"; url = "{url}"; {key} = {wrong};"#),
            ] {
                assert!(
                    try_lock(&declared, &original, &locked).is_err(),
                    "{declared}"
                );
            }
        }
        // Only a hash has several spellings.
        if kind == "tarball" {
            let (a, b) = (
                format!("sha256-{}A", "A".repeat(42)),
                format!("sha256-{}B", "A".repeat(42)),
            );
            let locked = json!({"type":kind,"url":url,"narHash":HASH,"dir":b});
            let original = json!({"type":kind,"url":url,"dir":b});
            let declared = |named: &str| format!(r#"url = "{url}?dir={named}"; dir = "{b}";"#);
            try_lock(&declared(&b), &original, &locked).unwrap();
            assert!(try_lock(&declared(&a), &original, &locked).is_err());
        }
        // An older jdix recorded a hash in a typed URL as an attribute.
        let typed = format!(r#"type = "{kind}"; url = "{url}?narHash={encoded}";"#);
        let original = json!({"type":kind,"url":url,"narHash":HASH});
        let locked = json!({"type":kind,"url":url,"narHash":HASH});
        try_lock(&typed, &original, &locked).unwrap();
        assert!(try_lock(&typed, &json!({"type":kind,"url":url}), &locked).is_err());
        let changed = json!({"type":kind,"url":url,"narHash":other});
        assert!(try_lock(&typed, &changed, &changed).is_err());
        // Two hashes, or two revisions, of one input have to agree.
        for (more, fine) in [(HASH, true), (other, false)] {
            for input in [
                format!(r#"{typed} narHash = "{more}";"#),
                format!(r#"url = "{url}?narHash={encoded}"; narHash = "{more}";"#),
            ] {
                let mut pins = [original.clone(), locked.clone()];
                pins[0]["narHash"] = json!(more);
                pins[1]["narHash"] = json!(more);
                let result = try_lock(&input, &pins[0], &pins[1]);
                assert_eq!(result.is_ok(), fine, "{input}");
            }
        }
    }
    // A URL beside a type stays whole, and its hash is the locked one.
    for (hash, fine) in [(&*encoded, true), (&other.replace('=', "%3D"), false)] {
        for (kind, base) in [
            ("tarball", BRANCH),
            ("file", "https://forge.example.org/data"),
        ] {
            let url = format!("{base}?narHash={hash}");
            let locked = json!({"type":kind,"url":url,"narHash":HASH});
            let declared = format!(r#"type = "{kind}"; url = "{url}";"#);
            let result = try_lock(&declared, &json!({"type":kind,"url":url}), &locked);
            assert_eq!(result.is_ok(), fine, "{declared}");
        }
    }
    // A link has no parameters of its own.
    assert!(check(BRANCH, BRANCH, locked(&format!("{LINK}?x=1"))).is_err());
    // A parameter for the server is part of the URL.
    let url = format!("{BRANCH}?x=1");
    check(
        &url,
        &url,
        json!({"type":"tarball","url":url,"narHash":HASH}),
    )
    .unwrap();
    for url in ["?x=1&x=1", "?x=1&", "?token=1", "?x=%25"] {
        let url = format!("{BRANCH}{url}");
        let pin = json!({"type":"tarball","url":url,"narHash":HASH});
        assert!(check(&url, &url, pin).is_err(), "{url}");
    }
}
