use jdix_nix_eval::locked_inputs::{Forge, Location, fetch_pins, reconcile};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH: &str = "sha256-NB5oMeGIWt0KOJHHbV/SfRqHjI6D/OQWHUj80Iz8glA=";
const URL: &str =
    "https://github.com/demo/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";
const HUB: &str = "https://api.flakehub.com/f/pinned/DeterminateSystems/nixpkgs-weekly/0.1.123%2Brev-0123456789abcdef0123456789abcdef01234567/01a1e7ff-6305-7ad2-bb1f-9855526cb446/source.tar.gz";

fn accepts(original: Value, locked: Value) -> bool {
    let decl = original["url"]
        .as_str()
        .map(|url| format!(r#"inputs.nixpkgs.url = "{url}";"#))
        .unwrap_or_default();
    let flake = format!("{{ {decl} outputs = {{ self, nixpkgs }}: {{}}; }}");
    let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{"original":original,"locked":locked}}});
    reconcile(&flake, &lock.to_string()).is_ok()
}

#[test]
fn github_archives_require_an_exact_original_and_commit() {
    let original = |url: &str| json!({"type":"tarball","url":url});
    let locked = |url: &str| json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":0});
    assert!(accepts(original(URL), locked(URL)));
    assert!(!accepts(
        original(&URL.replace("demo", "other")),
        locked(URL)
    ));
    for url in [
        URL.replace("github.com", "github.com@other.org"),
        URL.replace("demo", ".."),
        URL.replace("lib", "../lib"),
        URL.replace(REV, &"0".repeat(40)),
        format!("{URL}?foo"),
    ] {
        assert!(!accepts(original(&url), locked(&url)), "{url}");
    }
}

#[test]
fn indirect_archive_checks_embedded_metadata() {
    let original = json!({"type":"indirect","id":"nixpkgs"});
    let locked = json!({"type":"tarball","url":HUB,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":123});
    assert!(accepts(original.clone(), locked.clone()));
    for (field, value) in [
        ("url", json!(HUB.replace("6305", "../."))),
        ("revCount", json!(124)),
        ("rev", json!("1".repeat(40))),
        ("submodules", json!(true)),
        ("lastModified", json!(-1)),
        ("narHash", json!("bad")),
    ] {
        let mut bad = locked.clone();
        bad[field] = value;
        assert!(!accepts(original.clone(), bad), "{field}");
    }
    assert!(!accepts(json!({"type":"indirect","id":"other"}), locked));
}

#[cfg(feature = "verified-sources")]
#[test]
fn cache_only_pins_require_a_nixpkgs_registry_entry() {
    let locked = json!({"type":"path","path":"/nix/store/mwh7s9s7dvpagmjyzjshi6b09lrny18z-source","narHash":HASH,"lastModified":0});
    let original = json!({"type":"indirect","id":"nixpkgs"});
    assert!(accepts(original.clone(), locked.clone()));
    // Without a `url`, the input `nixpkgs` declares the registry ID `nixpkgs`.
    for id in ["other", "nixpkgs-unstable"] {
        assert!(!accepts(json!({"type":"indirect","id":id}), locked.clone()));
    }
    let declares = |url: &str, original: Value| {
        let flake =
            format!(r#"{{ inputs.nixpkgs.url = "{url}"; outputs = {{ self, nixpkgs }}: {{}}; }}"#);
        let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{"original":original,"locked":locked}}}).to_string();
        let pins = fetch_pins(&lock).is_ok_and(|pins| {
            matches!(pins["src"].location, Location::CachedPath) && pins["src"].nar_hash == HASH
        });
        let graph = reconcile(&flake, &lock);
        // Both readers of the lock accept the same names.
        assert!(pins || graph.is_err(), "{url}");
        graph.is_ok()
    };
    for id in ["nixpkgs-unstable", "nixos-unstable", "nixos-unstable-small"] {
        let original = json!({"type":"indirect","id":id});
        assert!(declares(id, original.clone()), "{id}");
        assert!(declares(&format!("flake:{id}"), original.clone()), "{id}");
        // The declaration still has to name the locked ID.
        for url in [
            "nixpkgs",
            "nixpkgs/nixpkgs-unstable",
            "github:NixOS/nixpkgs",
        ] {
            assert!(!declares(url, original.clone()), "{id}: {url}");
        }
        assert!(
            !declares(id, json!({"type":"indirect","id":"nixpkgs"})),
            "{id}"
        );
        let mut pinned = original;
        pinned["ref"] = json!("master");
        assert!(!declares(&format!("{id}/master"), pinned), "{id}");
    }
    // Any other name could stand for any flake.
    for id in ["other", "nixpkgs-stable", "nixos-26.05", "Nixpkgs"] {
        assert!(!declares(id, json!({"type":"indirect","id":id})), "{id}");
    }
    for (field, value) in [
        ("rev", json!("0".repeat(40))),
        ("dir", json!("sub")),
        ("lastModified", json!(-1)),
        (
            "narHash",
            json!("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ),
    ] {
        let mut bad = locked.clone();
        bad[field] = value;
        assert!(!accepts(original.clone(), bad), "{field}");
    }
}

#[test]
fn flakehub_releases_match_their_declared_version_range() {
    // Lock shapes Nix 2.36 writes for FlakeHub inputs. The version range
    // in the original resolved to the locked release once, as in Nix.
    let crane = "https://api.flakehub.com/f/pinned/ipetkov/crane/0.24.0/01a024fa-8efd-7f73-ab14-d020d0f08bde/source.tar.gz";
    let compat = format!(
        "https://api.flakehub.com/f/pinned/edolstra/flake-compat/1.1.0/01948eb7-9cba-704f-bbf3-3fa956735b52/source.tar.gz?rev={REV}&revCount=69"
    );
    let fenix = format!(
        "https://api.flakehub.com/f/pinned/nix-community/fenix/0.1.2184%2Brev-{REV}/019550c8-7792-7766-8dd2-80fad5595f70/source.tar.gz"
    );
    let original = |url: &str| json!({"type":"tarball","url":url});
    let locked = |url: &str| json!({"type":"tarball","url":url,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":69});
    for (declared, url) in [
        ("https://flakehub.com/f/ipetkov/crane/0", crane),
        (
            "https://flakehub.com/f/edolstra/flake-compat/1.tar.gz",
            &compat,
        ),
        ("https://flakehub.com/f/nix-community/fenix/0.1", &fenix),
        ("https://flakehub.com/f/nix-community/fenix/*", &fenix),
        ("https://flakehub.com/f/ipetkov/crane/=0.24.0", crane),
        ("https://flakehub.com/f/ipetkov/crane/~0.24", crane),
        ("https://flakehub.com/f/ipetkov/crane/^0.24", crane),
    ] {
        assert!(accepts(original(declared), locked(url)), "{url}");
    }
    // The versioned key omits the query, which rev and revCount record.
    let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{
        "original":original("https://flakehub.com/f/edolstra/flake-compat/1.tar.gz"),
        "locked":locked(&compat)}}});
    let flake = r#"{ inputs.nixpkgs.url = "https://flakehub.com/f/edolstra/flake-compat/1.tar.gz"; outputs = { self, nixpkgs }: {}; }"#;
    let graph = reconcile(flake, &lock.to_string()).unwrap();
    let pin = graph.nodes["src"].source.as_ref().unwrap();
    assert_eq!(
        (pin.owner.as_str(), pin.repo.as_str(), pin.rev_count),
        (
            "edolstra",
            "flake-compat/1.1.0/01948eb7-9cba-704f-bbf3-3fa956735b52/source.tar.gz",
            Some(69)
        )
    );
    for declared in [
        "https://flakehub.com/f/other/crane/0",
        "https://flakehub.com/f/ipetkov/other/0",
        "https://flakehub.com/f/ipetkov/crane/0/x",
        "https://flakehub.com/f/ipetkov/crane/",
        "https://flakehub.com/f/ipetkov/crane/0?x=1",
        "https://api.flakehub.com/f/ipetkov/crane/0",
    ] {
        assert!(!accepts(original(declared), locked(crane)), "{declared}");
    }
    let declared = "https://flakehub.com/f/ipetkov/crane/0";
    for url in [
        crane.replace("0.24.0", &format!("0.24.0%2Brev-{}", "1".repeat(40))),
        crane.replace("0.24.0", "0.24.0%2F"),
        crane.replace("0.24.0", "."),
        crane.replace("0.24.0", ".."),
        crane.replace("0.24.0", "0..24"),
        crane.replace("0.24.0", "0.24."),
        crane.replace("0.24.0", "v0.24.0"),
        crane.replace("ipetkov", "ip%2Fetkov"),
        crane.replace("8efd", "../."),
        crane.replace("source.tar.gz", "other.tar.gz"),
        format!("{crane}/extra"),
        format!("{crane}?rev={REV}&revCount=70"),
        format!("{crane}?rev={}&revCount=69", "1".repeat(40)),
        format!("{crane}?foo"),
    ] {
        assert!(!accepts(original(declared), locked(&url)), "{url}");
    }
    // Only FlakeHub's weekly nixpkgs answers a bare `nixpkgs`.
    assert!(!accepts(
        json!({"type":"indirect","id":"nixpkgs"}),
        locked(crane)
    ));
    let weekly = HUB.replace("0.1.123", "0.1.69");
    assert!(accepts(
        json!({"type":"indirect","id":"nixpkgs"}),
        locked(&weekly)
    ));
}

// Nix 2.36.0 reads a plain URL as a tarball if its path names an archive.
// For any other path the declared flag chooses a tarball or a file, so
// changing it there selects another source and needs a new lock.
#[test]
fn the_declared_flake_flag_selects_the_type_of_a_plain_url() {
    let raw = format!("https://raw.githubusercontent.com/demo/repo/{REV}/data.json");
    let range = "https://flakehub.com/f/ipetkov/crane/0";
    let crane = "https://api.flakehub.com/f/pinned/ipetkov/crane/0.24.0/01a024fa-8efd-7f73-ab14-d020d0f08bde/source.tar.gz";
    let release = json!({"type":"tarball","url":crane,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":69});
    let tarball =
        |url: &str, locked: Value| json!({"original":{"type":"tarball","url":url},"locked":locked});
    let archive = tarball(URL, json!({"type":"tarball","url":URL,"narHash":HASH}));
    let named = format!("{range}.tar.gz");
    let file = json!({"flake":false,"original":{"type":"file","url":raw},"locked":{"type":"file","url":raw,"narHash":HASH}});
    let accepts = |mut node: Value, url: &str, declared: &str, locked: bool| {
        if !locked {
            node["flake"] = json!(false);
        }
        let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"data":"src"}},"src":node}});
        let flake = format!(
            r#"{{ inputs.data = {{ url = "{url}"; {declared} }}; outputs = {{ self, data }}: {{}}; }}"#
        );
        reconcile(&flake, &lock.to_string()).is_ok()
    };
    for (declared, is_flake) in [
        ("", true),
        ("flake = true;", true),
        ("flake = false;", false),
    ] {
        for locked in [true, false] {
            assert!(accepts(archive.clone(), URL, declared, locked));
            let node = tarball(&named, release.clone());
            assert!(accepts(node, &named, declared, locked));
            let node = tarball(range, release.clone());
            assert_eq!(accepts(node, range, declared, locked), is_flake);
        }
        assert_eq!(accepts(file.clone(), &raw, declared, false), !is_flake);
        // An explicit scheme leaves the flag nothing to choose.
        let explicit = format!("file+{raw}");
        assert!(accepts(file.clone(), &explicit, declared, false));
        // A query is not part of the path. The lock would have to record it,
        // and neither type may stand in for the other.
        for query in ["?dir=sub", "?a=b.tar.gz", "?a=b.json"] {
            for locked in [true, false] {
                let queried = format!("{URL}{query}");
                assert!(!accepts(archive.clone(), &queried, declared, locked));
                let mut node = file.clone();
                node["original"]["url"] = json!(queried);
                node["locked"]["url"] = json!(queried);
                // The fixture is locked with `flake = false`. Cover a file
                // locked as a flake too, with the flag omitted or spelled out.
                assert!(!accepts(node.clone(), &queried, declared, locked));
                for flag in [None, Some(true)] {
                    match flag {
                        Some(flag) => node["flake"] = json!(flag),
                        None => drop(node.as_object_mut().unwrap().remove("flake")),
                    }
                    assert!(!accepts(node.clone(), &queried, declared, true));
                }
            }
            let queried = format!("{raw}{query}");
            assert!(!accepts(file.clone(), &queried, declared, false));
        }
    }
}

#[test]
fn flakehub_ranges_compare_decoded_operators() {
    // Nix locks keep the spelling of the declaration that created them, and
    // Nix reads `*` and `%2A` as the same declaration.
    let pinned = format!(
        "https://api.flakehub.com/f/pinned/org/lib/0.1.16%2Brev-{REV}/019550c8-7792-7766-8dd2-80fad5595f70/source.tar.gz"
    );
    let matches = |declared: &str, original: &str| {
        let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"lib":"src"}},"src":{
            "original":{"type":"tarball","url":format!("https://flakehub.com/f/{original}")},
            "locked":{"type":"tarball","url":pinned,"narHash":HASH,"lastModified":0,"rev":REV,"revCount":69}}}});
        let flake = format!(
            r#"{{ inputs.lib.url = "https://flakehub.com/f/{declared}"; outputs = {{ self, lib }}: {{}}; }}"#
        );
        reconcile(&flake, &lock.to_string()).is_ok()
    };
    for (declared, original) in [
        ("org/lib/*", "org/lib/%2A"),
        ("org/lib/%2A", "org/lib/%2A"),
        ("org/lib/%2a", "org/lib/*"),
        ("org/lib/0.1.*.tar.gz", "org/lib/0.1.%2A.tar.gz"),
        ("org/lib/~0.1", "org/lib/%7E0.1"),
        ("org/lib/=0.1.16", "org/lib/%3D0.1.16"),
        ("org/lib/0.1.16+x", "org/lib/0.1.16%2Bx"),
        ("org/lib/%5E0.1", "org/lib/%5e0.1"),
    ] {
        assert!(matches(declared, original), "{declared} {original}");
    }
    for (declared, original) in [
        // Another range, project or organization.
        ("org/lib/0.1", "org/lib/%2A"),
        ("org/lib/0.1.*", "org/lib/%2A"),
        ("org/lib/*", "org/lib/%2A.tar.gz"),
        ("org/lib/%7E0.1", "org/lib/%3D0.1"),
        ("org/other/*", "org/lib/%2A"),
        ("other/lib/*", "org/lib/%2A"),
        ("org/other/%2A", "org/other/%2A"),
        ("other/lib/%2A", "other/lib/%2A"),
        // Nix does not read a literal caret as an encoded one.
        ("org/lib/^0.1", "org/lib/%5E0.1"),
        ("org/lib/%5E0.1", "org/lib/^0.1"),
        // Encoded separators, dots, escapes and incomplete escapes.
        ("org/lib/0%2F1", "org/lib/0%2F1"),
        ("org/lib/%2E%2E", "org/lib/%2E%2E"),
        ("org/lib/0%3Fx", "org/lib/0%3Fx"),
        ("org/lib/%252A", "org/lib/%252A"),
        ("org/lib/%2", "org/lib/%2"),
        ("org/lib/%", "org/lib/%"),
        ("org/lib/%é", "org/lib/%é"),
        ("org/lib%2A", "org/lib%2A"),
        ("org%2Flib/*", "org/lib/*"),
    ] {
        assert!(!matches(declared, original), "{declared} {original}");
    }
}

#[test]
fn github_archives_allow_omitted_last_modified() {
    let original = json!({"type":"tarball","url":URL});
    let locked = json!({"type":"tarball","url":URL,"narHash":HASH});
    let lock = json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"nixpkgs":"src"}},"src":{"original":original,"locked":locked}}});
    let flake =
        format!(r#"{{ inputs.nixpkgs.url = "{URL}"; outputs = {{ self, nixpkgs }}: {{}}; }}"#);
    let text = lock.to_string();
    let graph = reconcile(&flake, &text).unwrap();
    let pin = graph.nodes["src"].source.as_ref().unwrap();
    assert_eq!(pin.forge, Forge::GithubTarball);
    assert_eq!(pin.last_modified, None);
    assert_eq!(
        fetch_pins(&text).unwrap()["src"].location,
        Location::Tarball { url: URL.into() }
    );

    // Extra fields, missing narHash, or invalid lastModified must still be rejected.
    for bad_locked in [
        json!({"type":"tarball","url":URL}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"dir":"sub"}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"rev":REV}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"lastModified":-1}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"lastModified":null}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"lastModified":u64::MAX}),
        json!({"type":"tarball","url":URL,"narHash":HASH,"lastModified":0,"dir":"sub"}),
    ] {
        assert!(!accepts(json!({"type":"tarball","url":URL}), bad_locked));
    }
}

#[cfg(feature = "verified-sources")]
#[test]
fn github_archive_without_last_modified_omits_modified_fields_from_source_info() {
    use jdix_nix_eval::Output;
    use jdix_nix_eval::verified::{Attribute, AttributeRequest, SourceOptions, evaluate_attribute};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::collections::BTreeMap;

    let input_nar = nar_from_files([(
        "flake.nix",
        b"{ outputs = { self }: {}; }\n".as_slice(),
        false,
    )])
    .unwrap();
    let input_hash = nar_hash(&input_nar);
    let input_source = LargeSource::verify(&input_nar, &input_hash).unwrap();

    let lock_text = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "lib": "src" } },
            "src": {
                "original": { "type": "tarball", "url": URL },
                "locked": { "type": "tarball", "url": URL, "narHash": input_hash }
            }
        }
    })
    .to_string();
    let root_flake = format!(
        r#"{{
          inputs.lib.url = "{URL}";
          outputs = {{ self, lib }}: {{
            info = {{
              hasRev = lib.sourceInfo ? rev;
              hasShortRev = lib.sourceInfo ? shortRev;
              hasLastModified = lib.sourceInfo ? lastModified;
              hasLastModifiedDate = lib.sourceInfo ? lastModifiedDate;
              narHash = lib.sourceInfo.narHash;
            }};
          }};
        }}"#
    );
    let root_nar = nar_from_files([
        ("flake.nix", root_flake.as_bytes(), false),
        ("flake.lock", lock_text.as_bytes(), false),
    ])
    .unwrap();
    let root_hash = nar_hash(&root_nar);
    let root_source = LargeSource::verify(&root_nar, &root_hash).unwrap();

    let inputs = BTreeMap::from([("src".to_owned(), &input_source)]);
    let mut request = AttributeRequest::new(Attribute::Fragment(".info"));
    request.output = Output::Json;
    let evaluated = evaluate_attribute(
        &lock_text,
        &root_source,
        "",
        &inputs,
        "x86_64-linux",
        request,
        SourceOptions::default(),
    )
    .unwrap();
    let rendered: Value = serde_json::from_str(&evaluated.value.to_json().unwrap()).unwrap();
    assert_eq!(
        rendered,
        json!({
            "hasRev": false,
            "hasShortRev": false,
            "hasLastModified": false,
            "hasLastModifiedDate": false,
            "narHash": input_hash,
        })
    );
}

#[test]
fn raw_githubusercontent_json_files_require_strict_pins() {
    let raw_url = format!("https://raw.githubusercontent.com/demo/repo/{REV}/nested/data.json");
    let file_lock = |url: &str| {
        json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "data": "src" } },
                "src": {
                    "flake": false,
                    "original": { "type": "file", "url": url },
                    "locked": { "type": "file", "url": url, "narHash": HASH }
                }
            }
        })
    };
    let text = file_lock(&raw_url).to_string();
    for prefix in ["", "file+"] {
        let flake = format!(
            r#"{{ inputs.data = {{ url = "{prefix}{raw_url}"; flake = false; }}; outputs = {{ self, data }}: {{}}; }}"#
        );
        let graph = reconcile(&flake, &text).unwrap();
        let pin = graph.nodes["src"].source.as_ref().unwrap();
        assert_eq!(pin.forge, Forge::GithubFile);
        assert_eq!(pin.owner, "demo");
        assert_eq!(pin.repo, format!("repo/{REV}/nested/data.json"));
        assert_eq!(pin.rev, "");
        assert_eq!(pin.last_modified, None);
    }
    assert_eq!(
        fetch_pins(&text).unwrap()["src"].location,
        Location::File {
            url: raw_url.clone()
        }
    );

    for bad_url in [
        raw_url.replace("demo", "../demo"),
        raw_url.replace(
            "raw.githubusercontent.com",
            "raw.githubusercontent.com@other.org",
        ),
        raw_url.replace("nested", ".."),
        raw_url.replace("nested", "."),
        raw_url.replace("nested", "%2e%2e"),
        raw_url.replace("data.json", "a+b.json"),
        format!("{raw_url}?token=1.json"),
        format!("{raw_url}#frag.json"),
    ] {
        let flake = format!(
            r#"{{ inputs.data = {{ url = "{bad_url}"; flake = false; }}; outputs = {{ self, data }}: {{}}; }}"#
        );
        let bad_text = file_lock(&bad_url).to_string();
        assert!(reconcile(&flake, &bad_text).is_err(), "{bad_url}");
        assert!(fetch_pins(&bad_text).is_err(), "{bad_url}");
    }

    // Any file name, but an archive's needs `file+`, or Nix would unpack it.
    let html = raw_url.replace("data.json", "langref.html.in");
    let tar = raw_url.replace("data.json", "data.tar.gz");
    let short = html
        .replace("raw.githubusercontent.com", "github.com")
        .replace(REV, "raw/abcdef1");
    for (url, prefix, accepted) in [
        (&html, "", true),
        (&html, "file+", true),
        (&short, "", true),
        (&tar, "file+", true),
        (&tar, "", false),
    ] {
        let flake = format!(
            r#"{{ inputs.data = {{ url = "{prefix}{url}"; flake = false; }}; outputs = {{ self, data }}: {{}}; }}"#
        );
        let result = reconcile(&flake, &file_lock(url).to_string());
        assert_eq!(result.is_ok(), accepted, "{prefix}{url}");
    }

    // Anything but a full commit here is no commit to jdix.
    for other in [
        "abcdef1",
        &REV.to_uppercase(),
        &"0".repeat(40),
        "main",
        "refs/heads/main",
    ] {
        let url = raw_url.replace(REV, other);
        let flake = format!(
            r#"{{ inputs.data = {{ url = "{url}"; flake = false; }}; outputs = {{ self, data }}: {{}}; }}"#
        );
        let graph = reconcile(&flake, &file_lock(&url).to_string()).unwrap();
        let pin = graph.nodes["src"].source.as_ref().unwrap();
        assert_eq!((pin.forge, pin.repo.as_str()), (Forge::File, url.as_str()));
        assert_eq!((pin.owner.as_str(), pin.rev.as_str()), ("", ""));
        // The declared branch must be the locked one.
        let moved = file_lock(&url.replace(other, "next")).to_string();
        assert!(reconcile(&flake, &moved).is_err(), "{url}");
    }

    // Mismatched original vs locked URL or flake = true must fail.
    let mut mismatch = file_lock(&raw_url);
    mismatch["nodes"]["src"]["original"]["url"] = json!(format!(
        "https://github.com/demo/repo/raw/{REV}/nested/data.json"
    ));
    let flake = format!(
        r#"{{ inputs.data = {{ url = "{raw_url}"; flake = false; }}; outputs = {{ self, data }}: {{}}; }}"#
    );
    assert!(reconcile(&flake, &mismatch.to_string()).is_err());

    let mut as_flake = file_lock(&raw_url);
    as_flake["nodes"]["src"]["flake"] = json!(true);
    let flake_true =
        format!(r#"{{ inputs.data.url = "{raw_url}"; outputs = {{ self, data }}: {{}}; }}"#);
    assert!(reconcile(&flake_true, &as_flake.to_string()).is_err());
}

#[test]
fn files_at_other_https_urls_are_pinned_by_their_hash_alone() {
    const URL: &str = "https://www.example.org/releases/active";
    let lock = |url: &str| {
        json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "data": "src" } },
                "src": {
                    "flake": false,
                    "original": { "type": "file", "url": url },
                    "locked": { "type": "file", "url": url, "narHash": HASH }
                }
            }
        })
    };
    let flake = |url: &str, rest: &str| {
        format!(
            r#"{{ inputs.data = {{ url = "{url}"; {rest} }}; outputs = {{ self, data }}: {{}}; }}"#
        )
    };
    let archive = "https://example.org/data.tar.gz";
    for (url, prefix, accepted) in [
        (URL, "", true),
        (URL, "file+", true),
        (URL, "tarball+", false),
        ("https://example.org/v1.2/data.json", "", true),
        // Nix 2.36.0 locks these characters unchanged.
        ("https://example.org/~user/a~b/c:d/e@f", "", true),
        // And these escapes, in upper case only.
        ("https://example.org/c%2B%2B/a%20b%2C%28c%29%2Fd", "", true),
        ("https://example.org/data?a=x%2By%20%5Bz%5D", "", true),
        // The hash pins a file on a branch too, though the branch can move.
        (
            "https://raw.githubusercontent.com/demo/repo/refs/heads/main/hosts/list.txt",
            "",
            true,
        ),
        (
            "https://raw.githubusercontent.com/demo/repo/main/data.json",
            "file+",
            true,
        ),
        ("https://github.com/demo/repo/raw/main/data.json", "", true),
        // The server gets the query, and the hash pins what it answers.
        ("https://example.org/blob/raw?file=list.txt", "", true),
        (
            "https://example.org/raw?B=1&a=x/y:z@~&a-b=&a.b=2",
            "file+",
            true,
        ),
        // Only the path makes an archive.
        ("https://example.org/raw?file=x.tar.gz", "", true),
        ("https://example.org/data.tar.gz?file=x", "file+", true),
        ("https://example.org/data.tar.gz?file=x", "", false),
        // Nix records an archive URL as a tarball unless it has a prefix.
        (archive, "file+", true),
        (archive, "", false),
    ] {
        let text = lock(url).to_string();
        let result = reconcile(&flake(&format!("{prefix}{url}"), "flake = false;"), &text);
        assert_eq!(result.is_ok(), accepted, "{prefix}{url}");
        let Ok(graph) = result else { continue };
        let pin = graph.nodes["src"].source.as_ref().unwrap();
        assert_eq!((pin.forge, pin.repo.as_str()), (Forge::File, url));
        assert_eq!((pin.owner.as_str(), pin.rev.as_str()), ("", ""));
        assert_eq!(pin.last_modified, None);
        let location = Location::File { url: url.into() };
        assert_eq!(fetch_pins(&text).unwrap()["src"].location, location);
    }

    for url in [
        "http://www.example.org/releases/active",
        "https://user@www.example.org/releases/active",
        "https://user:secret@www.example.org/releases/active",
        "https://www.example.org:8443/releases/active",
        "https://www.example.org",
        "https://www.example.org/",
        "https:///releases/active",
        "https://www.example.org/releases/../active",
        "https://www.example.org/releases//active",
        "https://www.example.org/%2e%2e/active",
        // Nix locks these in another spelling.
        "https://www.example.org/releases/a+b",
        "https://www.example.org/releases/a%2bb",
        "https://www.example.org/releases/a%7Eb",
        // A server can read these in more than one way.
        "https://www.example.org/releases/a%252Fb",
        "https://www.example.org/releases/a%5Cb",
        "https://www.example.org/releases/a%0Ab",
        "https://www.example.org/releases/..%2Factive",
        "https://www.example.org/releases/x%2F%2Factive",
        "https://www.example.org/releases/a b",
        "https://www.example.org/releases/a=b",
        "https://www.example.org/releases/./active",
        // Nix drops or rewrites these queries when it locks the input.
        "https://www.example.org/releases/active?",
        "https://www.example.org/releases/active?version",
        "https://www.example.org/releases/active?=8",
        "https://www.example.org/releases/active?b=1&a=2",
        "https://www.example.org/releases/active?a=1&a=2",
        "https://www.example.org/releases/active?a=1&",
        "https://www.example.org/releases/active?a=x+y",
        "https://www.example.org/releases/active?a=x%2by",
        "https://www.example.org/releases/active?a=x%25y",
        "https://www.example.org/releases/active?a=x%26b%0A",
        // It reads these options itself.
        "https://www.example.org/releases/active?dir=x",
        "https://www.example.org/releases/active?lastModified=1",
        "https://www.example.org/releases/active?name=x",
        "https://www.example.org/releases/active?narHash=x",
        "https://www.example.org/releases/active?a=1&rev=0123456789012345678901234567890123456789",
        "https://www.example.org/releases/active?revCount=1",
        "https://www.example.org/releases/active?unpack=1",
        "https://www.example.org/releases/active?url=x",
        // No secrets.
        "https://www.example.org/releases/active?token=x",
        "https://www.example.org/releases/active?X-Amz-Signature=x",
        "https://www.example.org/releases/active?api_key=x",
        "https://www.example.org/releases/active#top",
        "file:///releases/active",
        "/releases/active",
    ] {
        let text = lock(url).to_string();
        assert!(
            reconcile(&flake(url, "flake = false;"), &text).is_err(),
            "{url}"
        );
        assert!(fetch_pins(&text).is_err(), "{url}");
    }

    // The declaration and both halves of the lock must agree.
    let query = format!("{URL}?file=a");
    let text = lock(&query).to_string();
    for other in [
        URL.into(),
        query.replace("=a", "=b"),
        format!("{query}&g=1"),
    ] {
        assert!(reconcile(&flake(&other, "flake = false;"), &text).is_err());
    }
    let text = lock(URL).to_string();
    let other = "https://www.example.org/releases/old";
    assert!(reconcile(&flake(other, "flake = false;"), &text).is_err());
    assert!(reconcile(&flake(URL, ""), &text).is_err());
    for (side, key, value) in [
        ("original", "url", json!(other)),
        ("original", "type", json!("tarball")),
        ("original", "narHash", json!(HASH)),
        ("locked", "url", json!(other)),
        ("locked", "narHash", json!("sha256-AAAA")),
        ("locked", "narHash", json!(null)),
        ("locked", "name", json!("other")),
    ] {
        let mut changed = lock(URL);
        changed["nodes"]["src"][side][key] = value;
        let result = reconcile(&flake(URL, "flake = false;"), &changed.to_string());
        assert!(result.is_err(), "{side} {key}");
    }
    let mut as_flake = lock(URL);
    as_flake["nodes"]["src"]["flake"] = json!(true);
    assert!(reconcile(&flake(URL, ""), &as_flake.to_string()).is_err());
}

#[test]
fn a_declared_type_and_url_must_both_equal_the_original() {
    let file = format!("https://raw.githubusercontent.com/demo/repo/{REV}/nested/data.json");
    for (kind, url, other_kind) in [("file", file.as_str(), "tarball"), ("tarball", URL, "file")] {
        let text = json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "data": "src" } },
                "src": {
                    "flake": false,
                    "original": { "type": kind, "url": url },
                    "locked": { "type": kind, "url": url, "narHash": HASH }
                }
            }
        })
        .to_string();
        let check = |fields: &str| {
            reconcile(
                &format!("{{ inputs.data = {{ {fields} }}; outputs = {{ self, data }}: {{ }}; }}"),
                &text,
            )
        };
        let expected = check(&format!(r#"url = "{url}"; flake = false;"#)).unwrap();
        for fields in [
            format!(r#"type = "{kind}"; url = "{url}"; flake = false;"#),
            format!(r#"flake = false; url = "{url}"; type = "{kind}";"#),
        ] {
            assert_eq!(check(&fields).unwrap(), expected, "{fields}");
        }
        for fields in [
            format!(r#"type = "{other_kind}"; url = "{url}"; flake = false;"#),
            format!(r#"type = "git"; url = "{url}"; flake = false;"#),
            format!(r#"type = "path"; url = "{url}"; flake = false;"#),
            format!(r#"type = ""; url = "{url}"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "{kind}+{url}"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "{url}?x=1"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "file:///etc/passwd"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "{url}"; narHash = "{HASH}"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "{url}"; name = "data"; flake = false;"#),
            format!(r#"type = "{kind}"; url = "{url}"; follows = "data"; flake = false;"#),
            format!(r#"type = throw "x"; url = "{url}"; flake = false;"#),
            format!(r#"type = "{kind}"; flake = false;"#),
        ] {
            assert!(check(&fields).is_err(), "{fields}");
        }
    }
}
