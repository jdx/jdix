#[path = "declarations/hosts.rs"]
mod hosts;
#[path = "declarations/structured.rs"]
mod structured;

use jdix_nix_eval::locked_inputs::{Error, Forge, reconcile, resolve};
use jdix_nix_eval::{Error as EvalError, plan_locked_package, plan_locked_package_bundle};
use serde_json::{Value, json};

const REV: &str = "a0324d87021b9dc57f400fd569995f67d90212fc";
const ROOT: &str = r#"{
  description = "Local tool";
  inputs.lib.url = "github:tools/helpers";
  outputs = { self, lib }: {
    packages.x86_64-linux.default = import ./package.nix { inherit lib; };
  };
}"#;

fn pin() -> Value {
    json!({
        "original": {"type":"github","owner":"tools","repo":"helpers"},
        "locked": {"type":"github","owner":"tools","repo":"helpers","rev":REV,
                   "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}
    })
}

fn lock() -> Value {
    json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"lib":"helpers_2"}}, "helpers_2":pin()
    }})
}

fn flake(inputs: &str) -> String {
    format!(r#"{{ inputs = {{ {inputs} }}; outputs = args: throw "not evaluated"; }}"#)
}

#[test]
fn recursive_roots_still_require_static_matching_inputs() {
    let lock = lock().to_string();
    let source = format!("rec {ROOT}");
    assert_eq!(reconcile(&source, &lock).unwrap(), resolve(&lock).unwrap());
    assert_eq!(
        reconcile(&source.replace("tools/helpers", "tools/other"), &lock),
        Err(Error::DeclarationMismatch("lib".into()))
    );
    for invalid in [
        source.replace(r#""github:tools/helpers""#, "description"),
        source.replace("inputs.lib.url", r#"${description}.lib.url"#),
        source.replace(r#"description = "Local tool";"#, "inherit description;"),
    ] {
        assert!(
            matches!(
                reconcile(&invalid, &lock),
                Err(Error::Flake(EvalError::Unsupported(_)))
            ),
            "{invalid}"
        );
    }
}

#[test]
fn input_sets_can_be_recursive() {
    let mut lock = lock();
    lock["nodes"]["app"]["inputs"]["other"] = json!("other");
    lock["nodes"]["other"] = pin();
    lock["nodes"]["helpers_2"]["inputs"] = json!({"dep": ["other"]});
    let graph = resolve(&lock.to_string()).unwrap();
    let source = |inputs: &str| format!("{{ inputs = {inputs}; outputs = args: {{}}; }}");
    for inputs in [
        r#"rec {
            other.url = "github:tools/helpers";
            lib = { url = "github:tools/helpers"; inputs.dep.follows = "other"; };
        }"#,
        r#"{
            other = rec { url = "github:tools/helpers"; flake = true; };
            lib = rec {
                url = "github:tools/helpers";
                inputs = rec { dep = rec { follows = "other"; }; };
            };
        }"#,
    ] {
        assert_eq!(
            reconcile(&source(inputs), &lock.to_string()).as_ref(),
            Ok(&graph),
            "{inputs}"
        );
    }
    let unsupported = |source: &str| {
        assert!(
            matches!(
                reconcile(source, &lock.to_string()),
                Err(Error::Flake(EvalError::Unsupported(_)))
            ),
            "{source}"
        );
    };
    let other = r#"other.url = "github:tools/helpers";"#;
    for inputs in [
        // A reference to a sibling is not a literal.
        format!(r#"rec {{ {other} lib = other; }}"#),
        format!(r#"{{ {other} lib = rec {{ url = dir; dir = "github:tools/helpers"; }}; }}"#),
        // The set gives `true` or `false` another meaning.
        format!(
            r#"{{ {other} lib = rec {{ url = "github:tools/helpers"; flake = true; true = false; }}; }}"#
        ),
        format!(
            r#"rec {{ {other} lib = {{ url = "github:tools/helpers"; flake = false; }}; false.url = "github:tools/helpers"; }}"#
        ),
    ] {
        unsupported(&source(&inputs));
    }
    unsupported("{ nixConfig = rec { warn-dirty = false; }; outputs = args: {}; }");
}

#[test]
fn checks_the_root_without_opening_imports_or_enabling_external_plans() {
    let lock = lock().to_string();
    let graph = reconcile(ROOT, &lock).unwrap();
    assert_eq!(graph, resolve(&lock).unwrap());
    assert_eq!(graph.nodes["app"].inputs["lib"], "helpers_2");
    assert_eq!(
        plan_locked_package(ROOT, &lock, "x86_64-linux", "default"),
        Err(EvalError::InvalidLock)
    );
    let files = [
        ("flake.nix".into(), ROOT.into()),
        ("lib/flake.nix".into(), "{ outputs = args: {}; }".into()),
    ]
    .into();
    assert_eq!(
        plan_locked_package_bundle(&files, &lock, "x86_64-linux", "default"),
        Err(EvalError::InvalidLock)
    );
    let empty = r#"{"version":7,"root":"app","nodes":{"app":{}}}"#;
    assert!(reconcile("{ outputs = { self }: {}; }", empty).is_ok());
    assert!(reconcile(&flake(""), &lock).is_err());
    assert!(reconcile(&flake(r#"lib.url = "github:tools/helpers";"#), empty).is_err());
}

#[test]
fn matches_a_full_revision_directory_and_source_only_flag() {
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    node["flake"] = json!(false);
    for key in ["original", "locked"] {
        node[key]["type"] = json!("gitlab");
        node[key]["rev"] = json!(REV);
        node[key]["dir"] = json!("pkgs/tools");
    }
    let source = flake(&format!(
        r#"lib = {{ url = "gitlab:tools/helpers/{REV}?dir=pkgs/tools"; flake = false; }};"#
    ));
    let graph = reconcile(&source, &lock.to_string()).unwrap();
    assert!(!graph.nodes["helpers_2"].flake);
    for wrong in [
        source.replace("gitlab:", "github:"),
        source.replace(REV, &REV[..8]),
        source.replace(REV, &"0".repeat(40)),
        source.replace("pkgs/tools", "pkgs/../tools"),
        source.replace("pkgs/tools", "pkgs%2Ftools"),
    ] {
        assert_eq!(
            reconcile(&wrong, &lock.to_string()),
            Err(Error::DeclarationMismatch("lib".into()))
        );
    }
}

// Nix 2.36.0 never relocks an input because only its flake flag changed,
// even with lock updates enabled. The locked flag stays in force.
#[test]
fn the_locked_flake_flag_wins_but_never_excuses_another_source() {
    for locked in [true, false] {
        let mut lock = lock();
        if !locked {
            lock["nodes"]["helpers_2"]["flake"] = json!(false);
        }
        let lock = lock.to_string();
        for declared in ["", "flake = true;", "flake = false;"] {
            let source = flake(&format!(
                r#"lib = {{ url = "github:tools/helpers"; {declared} }};"#
            ));
            let graph = reconcile(&source, &lock).unwrap();
            assert_eq!(graph.nodes["helpers_2"].flake, locked);
            for wrong in [
                source.replace("tools/", "other/"),
                source.replace("helpers", "other"),
                source.replace("helpers", "helpers/main"),
                source.replace("helpers", &format!("helpers/{REV}")),
                source.replace("helpers", "helpers?dir=lib"),
                source.replace("github:", "gitlab:"),
            ] {
                assert_eq!(
                    reconcile(&wrong, &lock),
                    Err(Error::DeclarationMismatch("lib".into())),
                    "{wrong}"
                );
            }
        }
        for flag in ["0", "null", r#""false""#, "(!true)", "throw"] {
            let source = flake(&format!(
                r#"lib = {{ url = "github:tools/helpers"; flake = {flag}; }};"#
            ));
            assert!(reconcile(&source, &lock).is_err(), "{flag}");
        }
    }
}

#[test]
fn rejects_redirects_and_original_fetch_options_even_when_graph_resolution_succeeds() {
    for (kind, key, value) in [
        ("original", "type", json!("indirect")),
        ("original", "owner", json!("other")),
        ("original", "repo", json!("other")),
        ("original", "dir", json!(false)),
        ("original", "rev", json!("0".repeat(40))),
        ("original", "host", json!("other.example")),
        ("locked", "repo", json!("other")),
        ("locked", "dir", json!("hidden")),
    ] {
        let mut lock = lock();
        lock["nodes"]["helpers_2"][kind][key] = value;
        let text = lock.to_string();
        assert!(resolve(&text).is_ok());
        assert!(matches!(
            reconcile(ROOT, &text),
            Err(Error::InvalidSource(_) | Error::UnsupportedSource(_))
        ));
    }
}

#[test]
fn follows_must_match_the_exact_path_even_through_an_alias() {
    let mut lock = lock();
    let nodes = &mut lock["nodes"];
    nodes["helpers_2"]["inputs"] = json!({"child":"leaf"});
    nodes["leaf"] = pin();
    nodes["app"]["inputs"]["alias"] = json!(["lib"]);
    nodes["app"]["inputs"]["chosen"] = json!(["alias", "child"]);
    let source = flake(
        r#"
        lib.url = "github:tools/helpers";
        alias.follows = "lib";
        chosen.follows = "alias/child";
    "#,
    );
    let graph = reconcile(&source, &lock.to_string()).unwrap();
    assert_eq!(graph.nodes["app"].inputs["chosen"], "leaf");
    // Nix ignores empty components, so these name the same locked path.
    for path in ["/alias/child", "alias/child/", "alias//child"] {
        let source = source.replace("alias/child", path);
        assert_eq!(reconcile(&source, &lock.to_string()).unwrap(), graph);
    }
    for path in [
        "lib/child",
        "alias",
        "",
        "/",
        "/alias",
        "alias/",
        "child/alias",
        "/lib/child",
        "aliaschild",
        "alias/./child",
        "alias/child/child",
        "alias /child",
    ] {
        assert_eq!(
            reconcile(&source.replace("alias/child", path), &lock.to_string()),
            Err(Error::DeclarationMismatch("chosen".into()))
        );
    }
    lock["nodes"]["app"]["inputs"]["chosen"] = json!(["lib", "child"]);
    assert_eq!(resolve(&lock.to_string()).unwrap(), graph);
    assert!(reconcile(&source, &lock.to_string()).is_err());
}

#[test]
fn a_url_and_a_follows_declaration_are_not_interchangeable() {
    let mut lock = lock();
    lock["nodes"]["app"]["inputs"]["alias"] = json!(["lib"]);
    let lock = lock.to_string();
    let source = flake(r#"lib.url = "github:tools/helpers"; alias.follows = "lib";"#);
    let graph = reconcile(&source, &lock).unwrap();
    // The holochain flake marks inputs that follow a source as `flake = false`.
    // Nix 2.36 requires a Boolean there and otherwise ignores it.
    for flag in ["false", "true"] {
        let flagged = source.replace(
            "alias.follows",
            &format!("alias.flake = {flag}; alias.follows"),
        );
        assert_eq!(reconcile(&flagged, &lock).unwrap(), graph, "{flag}");
    }
    for wrong in [
        source.replace(
            r#"alias.follows = "lib""#,
            r#"alias.url = "github:tools/helpers""#,
        ),
        source.replace("alias.follows", "alias.flake = 0; alias.follows"),
        source.replace("alias.follows", "alias.flake = \"false\"; alias.follows"),
        source.replace("alias.follows", "alias.ref = \"main\"; alias.follows"),
        source.replace(
            r#"follows = "lib""#,
            r#"follows = "app"; alias.flake = false"#,
        ),
        source.replace(r#"alias.follows = "lib""#, "alias.flake = false"),
        source.replace("lib.url", "lib.follows"),
    ] {
        assert!(matches!(
            reconcile(&wrong, &lock),
            Err(Error::DeclarationMismatch(_))
        ));
    }
}

// A server can name an immutable URL and a revision for the lock. The URL
// must stay in the declared directory, also once its escapes are decoded.
#[test]
fn an_immutable_link_locks_a_movable_https_archive() {
    let latest = "https://example.org/pkgs/latest.tar.zst";
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let check = |declared: &str, original: &str, locked: &str, extra: &Value| {
        let mut lock = lock();
        let node = &mut lock["nodes"]["helpers_2"];
        let hash = node["locked"]["narHash"].clone();
        node["original"] = json!({"type": "tarball", "url": original});
        node["locked"] = json!({"type": "tarball", "url": locked, "narHash": hash});
        for (key, value) in extra.as_object().unwrap() {
            node["locked"][key] = value.clone();
        }
        reconcile(
            &flake(&format!(r#"lib.url = "{declared}";"#)),
            &lock.to_string(),
        )
        .map(|graph| graph.nodes["helpers_2"].source.clone().unwrap())
    };
    for locked in [
        latest,
        "https://example.org/pkgs/b.tar.zst",
        "https://example.org/pkgs/snapshots/sha256-WL03%2Bz%2FTU%3D.tar.zst",
    ] {
        for (extra, count) in [
            (json!({"rev": rev}), None),
            (
                json!({"rev": rev, "revCount": 7, "lastModified": 5}),
                Some(7),
            ),
        ] {
            let source = check(latest, latest, locked, &extra).unwrap();
            assert_eq!(source.forge, Forge::Tarball);
            // The URL to fetch keeps its escapes.
            assert_eq!(source.repo, locked);
            assert_eq!((source.rev.as_str(), source.rev_count), (rev, count));
        }
        assert_eq!(
            check(latest, latest, locked, &json!({})).unwrap().rev,
            "",
            "{locked}"
        );
    }
    // The declaration still has to be the lock's original URL.
    let snapshot = "https://example.org/pkgs/b.tar.zst";
    assert_eq!(
        check(snapshot, latest, snapshot, &json!({})),
        Err(Error::DeclarationMismatch("lib".into()))
    );
    let escaped = "https://example.org/pkgs/a%3D.tar.gz";
    assert!(check(escaped, escaped, escaped, &json!({})).is_ok());
    // An escaped slash in the declaration ends its directory.
    let nested = "https://example.org/pkgs%2Fstable%2Flatest.tar.zst";
    let sibling = "https://example.org/pkgs%2Fstable%2Fb.tar.zst";
    assert!(check(nested, nested, sibling, &json!({})).is_ok());
    for (declared, locked) in [
        (latest, "https://example.org/other/b.tar.zst"),
        (latest, "https://example.org/pkgs-other/b.tar.zst"),
        (latest, "https://example.org/b.tar.zst"),
        (latest, "https://example.net/pkgs/b.tar.zst"),
        (latest, "https://example.org.evil.net/pkgs/b.tar.zst"),
        (latest, "http://example.org/pkgs/b.tar.zst"),
        (latest, "https://example.org/pkgs/../other/b.tar.zst"),
        (latest, "https://example.org/pkgs/..%2Fother/b.tar.zst"),
        (latest, "https://example.org/pkgs/%2E%2E/other/b.tar.zst"),
        (latest, "https://example.org/pkgs%2Fb.tar.zst"),
        (nested, "https://example.org/b.tar.zst"),
        (nested, "https://example.org/pkgs%2Fb.tar.zst"),
        (nested, "https://example.org/pkgs%2Fother%2Fb.tar.zst"),
        (latest, "https://example.org/pkgs/b.tar.zst?token=1"),
        (latest, "https://example.org/pkgs/b.json"),
        // Not an archive URL jdix can declare.
        (
            "https://example.org/pkgs/latest",
            "https://example.org/pkgs/b.tar.zst",
        ),
        // GitHub assets have no immutable links.
        (
            "https://github.com/tools/data/releases/download/v1/a.tar.gz",
            "https://github.com/tools/data/releases/download/v1/b.tar.gz",
        ),
    ] {
        assert!(
            check(declared, declared, locked, &json!({"rev": rev})).is_err(),
            "{declared} {locked}"
        );
    }
}

// The hash is the only pin of an archive at an arbitrary URL, so the
// declaration and original must name the same one, and the lock too unless
// it is an immutable link below the same directory.
#[test]
fn a_plain_https_archive_is_pinned_by_its_hash() {
    let asset = "https://github.com/tools/data/releases/download/v1.4.0/general.tar.gz";
    let pin = |original: &str, locked: &str, extra: Value| {
        let mut lock = lock();
        let node = &mut lock["nodes"]["helpers_2"];
        let hash = node["locked"]["narHash"].clone();
        node["original"] = json!({"type": "tarball", "url": original});
        node["locked"] = json!({"type": "tarball", "url": locked, "narHash": hash});
        for (key, value) in extra.as_object().unwrap() {
            node["locked"][key] = value.clone();
        }
        lock.to_string()
    };
    let check = |url: &str, lock: &str| {
        reconcile(&flake(&format!(r#"lib.url = "{url}";"#)), lock)
            .map(|graph| graph.nodes["helpers_2"].source.clone().unwrap())
    };
    for url in [
        asset,
        "https://example.org/helpers.tar.zst",
        "https://git.example.org/a/b/-/archive/v1.0/b-v1.0.tar.gz",
    ] {
        for (extra, time) in [(json!({}), None), (json!({"lastModified": 5}), Some(5))] {
            let source = check(url, &pin(url, url, extra)).unwrap();
            assert_eq!(source.forge, Forge::Tarball, "{url}");
            assert_eq!(source.repo, url);
            assert_eq!((source.owner.as_str(), source.rev.as_str()), ("", ""));
            assert_eq!(source.last_modified, time);
        }
    }

    let other = "https://example.org/other.tar.gz";
    let plain = pin(asset, asset, json!({}));
    assert_eq!(
        check(other, &plain),
        Err(Error::DeclarationMismatch("lib".into()))
    );
    assert_eq!(
        check("github:tools/data", &plain),
        Err(Error::DeclarationMismatch("lib".into()))
    );
    // A plain archive cannot stand in for a forge input.
    let source = flake(&format!(r#"lib.url = "{asset}";"#));
    assert_eq!(
        reconcile(&source, &lock().to_string()),
        Err(Error::DeclarationMismatch("lib".into()))
    );
    for (original, locked) in [(asset, other), (other, asset)] {
        for url in [asset, other] {
            assert_eq!(
                check(url, &pin(original, locked, json!({}))),
                Err(Error::InvalidSource("helpers_2".into())),
                "{url}"
            );
        }
    }
    for extra in [
        json!({"rev": "0123456"}),
        json!({"rev": null}),
        json!({"rev": ""}),
        json!({"rev": "", "revCount": 5}),
        json!({"rev": "0000000000000000000000000000000000000000"}),
        json!({"rev": "0123456789abcdef0123456789abcdef01234567", "revCount": 0}),
        json!({"rev": "0123456789abcdef0123456789abcdef01234567", "revCount": -1}),
        json!({"revCount": 5}),
        json!({"dir": "sub"}),
        json!({"lastModified": -1}),
        json!({"lastModified": null}),
        json!({"narHash": null}),
        json!({"narHash": "sha256-bad"}),
    ] {
        assert!(
            check(asset, &pin(asset, asset, extra.clone())).is_err(),
            "{extra}"
        );
    }
    for url in [
        "http://example.org/a.tar.gz",
        "file:///a.tar.gz",
        "https://example.org/a.json",
        "https://example.org/a",
        "https://example.org/a.tar.gz?dir=sub",
        "https://example.org/a.tar.gz?token=1",
        "https://example.org/a.tar.gz#x",
        "https://example.org/../a.tar.gz",
        "https://example.org/%2e%2e/a.tar.gz",
        "https://example.org/%2E%2E/a.tar.gz",
        "https://example.org/x/..%2Fa.tar.gz",
        "https://example.org/x%2F..%2Fa.tar.gz",
        "https://example.org/x%2F%2Fa.tar.gz",
        "https://example.org/%2Fa.tar.gz",
        "https://example.org%2Fx/a.tar.gz",
        "https://user%40example.org/a.tar.gz",
        "https://example.org/a%3Ftoken=1.tar.gz",
        "https://example.org/a%23.tar.gz",
        "https://example.org/a%252F.tar.gz",
        "https://example.org/a%%2F2F.tar.gz",
        "https://example.org/a%00.tar.gz",
        "https://example.org/a%5C.tar.gz",
        "https://example.org/a%41.tar.gz",
        // Nix writes upper-case escapes and no bare `=`.
        "https://example.org/a%3d.tar.gz",
        "https://example.org/a=.tar.gz",
        "https://example.org/a%3.tar.gz",
        "https://example.org/a%zz.tar.gz",
        "https://github.com/tools/data/releases/download/v1%2F../a.tar.gz",
        "https://user@example.org/a.tar.gz",
        "https://example.org:8443/a.tar.gz",
        // Formats jdix cannot unpack.
        "https://example.org/a/b.zip",
        "https://example.org/a/b.tar.bz2",
        // A movable ref, and hosts whose archives record a revision.
        "https://github.com/tools/data/archive/main.tar.gz",
        "https://github.com/tools/data/archive/refs/tags/v1.tar.gz",
        "https://github.com/tools/data/releases/latest/download/a.tar.gz",
        "https://nixos.org/channels/nixos-unstable/nixexprs.tar.xz",
        "https://releases.nixos.org/other.tar.gz",
        "https://api.flakehub.com/f/pinned/a/b/1.0.0/source.tar.gz",
        "https://flakehub.com/f/tools/data/1.tar.gz",
    ] {
        assert!(check(url, &pin(url, url, json!({}))).is_err(), "{url}");
    }
}

#[test]
fn distinct_names_may_share_pins_but_only_follows_may_share_nodes() {
    let mut lock = lock();
    let nodes = &mut lock["nodes"];
    nodes["app"]["inputs"]["other"] = json!("second");
    nodes["second"] = pin();
    let source = flake(r#"lib.url = "github:tools/helpers"; other.url = "github:tools/helpers";"#);
    assert!(reconcile(&source, &lock.to_string()).is_ok());

    let mut shared = lock.clone();
    shared["nodes"]["app"]["inputs"]["other"] = json!("helpers_2");
    shared["nodes"].as_object_mut().unwrap().remove("second");
    assert_eq!(
        reconcile(&source, &shared.to_string()),
        Err(Error::SharedNode("helpers_2".into()))
    );

    lock["nodes"]["helpers_2"]["inputs"] = json!({"left":"shared"});
    lock["nodes"]["second"]["inputs"] = json!({"right":"shared"});
    lock["nodes"]["shared"] = pin();
    assert_eq!(
        reconcile(&source, &lock.to_string()),
        Err(Error::SharedNode("shared".into()))
    );
}

#[test]
fn rejects_implicit_inputs_overrides_and_computed_declarations_without_forcing_them() {
    let lock = lock().to_string();
    for source in [
        ROOT.replace("self, lib", "self, lib, extra ? null"),
        ROOT.replace("self, lib", "self"),
        ROOT.replace("inputs.lib.url", r#"inputs."${throw "key"}".url"#),
        ROOT.replace("github:tools/helpers", "path:./helpers"),
        ROOT.replace(
            "github:tools/helpers",
            "github:tools/helpers?host=elsewhere",
        ),
        ROOT.replace("github:tools/helpers", r#"github:tools/${throw "value"}"#),
        ROOT.replace(
            "outputs =",
            "inputs.lib.flake = (throw \"flag\"); outputs =",
        ),
        ROOT.replace(
            "outputs =",
            r#"inputs.lib.inputs.x.follows = "lib"; outputs ="#,
        ),
        ROOT.replace("outputs =", r#"inputs.lib.follows = "lib"; outputs ="#),
        ROOT.replace("inputs.lib.url", "inputs.lib"),
        flake("inherit lib;"),
        flake("lib = rec { url = pin; pin = \"github:tools/helpers\"; };"),
    ] {
        assert!(
            matches!(
                reconcile(&source, &lock),
                Err(Error::Flake(EvalError::Unsupported(_)) | Error::DeclarationMismatch(_))
            ),
            "{source}"
        );
    }
}

#[test]
fn enforces_source_and_graph_limits_before_matching_inputs() {
    assert_eq!(
        reconcile(&" ".repeat(1024 * 1024 + 1), &lock().to_string()),
        Err(Error::Flake(EvalError::Limit))
    );
    assert_eq!(
        reconcile(ROOT, &" ".repeat(256 * 1024 + 1)),
        Err(Error::Limit)
    );
}

#[test]
fn github_names_match_exactly_without_changing_the_pin() {
    let graph = resolve(&lock().to_string()).unwrap();
    for name in [
        "nixpkgs-unstable",
        "nixos-unstable",
        "nixos-26.05",
        "24.05",
        "2.6.0",
        // NixOS/nix maintenance branches.
        "2.36-maintenance",
    ] {
        let mut named = lock();
        named["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        let raw = named.to_string();
        for suffix in [format!("/{name}"), format!("?ref={name}")] {
            let source = ROOT.replace("helpers", &format!("helpers{suffix}"));
            assert_eq!(reconcile(&source, &raw).unwrap(), graph);
            assert!(reconcile(&source, &lock().to_string()).is_err());
        }
        for wrong in [
            "",
            "/other",
            "/nixOS-unstable",
            "/24.5",
            "?ref=24.5",
            "?rev=24.05",
            "?ref=other",
            "?rev=nixos-unstable",
        ] {
            let source = ROOT.replace("helpers", &format!("helpers{wrong}"));
            assert_eq!(
                reconcile(&source, &raw),
                Err(Error::DeclarationMismatch("lib".into()))
            );
        }
    }
}

#[test]
fn github_ref_query_requires_one_matching_name_and_repository() {
    let mut named = lock();
    named["nodes"]["helpers_2"]["original"]["ref"] = json!("main");
    let source = |url: &str| ROOT.replace("github:tools/helpers", url);
    let query = "github:tools/helpers?ref=main";
    let raw = named.to_string();
    for wrong in [
        "github:tools/helpers?ref=main&ref=main",
        "github:tools/helpers?ref=main?ref=main",
        "github:tools/helpers?ref=main&dir=sub",
        "github:tools/helpers?dir=sub&ref=main",
        "github:tools/helpers?ref=%6dain",
        "github:tools/helpers/main?ref=main",
        "github:other/helpers?ref=main",
        "github:tools/other?ref=main",
        "gitlab:tools/helpers?ref=main",
    ] {
        assert!(reconcile(&source(wrong), &raw).is_err(), "{wrong}");
    }
    for (key, value) in [("owner", "other"), ("repo", "other"), ("rev", "main")] {
        let mut changed = named.clone();
        changed["nodes"]["helpers_2"]["locked"][key] = json!(value);
        assert!(reconcile(&source(query), &changed.to_string()).is_err());
    }
    // The repository name cannot double as a ref when original.ref is absent.
    assert!(reconcile(&source("github:tools?ref=helpers"), &lock().to_string()).is_err());
}

#[test]
fn rejects_ambiguous_or_malformed_github_names_even_when_identical() {
    for name in [
        "",
        "HEAD",
        "deadbeef",
        REV,
        ".hidden",
        "1234567",
        "1deadbeef-cafe",
        ".24",
        "24.",
        "24..05",
        "24.05/branch",
        "-flag",
        "a..b",
        "a.",
        "a.lock",
        "a/b",
        "a%2Fb",
        "a?dir=sub",
        "a#b",
        "a b",
        &"x".repeat(256),
    ] {
        let mut named = lock();
        named["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        let source = ROOT.replace("helpers", &format!("helpers/{name}"));
        assert!(
            matches!(
                reconcile(&source, &named.to_string()),
                Err(Error::UnsupportedSource(_))
            ),
            "{name}"
        );
    }
}

#[test]
fn github_names_never_replace_lock_pins() {
    let source = ROOT.replace("helpers", "helpers/main");
    let mut named = lock();
    named["nodes"]["helpers_2"]["original"]["ref"] = json!("main");
    for key in ["rev", "narHash"] {
        let mut missing = named.clone();
        missing["nodes"]["helpers_2"]["locked"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert!(reconcile(&source, &missing.to_string()).is_err());
    }
    for (section, key, value) in [
        ("original", "rev", json!(REV)),
        ("original", "ref", json!(true)),
        ("locked", "ref", json!("main")),
        ("locked", "rev", json!("0".repeat(40))),
        ("locked", "rev", json!("main")),
        ("locked", "narHash", json!("sha256-invalid")),
    ] {
        let mut invalid = named.clone();
        invalid["nodes"]["helpers_2"][section][key] = value;
        assert!(reconcile(&source, &invalid.to_string()).is_err());
    }
    let raw = named.to_string();
    // The declaration and the lock must name the same forge.
    assert!(reconcile(&source.replace("github", "gitlab"), &raw).is_err());
    assert!(reconcile(&source, &raw.replace("github", "gitlab")).is_err());
    assert!(
        reconcile(
            &source,
            &raw.replace(r#""ref":"main""#, r#""ref":"other","ref":"main""#)
        )
        .is_err()
    );
}

#[test]
fn implicit_flake_utils_requires_the_exact_indirect_pin_and_required_argument() {
    let source = "{ outputs = { self, flake-utils, ... }: {}; }";
    let mut graph = lock();
    graph["nodes"]["app"]["inputs"] = json!({"flake-utils":"helpers_2"});
    let node = &mut graph["nodes"]["helpers_2"];
    node["original"] = json!({"type":"indirect","id":"flake-utils"});
    node["locked"]["owner"] = json!("numtide");
    node["locked"]["repo"] = json!("flake-utils");
    let lock = graph.to_string();
    assert_eq!(reconcile(source, &lock).unwrap(), resolve(&lock).unwrap());
    for pattern in ["{ self, ... }", "{ self, flake-utils ? null, ... }", "args"] {
        let changed = source.replace("{ self, flake-utils, ... }", pattern);
        assert!(reconcile(&changed, &lock).is_err(), "{changed}");
    }
    for (part, key, value) in [
        ("original", "id", json!("other")),
        ("original", "type", json!("github")),
        ("original", "ref", json!("main")),
        ("original", "dir", json!("sub")),
        ("locked", "owner", json!("other")),
        ("locked", "repo", json!("other")),
        ("locked", "type", json!("gitlab")),
        ("locked", "dir", json!("sub")),
    ] {
        let mut changed = graph.clone();
        changed["nodes"]["helpers_2"][part][key] = value;
        assert!(
            reconcile(source, &changed.to_string()).is_err(),
            "{part}.{key}"
        );
    }
    let mut other = graph.clone();
    other["nodes"]["app"]["inputs"] = json!({"alias":"helpers_2"});
    assert!(reconcile(&source.replace("flake-utils", "alias"), &other.to_string()).is_err());
    graph["nodes"]["helpers_2"]["flake"] = json!(false);
    assert!(reconcile(source, &graph.to_string()).is_err());
}

#[test]
fn bare_nixpkgs_requires_a_matching_indirect_pin_without_a_ref() {
    let root = "{ outputs = { self, nixpkgs }: {}; }";
    let mut graph = lock();
    graph["nodes"]["app"]["inputs"] = json!({"nixpkgs":"helpers_2"});
    let node = &mut graph["nodes"]["helpers_2"];
    node["original"] = json!({"type":"indirect","id":"nixpkgs"});
    node["locked"]["owner"] = json!("NixOS");
    node["locked"]["repo"] = json!("nixpkgs");
    let lock = graph.to_string();
    reconcile(root, &lock).unwrap();
    let explicit = flake(r#"nixpkgs.url = "nixpkgs";"#);
    reconcile(&explicit, &lock).unwrap();
    assert!(reconcile(&flake(r#"nixpkgs.url = "nixpkgs/main";"#), &lock).is_err());
    for (part, key, value) in [
        ("original", "ref", json!("main")),
        ("original", "ref", json!(false)),
        ("original", "id", json!("flake-utils")),
        ("original", "rev", json!(REV)),
        ("locked", "owner", json!("numtide")),
        ("locked", "repo", json!("other")),
        ("locked", "dir", json!("sub")),
        ("locked", "rev", json!("0".repeat(40))),
    ] {
        let mut changed = graph.clone();
        changed["nodes"]["helpers_2"][part][key] = value;
        for source in [root, &explicit] {
            assert!(
                reconcile(source, &changed.to_string()).is_err(),
                "{part}.{key}"
            );
        }
    }
}

#[test]
fn nixpkgs_shorthand_requires_the_exact_indirect_ref_and_official_forge_pin() {
    let input = |url: &str| flake(&format!(r#"lib.url = "{url}";"#));
    let root = input("nixpkgs/nixos-unstable");
    let mut lock = lock();
    let node = &mut lock["nodes"]["helpers_2"];
    node["original"] = json!({"type":"indirect", "id":"nixpkgs", "ref":"nixos-unstable"});
    node["locked"]["owner"] = json!("NixOS");
    node["locked"]["repo"] = json!("nixpkgs");
    let text = lock.to_string();
    assert_eq!(reconcile(&root, &text).unwrap(), resolve(&text).unwrap());
    for url in [
        "nixpkgs",
        "nixpkgs/stable",
        "flake:nixpkgs/nixos-unstable",
        "github:NixOS/nixpkgs/nixos-unstable",
    ] {
        assert!(reconcile(&input(url), &text).is_err(), "{url}");
    }
    for (kind, key, value) in [
        ("original", "id", json!("custom")),
        ("original", "ref", json!(false)),
        ("original", "rev", json!(REV)),
        ("original", "dir", json!("subdir")),
        ("locked", "type", json!("gitlab")),
        ("locked", "owner", json!("other")),
        ("locked", "repo", json!("other")),
        ("locked", "dir", json!("subdir")),
        ("locked", "rev", json!("0".repeat(40))),
    ] {
        let mut changed = lock.clone();
        changed["nodes"]["helpers_2"][kind][key] = value;
        assert!(
            reconcile(&root, &changed.to_string()).is_err(),
            "{kind}.{key}"
        );
    }
    for name in ["", "HEAD", "../other", "abc123", "main?dir=foo"] {
        lock["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        assert!(reconcile(&input(&format!("nixpkgs/{name}")), &lock.to_string()).is_err());
    }
}

#[test]
fn github_revision_query_requires_the_exact_original_pin() {
    let mut pin = lock();
    pin["nodes"]["helpers_2"]["original"]["rev"] = json!(REV);
    let locked = pin.to_string();
    let source = |url: &str| ROOT.replace("github:tools/helpers", url);
    let query = format!("github:tools/helpers?rev={REV}");
    let graph = reconcile(&source(&query), &locked).unwrap();
    assert_eq!(graph, resolve(&locked).unwrap());
    assert!(reconcile(&source(&query), &lock().to_string()).is_err());
    for wrong in [
        format!("{query}&rev={REV}"),
        format!("{query}?rev={REV}"),
        format!("{query}&dir=lib"),
        format!("{query}&host=elsewhere"),
        format!("github:tools/helpers/{REV}?rev={REV}"),
        format!("github:tools/helpers?dir=lib&rev={REV}"),
        format!("github:tools/helpers?ref={REV}"),
        query.replace(REV, &REV[..12]),
        query.replace(REV, &REV.to_uppercase()),
        query.replace(REV, &"1".repeat(40)),
        query.replace("tools", "other"),
        query.replace("?rev=", "%3Frev%3D"),
    ] {
        assert!(reconcile(&source(&wrong), &locked).is_err(), "{wrong}");
    }
    let mut directory = lock();
    for key in ["locked", "original"] {
        directory["nodes"]["helpers_2"][key]["dir"] = json!(format!("lib/{REV}"));
    }
    assert!(
        reconcile(
            &source(&format!("github:tools/helpers?dir=lib?rev={REV}")),
            &directory.to_string()
        )
        .is_err()
    );
    for key in ["locked", "original"] {
        pin["nodes"]["helpers_2"][key]["type"] = json!("gitlab");
    }
    let gitlab = query.replace("github:", "gitlab:");
    assert!(reconcile(&source(&gitlab), &pin.to_string()).is_ok());
    assert!(reconcile(&source(&gitlab), &locked).is_err());
    assert!(reconcile(&source(&query), &pin.to_string()).is_err());
}

#[test]
fn github_revision_query_cannot_use_the_repository_name_as_a_revision() {
    let mut pin = lock();
    let repo = "1".repeat(40);
    for key in ["locked", "original"] {
        pin["nodes"]["helpers_2"][key]["repo"] = json!(repo);
    }
    let locked = pin.to_string();
    let source = |suffix: &str| ROOT.replace("tools/helpers", suffix);
    assert!(reconcile(&source(&format!("tools/{repo}")), &locked).is_ok());
    assert!(reconcile(&source(&format!("tools?rev={repo}")), &locked).is_err());
    pin["nodes"]["helpers_2"]["original"]["rev"] = json!(REV);
    assert!(
        reconcile(
            &source(&format!("tools/{repo}?rev={REV}")),
            &pin.to_string()
        )
        .is_ok()
    );
}

fn git_lock(url: &str) -> Value {
    let mut graph = lock();
    let node = &mut graph["nodes"]["helpers_2"];
    node["original"] = json!({"type":"git","url":url});
    node["locked"] = json!({"type":"git","url":url,"rev":REV,"narHash":node["locked"]["narHash"]});
    graph
}

#[test]
fn git_declarations_bind_the_transport_and_explicit_options() {
    let url = "https://github.com/tools/helpers.git";
    let root = ROOT.replace("github:tools/helpers", &format!("git+{url}"));
    let graph = git_lock(url);
    reconcile(&root, &graph.to_string()).unwrap();
    assert!(reconcile(ROOT, &graph.to_string()).is_err());
    assert!(reconcile(&root, &lock().to_string()).is_err());
    assert!(reconcile(&root.replace(".git\"", "\""), &graph.to_string()).is_err());
    for (key, value, query) in [
        ("rev", json!(REV), REV),
        ("ref", json!("main"), "main"),
        ("shallow", json!(true), "1"),
    ] {
        let source = root.replace(url, &format!("{url}?{key}={query}"));
        let mut graph = graph.clone();
        graph["nodes"]["helpers_2"]["original"][key] = value.clone();
        if key == "rev" {
            graph["nodes"]["helpers_2"]["locked"][key] = json!("1".repeat(40));
        }
        assert!(reconcile(&source, &graph.to_string()).is_err());
        graph["nodes"]["helpers_2"]["locked"][key] = value;
        reconcile(&source, &graph.to_string()).unwrap();
        assert!(reconcile(&root, &graph.to_string()).is_err());
    }
}

#[test]
fn git_evaluation_rejects_unsupported_hosts_paths_and_pin_changes() {
    for path in [
        "user@github.com/tools/helpers",
        "github.com/tools/repo?ref=main",
    ] {
        let url = format!("https://{path}");
        let root = ROOT.replace("github:tools/helpers", &format!("git+{url}"));
        assert!(
            reconcile(&root, &git_lock(&url).to_string()).is_err(),
            "{path}"
        );
    }
    for url in [
        "file://relative/helpers",
        "file://host/helpers",
        "file:///helpers?ref=main",
        "file:///helpers#frag",
    ] {
        let root = ROOT.replace("github:tools/helpers", &format!("git+{url}"));
        assert!(
            reconcile(&root, &git_lock(url).to_string()).is_err(),
            "{url}"
        );
    }
    for url in ["https://example.org/tools/helpers", "file:///work/helpers"] {
        let root = ROOT.replace("github:tools/helpers", &format!("git+{url}"));
        let plan = reconcile(&root, &git_lock(url).to_string()).unwrap();
        let source = plan.nodes["helpers_2"].source.as_ref().unwrap();
        assert_eq!(source.forge, jdix_nix_eval::locked_inputs::Forge::Git);
        assert_eq!(source.repo, url);
        for reference in ["refs/heads/main", "release/v1.0"] {
            let mut graph = git_lock(url);
            graph["nodes"]["helpers_2"]["original"]["ref"] = json!(reference);
            graph["nodes"]["helpers_2"]["locked"]["ref"] = json!(reference);
            let source = root.replace(url, &format!("{url}?ref={reference}"));
            reconcile(&source, &graph.to_string()).unwrap();
        }
    }
    let url = "https://github.com/tools/helpers";
    let root = ROOT.replace("github:tools/helpers", &format!("git+{url}"));
    for (key, value) in [
        ("url", json!("https://github.com/tools/other")),
        ("rev", json!("0".repeat(40))),
        ("dir", json!("sub")),
        ("submodules", json!(true)),
        ("shallow", json!(true)),
        ("allRefs", json!(true)),
    ] {
        let mut graph = git_lock(url);
        graph["nodes"]["helpers_2"]["locked"][key] = value;
        assert!(reconcile(&root, &graph.to_string()).is_err(), "{key}");
    }
}

#[test]
fn github_archive_refs_require_the_exact_declaration_and_a_full_lock_pin() {
    for name in ["pull/41/head", "pull/41/merge", &REV[..12], &REV[..39]] {
        let mut graph = lock();
        graph["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        let source = ROOT.replace("helpers", &format!("helpers/{name}"));
        let text = graph.to_string();
        assert_eq!(reconcile(&source, &text).unwrap(), resolve(&text).unwrap());
        let query = ROOT.replace("helpers", &format!("helpers?ref={name}"));
        assert_eq!(reconcile(&query, &text).unwrap(), resolve(&text).unwrap());
        for suffix in ["&dir=sub", "&ref=main", "?ref=main", "/extra"] {
            let wrong = ROOT.replace("helpers", &format!("helpers?ref={name}{suffix}"));
            assert!(reconcile(&wrong, &text).is_err(), "{wrong}");
        }
        assert!(reconcile(ROOT, &text).is_err());
        assert!(reconcile(&ROOT.replace("helpers", "helpers/pull/42/merge"), &text).is_err());
        for rev in [name, &"0".repeat(40)] {
            graph["nodes"]["helpers_2"]["locked"]["rev"] = json!(rev);
            assert!(reconcile(&source, &graph.to_string()).is_err());
        }
    }
    for name in [
        "pull/0/merge",
        "pull/01/head",
        "pull/+1/head",
        "pull//merge",
        "pull/1/..",
        "pull/2/head/",
        "pull/42/merge?dir=x",
        "pull/2/junk",
        "pull/1/%2f",
        "pull/18446744073709551616/head",
        &REV[..11],
        "abcdef012345",
    ] {
        let mut graph = lock();
        graph["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        let source = ROOT.replace("helpers", &format!("helpers/{name}"));
        assert!(reconcile(&source, &graph.to_string()).is_err(), "{name}");
    }
}

#[test]
fn systems_indirect_accepts_only_the_pinned_default_repository() {
    bare_indirect_input("systems", "nix-systems", "default");
}

#[test]
fn flake_parts_indirect_accepts_only_the_pinned_official_repository() {
    bare_indirect_input("flake-parts", "hercules-ci", "flake-parts");
}

fn bare_indirect_input(id: &str, owner: &str, repo: &str) {
    let mut graph = lock();
    graph["nodes"]["app"]["inputs"] = json!({id:"helpers_2"});
    let node = &mut graph["nodes"]["helpers_2"];
    node["original"] = json!({"type":"indirect","id":id});
    node["locked"]["owner"] = json!(owner);
    node["locked"]["repo"] = json!(repo);
    for source in [
        format!(r#"{{ inputs.{id}.url = "{id}"; outputs = args: {{}}; }}"#),
        format!("{{ outputs = {{ self, {id} }}: {{}}; }}"),
    ] {
        assert_eq!(
            reconcile(&source, &graph.to_string()).unwrap(),
            resolve(&graph.to_string()).unwrap()
        );
        for (part, key, value) in [
            ("original", "id", "other"),
            ("original", "ref", "main"),
            ("locked", "type", "gitlab"),
            ("locked", "owner", "demo"),
            ("locked", "repo", "other"),
            ("locked", "dir", "sub"),
        ] {
            let mut other = graph.clone();
            other["nodes"]["helpers_2"][part][key] = json!(value);
            assert!(
                reconcile(&source, &other.to_string()).is_err(),
                "{part}.{key}"
            );
        }
    }
}

#[test]
fn indirect_revisions_and_hydra_never_replace_the_locked_identity() {
    for id in ["nixpkgs", "hydra"] {
        let mut graph = lock();
        let node = &mut graph["nodes"]["helpers_2"];
        node["original"] = json!({"type":"indirect","id":id});
        node["locked"]["owner"] = json!("NixOS");
        node["locked"]["repo"] = json!(id);
        let url = if id == "nixpkgs" {
            node["original"]["rev"] = json!(REV);
            format!("{id}/{REV}")
        } else {
            id.to_owned()
        };
        let root = flake(&format!(r#"lib.url = "{url}";"#));
        assert!(reconcile(&root, &graph.to_string()).is_ok());
        for (side, key, value) in [
            ("original", "id", json!("custom")),
            ("locked", "repo", json!("other")),
            ("locked", "owner", json!("other")),
            ("original", "rev", json!("f".repeat(40))),
            ("locked", "rev", json!("0".repeat(40))),
            ("original", "ref", json!("main")),
        ] {
            let mut bad = graph.clone();
            bad["nodes"]["helpers_2"][side][key] = value;
            assert!(
                reconcile(&root, &bad.to_string()).is_err(),
                "{id} {side}.{key}"
            );
        }
    }
}

#[test]
fn dotted_input_names_and_release_branches_are_literal() {
    let mut graph = lock();
    graph["nodes"]["app"]["inputs"] = json!({"lib.3":"helpers_2"});
    let source = |name: &str| flake(&format!(r#""lib.3".url = "github:tools/helpers/{name}";"#));
    graph["nodes"]["helpers_2"]["original"]["ref"] = json!("release/8.6.5-iohk");
    let text = graph.to_string();
    let root = source("release/8.6.5-iohk");
    assert!(reconcile(&root, &text).is_ok());
    assert!(reconcile(&root.replace("\"lib.3\"", "lib.3"), &text).is_err());
    assert!(reconcile(&source("release/8.6.6-iohk"), &text).is_err());
    for name in [
        "release/..",
        "release/8.x.lock",
        "release/8/other",
        "release/8.x.",
        "release/9?dir=x",
    ] {
        graph["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        assert!(reconcile(&source(name), &graph.to_string()).is_err());
    }
}

#[test]
fn a_forge_url_can_name_only_the_default_host() {
    for (forge, owner, host, other) in [
        ("github", "tools", "github.com", "example.org"),
        ("gitlab", "tools", "gitlab.com", "gitlab.example.org"),
        ("sourcehut", "~tools", "git.sr.ht", "hg.sr.ht"),
    ] {
        let mut lock = lock();
        let node = &mut lock["nodes"]["helpers_2"];
        for key in ["original", "locked"] {
            node[key]["type"] = json!(forge);
            node[key]["owner"] = json!(owner);
        }
        let url = |rest: &str| flake(&format!(r#"lib.url = "{forge}:{rest}";"#));
        let plain = lock.to_string();
        let mut named = lock.clone();
        named["nodes"]["helpers_2"]["original"]["ref"] = json!("main");
        let named = named.to_string();
        for (raw, suffix) in [(&plain, ""), (&named, "/main"), (&named, "?ref=main")] {
            let source = url(&format!("//{host}/{owner}/helpers{suffix}"));
            assert_eq!(reconcile(&source, raw).unwrap(), resolve(raw).unwrap());
            for wrong in [
                format!("//{other}/{owner}/helpers{suffix}"),
                format!("//user@{host}/{owner}/helpers{suffix}"),
                format!("//{host}:443/{owner}/helpers{suffix}"),
                format!("///{owner}/helpers{suffix}"),
                format!("//{host}//{owner}/helpers{suffix}"),
                format!("//{host}//{host}/{owner}/helpers{suffix}"),
                format!("//{host}/{owner}/other{suffix}"),
                format!("//{host}/{owner}/helpers{suffix}/extra"),
                format!("//{owner}/helpers{suffix}"),
            ] {
                assert_eq!(
                    reconcile(&url(&wrong), raw),
                    Err(Error::DeclarationMismatch("lib".into())),
                    "{forge}:{wrong}"
                );
            }
        }
        // A branch is still not a missing ref, and neither is a revision.
        for suffix in ["/main".to_string(), format!("/{REV}")] {
            let source = url(&format!("//{host}/{owner}/helpers{suffix}"));
            assert!(reconcile(&source, &plain).is_err(), "{forge}{suffix}");
        }
    }
}

#[test]
fn matches_sourcehut_url_ref_rev_and_dir_declarations() {
    let mut graph = lock();
    let node = &mut graph["nodes"]["helpers_2"];
    for key in ["original", "locked"] {
        node[key]["type"] = json!("sourcehut");
        node[key]["owner"] = json!("~tools");
    }
    assert!(
        reconcile(
            &flake(r#"lib.url = "sourcehut:~tools/helpers";"#),
            &graph.to_string()
        )
        .is_ok()
    );
    assert!(
        reconcile(
            &flake(r#"lib.url = "sourcehut:tools/helpers";"#),
            &graph.to_string()
        )
        .is_err()
    );

    let mut with_ref = graph.clone();
    with_ref["nodes"]["helpers_2"]["original"]["ref"] = json!("main");
    for url in [
        "sourcehut:~tools/helpers/main",
        "sourcehut:~tools/helpers?ref=main",
    ] {
        assert!(
            reconcile(
                &flake(&format!(r#"lib.url = "{url}";"#)),
                &with_ref.to_string()
            )
            .is_ok(),
            "{url}"
        );
    }
    assert!(
        reconcile(
            &flake(r#"lib.url = "sourcehut:~tools/helpers/other";"#),
            &with_ref.to_string()
        )
        .is_err()
    );

    let mut with_rev = graph.clone();
    with_rev["nodes"]["helpers_2"]["original"]["rev"] = json!(REV);
    for url in [
        format!("sourcehut:~tools/helpers/{REV}"),
        format!("sourcehut:~tools/helpers?rev={REV}"),
    ] {
        assert!(
            reconcile(
                &flake(&format!(r#"lib.url = "{url}";"#)),
                &with_rev.to_string()
            )
            .is_ok(),
            "{url}"
        );
    }

    let mut with_dir = graph.clone();
    for key in ["original", "locked"] {
        with_dir["nodes"]["helpers_2"][key]["dir"] = json!("pkgs/tools");
    }
    assert!(
        reconcile(
            &flake(r#"lib.url = "sourcehut:~tools/helpers?dir=pkgs/tools";"#),
            &with_dir.to_string()
        )
        .is_ok()
    );
}
