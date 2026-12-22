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
    // A lock that repeats the declared URL has no immutable link.
    assert!(check(BRANCH, BRANCH, locked(BRANCH)).is_err());
    assert!(check(BRANCH, BRANCH, locked(&format!("{BRANCH}?rev={REV}"))).is_err());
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
