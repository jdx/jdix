use jdix_nix_eval::locked_inputs::{
    Forge, Location, fetch_pins, nixos_release_path, reconcile, resolve,
};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const STABLE: &str = "https://channels.nixos.org/nixos-25.05/nixexprs.tar.xz";
const ARCHIVE: &str =
    "https://releases.nixos.org/nixos/25.05/nixos-25.05.813814.0123456789ab/nixexprs.tar.xz";
const CHANNEL: &str = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";
const RELEASE: &str =
    "https://releases.nixos.org/nixos/unstable/nixos-26.11pre1234.0123456789ab/nixexprs.tar.xz";

fn lock(channel: &str, release: &str) -> Value {
    json!({"version":7,"root":"root","nodes":{
        "root":{"inputs":{"pkgs":"source"}},
        "source":{
            "original":{"type":"tarball","url":channel},
            "locked":{"type":"tarball","url":release,"rev":REV,"lastModified":123,
                "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}
        }
    }})
}

fn flake(url: &str) -> String {
    format!(r#"{{ inputs.pkgs.url = "{url}"; outputs = {{ self, pkgs }}: {{}}; }}"#)
}

#[test]
fn channel_declarations_match_only_the_corresponding_release() {
    let nixpkgs = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
    let release =
        "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1234.0123456789ab/nixexprs.tar.zst";
    for (channel, url) in [
        (CHANNEL, RELEASE),
        (nixpkgs, release),
        (STABLE, ARCHIVE),
        (
            "https://channels.nixos.org/nixos-26.11/nixexprs.tar.zst",
            "https://releases.nixos.org/nixos/26.11/nixos-26.11.1234.0123456789ab/nixexprs.tar.zst",
        ),
        (
            "https://channels.nixos.org/nixos-26.11/nixexprs.tar.zst",
            "https://releases.nixos.org/nixos/26.11/nixos-26.11beta285.0123456789ab/nixexprs.tar.zst",
        ),
        (
            "https://channels.nixos.org/nixos-unstable-small/nixexprs.tar.xz",
            "https://releases.nixos.org/nixos/unstable-small/nixos-26.05pre982961.0123456789ab/nixexprs.tar.xz",
        ),
        // The archive of a small stable channel has the name of the series.
        (
            "https://channels.nixos.org/nixos-25.05-small/nixexprs.tar.xz",
            "https://releases.nixos.org/nixos/25.05-small/nixos-25.05.813814.0123456789ab/nixexprs.tar.xz",
        ),
        (
            "https://channels.nixos.org/nixpkgs-25.05-darwin/nixexprs.tar.xz",
            "https://releases.nixos.org/nixpkgs/25.05-darwin/nixpkgs-darwin-25.05pre813816.0123456789ab/nixexprs.tar.xz",
        ),
        // The older spelling redirects to the same channel.
        (
            "https://nixos.org/channels/nixpkgs-unstable/nixexprs.tar.xz",
            "https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1133810.0123456789ab/nixexprs.tar.xz",
        ),
    ] {
        let text = lock(channel, url).to_string();
        let graph = reconcile(&flake(channel), &text).unwrap();
        let pin = graph.nodes["source"].source.as_ref().unwrap();
        assert_eq!(pin.forge, Forge::NixosReleases);
        assert_eq!(format!("https://releases.nixos.org/{}", pin.repo), url);
        assert_eq!(nixos_release_path(url), Some(pin.repo.as_str()));
        assert_eq!(nixos_release_path(channel), None);
        assert_eq!(pin.rev, REV);
        assert_eq!(pin.last_modified, Some(123));
        assert_eq!(
            fetch_pins(&text).unwrap()["source"].location,
            Location::Tarball { url: url.into() }
        );
        assert!(reconcile(&flake(url), &text).is_err());
    }
    for wrong in [
        nixpkgs.to_string(),
        CHANNEL.replace(".xz", ".zst"),
        CHANNEL.replace("channels.", "other."),
        CHANNEL.replace("channels.nixos.org", "nixos.org/channel"),
        CHANNEL.replace("unstable", "unstable-small"),
    ] {
        assert!(reconcile(&flake(&wrong), &lock(&wrong, RELEASE).to_string()).is_err());
    }
}

#[test]
fn a_release_query_can_only_repeat_the_locked_revision_and_time() {
    let query = format!("?lastModified=123&rev={REV}");
    let nixpkgs = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
    let release =
        "https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1234.0123456789ab/nixexprs.tar.zst";
    for (channel, url) in [(nixpkgs, release), (CHANNEL, RELEASE), (STABLE, ARCHIVE)] {
        let plain = reconcile(&flake(channel), &lock(channel, url).to_string()).unwrap();
        let data = lock(channel, &format!("{url}{query}"));
        let text = data.to_string();
        assert_eq!(reconcile(&flake(channel), &text).unwrap(), plain);
        // The lock alone gives the archive key, without the query.
        assert_eq!(nixos_release_path(&format!("{url}{query}")), None);
        let graph = resolve(&text).unwrap();
        let source = graph.nodes["source"].source.as_ref().unwrap();
        assert_eq!(source.forge, Forge::NixosReleases);
        assert_eq!(nixos_release_path(url), Some(source.repo.as_str()));
        // Like Nix, fetch the URL that the lock records.
        assert_eq!(
            fetch_pins(&text).unwrap()["source"].location,
            Location::Tarball {
                url: format!("{url}{query}")
            }
        );
        for (key, value) in [
            ("lastModified", json!(124)),
            ("rev", json!(format!("0123456789ab{}", "0".repeat(28)))),
            ("narHash", json!("sha256-bad")),
        ] {
            let mut bad = data.clone();
            bad["nodes"]["source"]["locked"][key] = value;
            assert!(
                reconcile(&flake(channel), &bad.to_string()).is_err(),
                "{key}"
            );
        }
        for key in ["lastModified", "rev"] {
            let mut bad = data.clone();
            bad["nodes"]["source"]["locked"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            assert!(
                reconcile(&flake(channel), &bad.to_string()).is_err(),
                "{key}"
            );
        }
    }
    for bad in [
        "?".to_string(),
        "?lastModified=123".into(),
        format!("?rev={REV}"),
        format!("?rev={REV}&lastModified=123"),
        format!("?lastModified=0123&rev={REV}"),
        format!("{query}&"),
        format!("{query}&dir=lib"),
        format!("{query}{query}"),
        format!("{query}#frag"),
        query.replace("0123456789ab", "0123456789AB"),
        query.replace("&rev", "&%72ev"),
    ] {
        let url = format!("{RELEASE}{bad}");
        assert!(
            reconcile(&flake(CHANNEL), &lock(CHANNEL, &url).to_string()).is_err(),
            "{bad}"
        );
    }
    // The length limit counts the query.
    for (length, accepted) in [(4096, true), (4097, false)] {
        let build = "1".repeat(length - release.len() - query.len() + "1234".len());
        let url = release.replace("pre1234", &format!("pre{build}")) + &query;
        assert_eq!(url.len(), length);
        let text = lock(nixpkgs, &url).to_string();
        assert_eq!(reconcile(&flake(nixpkgs), &text).is_ok(), accepted);
        assert_eq!(fetch_pins(&text).is_ok(), accepted);
    }
}

#[test]
fn a_small_stable_channel_is_distinct_from_the_full_one() {
    let small = STABLE.replace("25.05", "25.05-small");
    let archive = ARCHIVE.replace("25.05/", "25.05-small/");
    let check = |channel: &str, url: &str| {
        reconcile(&flake(channel), &lock(channel, url).to_string()).is_ok()
    };
    assert!(check(&small, &archive));
    assert!(!check(STABLE, &archive));
    assert!(!check(&small, ARCHIVE));
    assert!(!check(&small.replace("25.05", "25.11"), &archive));
}

#[test]
fn a_darwin_release_repeats_the_series_of_its_channel() {
    let channel = "https://channels.nixos.org/nixpkgs-25.05-darwin/nixexprs.tar.xz";
    let release = "https://releases.nixos.org/nixpkgs/25.05-darwin/nixpkgs-darwin-25.05pre813816.0123456789ab/nixexprs.tar.xz";
    assert!(nixos_release_path(release).is_some());
    for bad in [
        release.replace("25.05-darwin/", "25.11-darwin/"),
        release.replace("25.05-darwin/", "25.05/"),
        release.replace("25.05-darwin/", "25.05-small/"),
        release.replace("25.05-darwin/", ""),
        release.replace("nixpkgs-darwin-", "nixpkgs-"),
        release.replace("nixpkgs/", "nixos/"),
        release.replace("pre", "."),
        release.replace("pre", "beta"),
        release.replace("25.05", "25.06"),
    ] {
        assert_eq!(nixos_release_path(&bad), None, "{bad}");
    }
    let text = lock(channel, release).to_string();
    reconcile(&flake(channel), &text).unwrap();
    for other in [
        channel.replace("25.05", "25.11"),
        channel.replace("25.05-darwin", "unstable"),
        STABLE.into(),
    ] {
        let text = lock(&other, release).to_string();
        assert!(reconcile(&flake(&other), &text).is_err(), "{other}");
    }
}

#[test]
fn an_indirect_nixpkgs_channel_must_match_the_lock() {
    let mut data = lock(CHANNEL, &RELEASE.replace(".xz", ".zst"));
    data["nodes"]["source"]["original"] =
        json!({"type":"indirect","id":"nixpkgs","ref":"nixos-unstable"});
    let source = flake("nixpkgs/nixos-unstable");
    reconcile(&source, &data.to_string()).unwrap();
    for (key, value) in [("id", "other"), ("ref", "nixpkgs-unstable"), ("dir", "lib")] {
        let mut bad = data.clone();
        bad["nodes"]["source"]["original"][key] = json!(value);
        assert!(reconcile(&source, &bad.to_string()).is_err());
    }
}

#[test]
fn bare_indirect_nixpkgs_accepts_only_nixpkgs_unstable_releases() {
    let nixpkgs_release =
        "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1234.0123456789ab/nixexprs.tar.xz";
    let mut data = lock(CHANNEL, nixpkgs_release);
    data["nodes"]["root"]["inputs"] = json!({"nixpkgs": "source"});
    data["nodes"]["source"]["original"] = json!({"type": "indirect", "id": "nixpkgs"});

    let explicit = r#"{ inputs.nixpkgs.url = "nixpkgs"; outputs = { self, nixpkgs }: {}; }"#;
    let implicit = r#"{ outputs = { self, nixpkgs }: {}; }"#;
    let scheme = r#"{ inputs.nixpkgs.url = "flake:nixpkgs"; outputs = { self, nixpkgs }: {}; }"#;
    for manifest in [explicit, scheme, implicit] {
        let graph = reconcile(manifest, &data.to_string()).unwrap();
        let pin = graph.nodes["source"].source.as_ref().unwrap();
        assert_eq!(pin.forge, Forge::NixosReleases);
        assert_eq!(pin.owner, "nixpkgs-unstable");
        assert_eq!(
            format!("https://releases.nixos.org/{}", pin.repo),
            nixpkgs_release
        );
    }

    // Non-nixpkgs-unstable release channels cannot answer a bare `nixpkgs`.
    for other_release in [RELEASE, ARCHIVE] {
        let mut bad = lock(CHANNEL, other_release);
        bad["nodes"]["root"]["inputs"] = json!({"nixpkgs": "source"});
        bad["nodes"]["source"]["original"] = json!({"type": "indirect", "id": "nixpkgs"});
        assert!(
            reconcile(explicit, &bad.to_string()).is_err(),
            "{other_release}"
        );
    }

    // Wrong indirect ID or extra fields must still fail.
    for original in [
        json!({"type": "indirect", "id": "other"}),
        json!({"type": "indirect", "id": "nixpkgs", "dir": "lib"}),
    ] {
        let mut bad = data.clone();
        bad["nodes"]["source"]["original"] = original;
        assert!(reconcile(explicit, &bad.to_string()).is_err());
    }
}

// A registry can point a name anywhere. Only the unstable channels' own names
// are accepted, and only for a release of that same channel.
#[test]
fn a_registry_name_can_only_be_the_channel_of_the_locked_release() {
    let nixpkgs =
        "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1234.0123456789ab/nixexprs.tar.zst";
    let small = RELEASE.replace("/unstable/", "/unstable-small/");
    let channels = [
        ("nixpkgs-unstable", nixpkgs),
        ("nixos-unstable", RELEASE),
        ("nixos-unstable-small", small.as_str()),
    ];
    let named = |id: &str, release: &str| {
        let mut data = lock(CHANNEL, release);
        data["nodes"]["source"]["original"] = json!({"type": "indirect", "id": id});
        data
    };
    let accepts = |manifest: &str, data: &Value| reconcile(manifest, &data.to_string()).is_ok();
    for (id, release) in channels {
        let data = named(id, release);
        let attributes = format!(
            r#"{{ inputs.pkgs = {{ type = "indirect"; id = "{id}"; }}; outputs = {{ self, pkgs }}: {{}}; }}"#
        );
        let bare = flake(id);
        for manifest in [&bare, &flake(&format!("flake:{id}")), &attributes] {
            let graph = reconcile(manifest, &data.to_string()).unwrap();
            let pin = graph.nodes["source"].source.as_ref().unwrap();
            assert_eq!(pin.forge, Forge::NixosReleases);
            assert_eq!((pin.owner.as_str(), pin.rev.as_str()), (id, REV));
            assert_eq!(nixos_release_path(release), Some(pin.repo.as_str()));
        }
        // An undeclared input takes its registry name from the argument.
        let mut implicit = data.clone();
        implicit["nodes"]["root"]["inputs"] = json!({id: "source"});
        for argument in [id, &format!("{id} ? null")] {
            let undeclared = format!("{{ outputs = {{ self, {argument} }}: {{}}; }}");
            assert!(accepts(&undeclared, &implicit), "{argument}");
        }
        for other in ["other", "other ? null", "..."] {
            let undeclared = format!("{{ outputs = {{ self, {other} }}: {{}}; }}");
            assert!(!accepts(&undeclared, &implicit), "{other}");
        }

        for wrong in [
            "nixpkgs",
            "nixpkgs/nixpkgs-unstable",
            "nixpkgs/nixos-unstable",
            "github:NixOS/nixpkgs",
            release,
            &format!("{id}/{REV}"),
            &format!("{id}/main"),
            &format!("{id}?dir=lib"),
            &id.to_uppercase(),
        ] {
            assert!(!accepts(&flake(wrong), &data), "{id}: {wrong}");
        }
        for (other, url) in channels {
            assert_eq!(accepts(&bare, &named(id, url)), id == other, "{id}: {url}");
        }
        for url in [
            ARCHIVE.to_string(),
            release.replace("https:", "http:"),
            release.replace("releases.nixos.org", "example.org"),
            release.replace("releases.nixos.org", "channels.nixos.org"),
            release.replace("89ab", "89ac"),
            release.replace("nixexprs", "other"),
            format!("{release}?dir=lib"),
        ] {
            assert!(!accepts(&bare, &named(id, &url)), "{id}: {url}");
        }
        for (key, value) in [
            ("ref", json!("main")),
            ("rev", json!(REV)),
            ("dir", json!("lib")),
        ] {
            let mut bad = data.clone();
            bad["nodes"]["source"]["original"][key] = value;
            assert!(!accepts(&bare, &bad), "{id}: {key}");
        }
        let mut forge = data.clone();
        forge["nodes"]["source"]["locked"] = json!({
            "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": REV,
            "lastModified": 123, "narHash": data["nodes"]["source"]["locked"]["narHash"],
        });
        assert!(!accepts(&bare, &forge), "{id}");
        for hash in [None, Some("sha256-bad")] {
            let mut bad = data.clone();
            let locked = bad["nodes"]["source"]["locked"].as_object_mut().unwrap();
            locked.remove("narHash");
            if let Some(hash) = hash {
                locked.insert("narHash".into(), json!(hash));
            }
            assert!(!accepts(&bare, &bad), "{id}: {hash:?}");
        }
    }
    // A name that only resembles a channel, or a stable one, stays refused.
    for (id, release) in [
        ("nixos-25.05", ARCHIVE),
        ("nixos-25-05", ARCHIVE),
        ("nixpkgs-stable", ARCHIVE),
        ("unstable", RELEASE),
        ("nixpkgs-master", nixpkgs),
    ] {
        assert!(!accepts(&flake(id), &named(id, release)), "{id}");
    }
}

#[test]
fn direct_release_tarball_original_must_match_locked_url_exactly() {
    let nixpkgs_release =
        "https://releases.nixos.org/nixpkgs/nixpkgs-26.11pre1234.0123456789ab/nixexprs.tar.zst";
    for url in [RELEASE, ARCHIVE, nixpkgs_release] {
        let text = lock(url, url).to_string();
        let graph = reconcile(&flake(url), &text).unwrap();
        let pin = graph.nodes["source"].source.as_ref().unwrap();
        assert_eq!(pin.forge, Forge::NixosReleases);
        assert_eq!(format!("https://releases.nixos.org/{}", pin.repo), url);
        assert_eq!(
            fetch_pins(&text).unwrap()["source"].location,
            Location::Tarball { url: url.into() }
        );
    }

    // Mismatched original release URL, compression, rev, query, or extra fields must fail.
    for wrong in [
        ARCHIVE.to_string(),
        RELEASE.replace(".xz", ".zst"),
        RELEASE.replace("pre1234", "pre1235"),
        format!("{RELEASE}?foo=bar"),
        format!("{RELEASE}#frag"),
    ] {
        assert!(
            reconcile(&flake(&wrong), &lock(&wrong, RELEASE).to_string()).is_err(),
            "{wrong}"
        );
        assert!(
            reconcile(&flake(RELEASE), &lock(&wrong, RELEASE).to_string()).is_err(),
            "{wrong}"
        );
    }
    let mut extra = lock(RELEASE, RELEASE);
    extra["nodes"]["source"]["original"]["dir"] = json!("lib");
    assert!(reconcile(&flake(RELEASE), &extra.to_string()).is_err());
}

#[test]
fn stable_series_must_match_the_original_and_the_flake() {
    let mut data = lock(STABLE, ARCHIVE);
    for wrong in [
        STABLE.replace("25.05", "25.11"),
        STABLE.replace(".xz", ".zst"),
        STABLE.replace("channels.", "other."),
        CHANNEL.to_string(),
    ] {
        assert!(reconcile(&flake(&wrong), &lock(&wrong, ARCHIVE).to_string()).is_err());
        assert!(reconcile(&flake(&wrong), &data.to_string()).is_err());
    }
    data["nodes"]["source"]["original"] =
        json!({"type":"indirect","id":"nixpkgs","ref":"nixos-25.05"});
    let source = flake("nixpkgs/nixos-25.05");
    let graph = reconcile(&source, &data.to_string()).unwrap();
    assert_eq!(
        graph.nodes["source"].source.as_ref().unwrap().owner,
        "nixos-25.05"
    );
    for channel in ["nixos-25.11", "nixos-unstable", "nixpkgs-25.05"] {
        let wrong = flake(&format!("nixpkgs/{channel}"));
        assert!(reconcile(&wrong, &data.to_string()).is_err());
        let mut bad = data.clone();
        bad["nodes"]["source"]["original"]["ref"] = json!(channel);
        assert!(reconcile(&wrong, &bad.to_string()).is_err());
    }
    // A well-formed key still has to agree with the full revision in the lock.
    let different = ARCHIVE.replace("0123456789ab", "0123456789ac");
    assert!(nixos_release_path(&different).is_some());
    assert!(reconcile(&flake(STABLE), &lock(STABLE, &different).to_string()).is_err());
}

#[test]
fn transport_and_lock_reject_malformed_release_keys() {
    for url in [
        STABLE.to_string(),
        ARCHIVE.replace("https:", "http:"),
        ARCHIVE.replace(".org/", ".org:443/"),
        ARCHIVE.replace(".org/", ".org.invalid/"),
        ARCHIVE.replace(".org/", ".org@other.invalid/"),
        ARCHIVE.replace("25.05/", "25.11/"),
        ARCHIVE.replace("25.05/", "unstable/"),
        ARCHIVE.replace("25.05/", "25.11-small/"),
        ARCHIVE.replace("25.05/", "25.05-large/"),
        ARCHIVE.replace("25.05/", "-small/"),
        ARCHIVE.replace("25.05/", "25.05-small-small/"),
        ARCHIVE.replace("25.05", "25.05-small"),
        ARCHIVE.replace("25.05/", "25.05/../25.05/"),
        ARCHIVE.replace("25.05", "25.06"),
        ARCHIVE.replace("25.05", "5.05"),
        ARCHIVE.replace(".813814", "pre813814"),
        ARCHIVE.replace(".813814", "beta"),
        ARCHIVE.replace(".813814", ".beta813814"),
        "https://releases.nixos.org/nixos/26.11/nixos-26.05beta285.0123456789ab/nixexprs.tar.zst"
            .to_string(),
        ARCHIVE.replace("813814", ""),
        ARCHIVE.replace("813814", "8%2f14"),
        ARCHIVE.replace("813814", &"1".repeat(4096)),
        ARCHIVE.replace("89ab", "89AB"),
        ARCHIVE.replace("89ab", "89ag"),
        ARCHIVE.replace("89ab", "89"),
        ARCHIVE.replace("89ab", "89abc"),
        ARCHIVE.replace("nixexprs", "other"),
        ARCHIVE.replace(".xz", ".gz"),
        format!("{ARCHIVE}?q"),
        format!("{ARCHIVE}#frag"),
    ] {
        assert_eq!(nixos_release_path(&url), None, "{url}");
        assert!(
            reconcile(&flake(STABLE), &lock(STABLE, &url).to_string()).is_err(),
            "{url}"
        );
    }
}

#[test]
fn reject_ambiguous_locations_or_weakened_pins() {
    for url in [
        RELEASE.replace("https:", "http:"),
        RELEASE.replace("nixos.org/", "nixos.org.invalid/"),
        RELEASE.replace("nixos.org/", "nixos.org@other.invalid/"),
        RELEASE.replace("unstable/", "unstable/../"),
        RELEASE.replace("pre1234", "pre1%2f"),
        RELEASE.replace("1234.", &format!("{}.", "1".repeat(4096))),
        RELEASE.replace("0123456789ab", "0123456789ac"),
        RELEASE.replace("0123456789ab", "0123456"),
        format!("{RELEASE}?dir=lib"),
    ] {
        assert!(
            reconcile(&flake(CHANNEL), &lock(CHANNEL, &url).to_string()).is_err(),
            "{url}"
        );
    }
    for (section, key, value) in [
        ("locked", "rev", json!(null)),
        ("locked", "rev", json!("0123456789ab")),
        ("locked", "narHash", json!("sha256-bad")),
        ("locked", "lastModified", json!(-1)),
        ("locked", "lastModified", json!(u64::MAX)),
        ("locked", "revCount", json!(23)),
        ("locked", "dir", json!("lib")),
        ("locked", "unpack", json!(false)),
        ("original", "host", json!("other.invalid")),
    ] {
        let mut data = lock(CHANNEL, RELEASE);
        data["nodes"]["source"][section][key] = value;
        assert!(
            reconcile(&flake(CHANNEL), &data.to_string()).is_err(),
            "{key}"
        );
    }
}

#[test]
fn historical_series_with_short_rev_and_omitted_locked_rev() {
    for (channel, release) in [
        (
            "https://channels.nixos.org/nixos-20.03/nixexprs.tar.xz",
            "https://releases.nixos.org/nixos/20.03/nixos-20.03.3324.0123456789a/nixexprs.tar.xz",
        ),
        (
            "https://channels.nixos.org/nixos-20.09/nixexprs.tar.xz",
            "https://releases.nixos.org/nixos/20.09/nixos-20.09.4501.0123456789a/nixexprs.tar.xz",
        ),
        (
            "https://nixos.org/channels/nixos-19.09/nixexprs.tar.xz",
            "https://releases.nixos.org/nixos/19.09/nixos-19.09.2522.0123456789a/nixexprs.tar.xz",
        ),
    ] {
        for is_flake in [true, false] {
            let mut data = lock(channel, release);
            data["nodes"]["source"]["locked"]
                .as_object_mut()
                .unwrap()
                .remove("rev");
            if !is_flake {
                data["nodes"]["source"]["flake"] = json!(false);
            }
            let manifest = if is_flake {
                flake(channel)
            } else {
                format!(
                    r#"{{ inputs.pkgs = {{ url = "{channel}"; flake = false; }}; outputs = {{ self, pkgs }}: {{}}; }}"#
                )
            };
            let text = data.to_string();
            let graph = reconcile(&manifest, &text).unwrap();
            let node = &graph.nodes["source"];
            assert_eq!(node.flake, is_flake);
            let pin = node.source.as_ref().unwrap();
            assert_eq!(pin.forge, Forge::NixosReleases);
            assert_eq!(pin.rev, "");
            assert_eq!(pin.last_modified, Some(123));
            assert_eq!(nixos_release_path(release), Some(pin.repo.as_str()));
            assert_eq!(
                fetch_pins(&text).unwrap()["source"].location,
                Location::Tarball {
                    url: release.into()
                }
            );
        }
    }
    // Missing narHash or lastModified must still fail when rev is omitted.
    let mut no_hash = lock(STABLE, ARCHIVE);
    no_hash["nodes"]["source"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("rev");
    no_hash["nodes"]["source"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("narHash");
    assert!(reconcile(&flake(STABLE), &no_hash.to_string()).is_err());

    let mut no_modified = lock(STABLE, ARCHIVE);
    no_modified["nodes"]["source"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("rev");
    no_modified["nodes"]["source"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("lastModified");
    assert!(reconcile(&flake(STABLE), &no_modified.to_string()).is_err());
}

#[cfg(feature = "verified-sources")]
#[test]
fn omitted_locked_rev_omits_rev_and_short_rev_from_source_info() {
    use jdix_nix_eval::Output;
    use jdix_nix_eval::verified::{Attribute, AttributeRequest, SourceOptions, evaluate_attribute};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::collections::BTreeMap;

    let channel = "https://channels.nixos.org/nixos-20.03/nixexprs.tar.xz";
    let release =
        "https://releases.nixos.org/nixos/20.03/nixos-20.03.3324.0123456789a/nixexprs.tar.xz";

    for is_flake in [false, true] {
        let input_files: &[(&str, &str)] = if is_flake {
            &[("flake.nix", "{ outputs = { self }: {}; }\n")]
        } else {
            &[("default.nix", "{}\n")]
        };
        let input_nar =
            nar_from_files(input_files.iter().map(|(p, t)| (*p, t.as_bytes(), false))).unwrap();
        let input_hash = nar_hash(&input_nar);
        let input_source = LargeSource::verify(&input_nar, &input_hash).unwrap();

        let locked = json!({
            "type": "tarball",
            "url": release,
            "lastModified": 1_700_000_000u64,
            "narHash": input_hash,
        });
        let mut source_node = json!({
            "original": { "type": "tarball", "url": channel },
            "locked": locked,
        });
        if !is_flake {
            source_node["flake"] = json!(false);
        }
        let lock_text = json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "pkgs": "source" } },
                "source": source_node,
            },
        })
        .to_string();

        let input_decl = if is_flake {
            format!(r#"inputs.pkgs.url = "{channel}";"#)
        } else {
            format!(r#"inputs.pkgs = {{ url = "{channel}"; flake = false; }};"#)
        };
        let info_expr = if is_flake { "pkgs.sourceInfo" } else { "pkgs" };
        let root_flake = format!(
            r#"{{
              {input_decl}
              outputs = {{ self, pkgs }}: {{
                info = {{
                  hasRev = {info_expr} ? rev;
                  hasShortRev = {info_expr} ? shortRev;
                  narHash = {info_expr}.narHash;
                  lastModified = {info_expr}.lastModified;
                  lastModifiedDate = {info_expr}.lastModifiedDate;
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

        let inputs = BTreeMap::from([("source".to_owned(), &input_source)]);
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
                "narHash": input_hash,
                "lastModified": 1_700_000_000u64,
                "lastModifiedDate": "20231114221320",
            }),
            "flake={is_flake}"
        );
    }
}

#[test]
fn a_channel_url_can_pin_its_release() {
    let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let mut lock = lock(CHANNEL, RELEASE);
    let pinned = flake(&format!("{CHANNEL}?narHash={}", hash.replace('=', "%3D")));
    assert!(reconcile(&pinned, &lock.to_string()).is_err());
    let original = &mut lock["nodes"]["source"]["original"];
    original["narHash"] = json!(hash);
    reconcile(&pinned, &lock.to_string()).unwrap();
    assert!(reconcile(&flake(CHANNEL), &lock.to_string()).is_err());
    // Both the declaration and its record differ from the release.
    let other = hash.replace("AAAAAAA=", "AAAAAAE=");
    lock["nodes"]["source"]["original"]["narHash"] = json!(other);
    let pinned = flake(&format!("{CHANNEL}?narHash={}", other.replace('=', "%3D")));
    assert!(reconcile(&pinned, &lock.to_string()).is_err());
}
