#[path = "declarations/hosts.rs"]
mod hosts;
#[path = "declarations/structured.rs"]
mod structured;

use jdix_nix_eval::locked_inputs::{Error, reconcile, resolve};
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
            Err(Error::InvalidSource(_) | Error::UnsupportedSource(_) | Error::ReplacedInput(_))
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

#[test]
fn an_https_archive_needs_a_matching_tarball_lock() {
    let lock = lock();
    let url = "https://example.org/helpers.tar.zst";
    let source = flake(&format!(r#"lib.url = "{url}";"#));
    assert_eq!(
        reconcile(&source, &lock.to_string()),
        Err(Error::DeclarationMismatch("lib".into()))
    );

    let mut tarball_lock = lock;
    let pin = &mut tarball_lock["nodes"]["helpers_2"];
    let hash = pin["locked"]["narHash"].clone();
    pin["original"] = json!({"type": "tarball", "url": url});
    // The lock can repeat a plain URL, but not one with a query.
    let queried = format!("{url}?x=1");
    pin["locked"] = json!({"type": "tarball", "url": queried, "narHash": hash});
    assert!(matches!(
        reconcile(&source, &tarball_lock.to_string()),
        Err(Error::ReplacedInput(_))
    ));
    tarball_lock["nodes"]["helpers_2"]["locked"]["url"] = json!(url);
    reconcile(&source, &tarball_lock.to_string()).unwrap();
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

// Nix records an archive without the prefix that names its type.
#[test]
fn a_tarball_prefix_names_the_same_archive() {
    let hash = "sha256-NB5oMeGIWt0KOJHHbV/SfRqHjI6D/OQWHUj80Iz8glA=";
    for path in ["demo/lib/tar.gz/refs/heads/main", "demo/lib/main.tar.gz"] {
        let url = format!("https://codeload.example.org/{path}");
        let lock = |kind: &str| {
            json!({"version":7,"root":"root","nodes":{
                "root":{"inputs":{"lib":"src"}},
                "src":{"original":{"type":kind,"url":url},
                    "locked":{"type":kind,"url":url,"narHash":hash}}}})
            .to_string()
        };
        let source = |url: &str, more: &str| {
            format!(
                r#"{{ inputs.lib = {{ url = "{url}"; {more} }}; outputs = {{ self, lib }}: {{}}; }}"#
            )
        };
        let declared = format!("tarball+{url}");
        let graph = reconcile(&source(&url, ""), &lock("tarball")).unwrap();
        for more in ["", "flake = false;"] {
            let source = source(&declared, more);
            assert_eq!(reconcile(&source, &lock("tarball")).unwrap(), graph);
            // The prefix never names a file.
            assert!(reconcile(&source, &lock("file")).is_err());
        }
        for other in [
            format!("{declared}x"),
            format!("tarball+{declared}"),
            format!("file+{url}"),
            declared.replace("https:", "http:"),
        ] {
            assert!(
                matches!(
                    reconcile(&source(&other, ""), &lock("tarball")),
                    Err(Error::DeclarationMismatch(_))
                ),
                "{other}"
            );
        }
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
        // Tags and branches that start with a capital.
        "V3.0",
        "V3",
        "Release-24.05",
        "Main",
        // Dated snapshots.
        "2026-09-23",
        "refs/tags/v0.5.0.0",
        "refs/tags/2026-09-23",
        "refs/heads/main",
        // Branches and tags with slashes.
        "nicolas/flake",
        "jl/sre-11.2.0",
        "release/uniond/v1.0.0",
        "24.05/branch",
        "Team/Fix_1",
        "deadbeef/fix",
        "refs/heads/feat/build",
        "refs/tags/a/b",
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
            "/2026-09-24",
            "/refs/tags/v0.5.0.1",
            "/v0.5.0.0",
            "?ref=main",
            "/nicolas",
            "/flake",
            "/nicolas/flakes",
            "/nicolas/flake/other",
            "/refs/heads/nicolas/flake",
            "?ref=nicolas%2Fflake",
            "/feat/build",
        ] {
            let source = ROOT.replace("helpers", &format!("helpers{wrong}"));
            assert_eq!(
                reconcile(&source, &raw),
                Err(Error::DeclarationMismatch("lib".into()))
            );
        }
    }
}

// Nix 2.36.0 stores `?ref=FULL_REV` as `original.ref`, and `/FULL_REV` and
// `?rev=FULL_REV` as `original.rev`. It relocks when the two differ.
#[test]
fn a_github_ref_that_spells_the_locked_revision_stays_distinct_from_a_revision() {
    let graph = resolve(&lock().to_string()).unwrap();
    let fields = |key: &str, value: &str| {
        ROOT.replace(
            r#"inputs.lib.url = "github:tools/helpers";"#,
            &format!(
                r#"inputs.lib = {{ type = "github"; owner = "tools"; repo = "helpers"; {key} = "{value}"; }};"#
            ),
        )
    };
    let url = |suffix: String| ROOT.replace("helpers", &format!("helpers{suffix}"));
    let as_ref = [url(format!("?ref={REV}")), fields("ref", REV)];
    let as_rev = [
        url(format!("/{REV}")),
        url(format!("?rev={REV}")),
        fields("rev", REV),
    ];
    let pinned = |key: &str, value: &str| {
        let mut lock = lock();
        lock["nodes"]["helpers_2"]["original"][key] = json!(value);
        lock
    };
    for (key, right, wrong) in [
        ("ref", &as_ref[..], &as_rev[..]),
        ("rev", &as_rev[..], &as_ref[..]),
    ] {
        let raw = pinned(key, REV).to_string();
        for source in right {
            assert_eq!(reconcile(source, &raw).unwrap(), graph, "{source}");
        }
        for source in wrong.iter().chain([
            &ROOT.to_string(),
            &url(format!("?ref={}", &REV[..12])),
            &url(format!("?ref={REV}&dir=sub")),
            &url(format!("?ref=refs/heads/{REV}")),
        ]) {
            assert_eq!(
                reconcile(source, &raw),
                Err(Error::DeclarationMismatch("lib".into())),
                "{source}"
            );
        }
    }

    // A directory is separate from the ref, in either order.
    let sub = |key: &str| {
        let mut lock = pinned(key, REV);
        for kind in ["original", "locked"] {
            lock["nodes"]["helpers_2"][kind]["dir"] = json!("sub");
        }
        lock.to_string()
    };
    let with_dir = |source: &str| source.replace(" };", r#" dir = "sub"; };"#);
    let as_ref_dir = [
        url(format!("?ref={REV}&dir=sub")),
        url(format!("?dir=sub&ref={REV}")),
        with_dir(&as_ref[1]),
    ];
    let as_rev_dir = [url(format!("/{REV}?dir=sub")), with_dir(&as_rev[2])];
    for (key, right, wrong) in [
        ("ref", &as_ref_dir[..], &as_rev_dir[..]),
        ("rev", &as_rev_dir[..], &as_ref_dir[..]),
    ] {
        let raw = sub(key);
        for source in right {
            assert_eq!(
                reconcile(source, &raw).unwrap(),
                resolve(&raw).unwrap(),
                "{source}"
            );
            assert!(reconcile(source, &pinned(key, REV).to_string()).is_err());
        }
        for source in wrong.iter().chain(&as_ref).chain(&as_rev).chain([
            &url("?dir=sub".into()),
            &url(format!("?ref={REV}&dir=other")),
            &url(format!("?dir=other&ref={REV}")),
            &url(format!("?dir=sub&ref={}", &REV[..12])),
            &url(format!("?dir=sub&ref={REV}&dir=sub")),
            &url(format!("?dir=sub&ref={REV}&ref={REV}")),
            &url(format!("?dir=sub&dir=sub&ref={REV}")),
        ]) {
            assert_eq!(
                reconcile(source, &raw),
                Err(Error::DeclarationMismatch("lib".into())),
                "{source}"
            );
        }
    }

    // The ref must be the very commit that the lock pins.
    let other = REV.chars().rev().collect::<String>();
    assert_ne!(other, REV);
    for name in [&other, &REV.to_uppercase(), &format!("{REV}0")] {
        assert!(
            reconcile(
                &url(format!("?ref={name}")),
                &pinned("ref", name).to_string()
            )
            .is_err()
        );
    }
    let mut both = pinned("ref", REV);
    both["nodes"]["helpers_2"]["original"]["rev"] = json!(REV);
    assert!(reconcile(&as_ref[0], &both.to_string()).is_err());
    let mut null = pinned("ref", &"0".repeat(40));
    null["nodes"]["helpers_2"]["locked"]["rev"] = json!("0".repeat(40));
    assert!(reconcile(&url(format!("?ref={}", "0".repeat(40))), &null.to_string()).is_err());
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
fn slashes_after_a_github_path_change_nothing_else_about_the_declaration() {
    let source = |url: &str| ROOT.replace("github:tools/helpers", url);
    let locked = |fields: &[(&str, &str, &str)]| {
        let mut lock = lock();
        for (kind, key, text) in fields {
            lock["nodes"]["helpers_2"][kind][key] = json!(text);
        }
        lock.to_string()
    };
    let dir = [("original", "dir", "sub"), ("locked", "dir", "sub")];
    let bare = locked(&[]);
    let named = locked(&[("original", "ref", "main")]);
    let pinned = locked(&[("original", "rev", REV)]);
    let subdir = locked(&dir);
    let named_subdir = locked(&[dir[0], dir[1], ("original", "ref", "main")]);
    let rev = format!("github:tools/helpers/{REV}");
    for (lock, base, query) in [
        (&bare, "github:tools/helpers", ""),
        (&named, "github:tools/helpers/main", ""),
        (&named, "github:tools/helpers", "?ref=main"),
        (&pinned, rev.as_str(), ""),
        (&subdir, "github:tools/helpers", "?dir=sub"),
        (&named_subdir, "github:tools/helpers/main", "?dir=sub"),
    ] {
        for slashes in ["/", "//"] {
            let url = format!("{base}{slashes}{query}");
            assert_eq!(
                reconcile(&source(&url), lock).unwrap(),
                resolve(lock).unwrap(),
                "{url}"
            );
        }
    }
    // The rest of the URL must still match the lock entry.
    for (lock, url) in [
        (&bare, "github:tools/helpers/?dir=sub"),
        (&bare, "github:tools/helpers/main/"),
        (&bare, "github:tools/other/"),
        (&bare, "github:tools/"),
        (&bare, "github:tools/helpers/%2F"),
        (&bare, "github:tools/helpers/#"),
        (&bare, "gitlab:tools/helpers/"),
        (&subdir, "github:tools/helpers/"),
        (&subdir, "github:tools/helpers/?dir=other"),
        (&subdir, "github:tools/helpers/?dir=sub/"),
        (&named, "github:tools/helpers/"),
        (&named, "github:tools/helpers/other/"),
        (&named, "github:tools/helpers/main/?dir=sub"),
        (&pinned, "github:tools/helpers/"),
        (&pinned, "github:tools/helpers/a0324d87021b/"),
    ] {
        assert_eq!(
            reconcile(&source(url), lock),
            Err(Error::DeclarationMismatch("lib".into())),
            "{url}"
        );
    }
}

#[test]
fn a_github_ref_with_slashes_never_stands_for_another_source_part() {
    let source = |url: &str| ROOT.replace("github:tools/helpers", url);
    let named = |name: &str, dir: Option<&str>| {
        let mut lock = lock();
        lock["nodes"]["helpers_2"]["original"]["ref"] = json!(name);
        for kind in ["original", "locked"] {
            if let Some(dir) = dir {
                lock["nodes"]["helpers_2"][kind]["dir"] = json!(dir);
            }
        }
        lock.to_string()
    };
    let mismatch = Err(Error::DeclarationMismatch("lib".into()));

    // The directory is separate from a name that contains slashes.
    let lock = named("user/topic", Some("sub"));
    let right = "github:tools/helpers/user/topic?dir=sub";
    assert_eq!(
        reconcile(&source(right), &lock).unwrap(),
        resolve(&lock).unwrap()
    );
    assert_eq!(
        reconcile(&source(right), &named("user/topic", None)),
        mismatch
    );
    for wrong in [
        "github:tools/helpers/user/topic",
        "github:tools/helpers/user/topic?dir=other",
        "github:tools/helpers/user/topic/sub",
        "github:tools/helpers/user?dir=topic/sub",
        "github:tools/helpers?dir=sub",
    ] {
        assert_eq!(reconcile(&source(wrong), &lock), mismatch, "{wrong}");
    }

    // A name can look like another repository's pin. It stays a name.
    let name = format!("other/repo/{REV}");
    let lock = named(&name, None);
    for right in [
        format!("github:tools/helpers/{name}"),
        format!("github:tools/helpers?ref={name}"),
    ] {
        assert_eq!(
            reconcile(&source(&right), &lock).unwrap(),
            resolve(&lock).unwrap()
        );
    }
    let mut pinned = self::lock();
    pinned["nodes"]["helpers_2"]["original"]["rev"] = json!(REV);
    for wrong in [
        format!("github:{name}"),
        format!("github:tools/helpers/{REV}"),
        format!("github:tools/helpers?rev={REV}"),
        format!("github:tools/helpers?rev={name}"),
        format!("github:tools/helpers/repo/{REV}"),
        "github:tools/helpers".into(),
    ] {
        assert_eq!(reconcile(&source(&wrong), &lock), mismatch, "{wrong}");
    }
    assert_eq!(
        reconcile(
            &source(&format!("github:tools/helpers/{name}")),
            &pinned.to_string()
        ),
        mismatch
    );
}

#[test]
fn a_directory_and_a_pin_can_share_a_query_in_either_order() {
    let other = "1123456789abcdef0123456789abcdef01234567";
    for (forge, owner) in [
        ("github", "tools"),
        ("gitlab", "tools"),
        ("sourcehut", "~tools"),
    ] {
        let base = format!("{forge}:{owner}/helpers");
        let source =
            |suffix: &str| ROOT.replace("github:tools/helpers", &format!("{base}{suffix}"));
        for (key, pin, wrong) in [("ref", "v0.45.2", "v0.45.3"), ("rev", REV, other)] {
            let mut plain = lock();
            for kind in ["original", "locked"] {
                plain["nodes"]["helpers_2"][kind]["type"] = json!(forge);
                plain["nodes"]["helpers_2"][kind]["owner"] = json!(owner);
            }
            let mut dir_only = plain.clone();
            for kind in ["original", "locked"] {
                dir_only["nodes"]["helpers_2"][kind]["dir"] = json!("nix/lib");
            }
            let mut raw = dir_only.clone();
            raw["nodes"]["helpers_2"]["original"][key] = json!(pin);
            let raw = raw.to_string();
            for suffix in [
                format!("?dir=nix/lib&{key}={pin}"),
                format!("?{key}={pin}&dir=nix/lib"),
                format!("/{pin}?dir=nix/lib"),
            ] {
                assert_eq!(
                    reconcile(&source(&suffix), &raw).unwrap(),
                    resolve(&raw).unwrap(),
                    "{base}{suffix}"
                );
            }
            for suffix in [
                format!("?{key}={pin}"),
                "?dir=nix/lib".into(),
                format!("?dir=nix&{key}={pin}"),
                format!("?dir=lib&{key}={pin}"),
                format!("?dir=&{key}={pin}"),
                format!("?dir=nix%2Flib&{key}={pin}"),
                format!("?dir=nix/lib&{key}={wrong}"),
                format!("?dir=nix/lib&{key}="),
                format!("?dir=nix/lib&dir=nix/lib&{key}={pin}"),
                format!("?dir=nix/lib&{key}={pin}&dir=nix/lib"),
                format!("?dir=nix/lib&{key}={pin}&{key}={pin}"),
                format!("?dir=nix/lib&{key}={pin}&shallow=1"),
                format!("?dir=nix/lib&{key}={pin}&"),
                format!("?dir=nix/lib?{key}={pin}"),
                format!("/{pin}?dir=nix/lib&{key}={pin}"),
                format!("/{pin}&dir=nix/lib"),
            ] {
                assert!(reconcile(&source(&suffix), &raw).is_err(), "{base}{suffix}");
            }
            // A pin or directory that only the declaration names never matches.
            let suffix = format!("?dir=nix/lib&{key}={pin}");
            plain["nodes"]["helpers_2"]["original"][key] = json!(pin);
            for lock in [plain, dir_only] {
                assert!(reconcile(&source(&suffix), &lock.to_string()).is_err());
            }
        }
    }
}

#[test]
fn rejects_ambiguous_or_malformed_github_names_even_when_identical() {
    for name in [
        "",
        "HEAD",
        "FETCH_HEAD",
        "deadbeef",
        "DEADBEEF",
        "Deadbeef12",
        ".hidden",
        "1234567",
        "1deadbeef-cafe",
        "2026--23",
        "2026-09-",
        "refs/tags/",
        "refs/tags/HEAD",
        "refs/tags/../main",
        "refs/tags/a//b",
        "refs/tags/v1.lock",
        "refs/tags/refs/tags/v1",
        "refs/pull/0/head",
        "refs/pull/01/head",
        "refs/pull/1/other",
        "refs/pull/1",
        "refs/refs/pull/1/head",
        "refs/heads/refs/pull/1/head",
        "refs/notes/main",
        &format!("refs/tags/{REV}"),
        &format!("refs/heads/{}", &REV[..12]),
        &format!("refs/tags/{}", "x".repeat(246)),
        ".24",
        "24.",
        "24..05",
        "-flag",
        "a..b",
        "a.",
        "a.lock",
        "/a",
        "a//b",
        "a/.b",
        "a/../b",
        "a/b..c",
        "a/b.",
        "a.lock/b",
        "a/b.lock",
        "-a/b",
        "a/b c",
        "a/b?dir=sub",
        "a/b@{0}",
        "refs/a",
        "refs/heads/pull/1/head",
        "pull/1",
        "pull/1/other",
        "pull/01/head",
        "pull/fix/head",
        "a/b/",
        "a/\u{1}b",
        "a/\u{7f}b",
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
                Err(Error::UnsupportedSource(_) | Error::ReplacedInput(_))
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
fn implicit_flake_utils_requires_the_exact_indirect_pin_and_an_argument() {
    let source = "{ outputs = { self, flake-utils, ... }: {}; }";
    let mut graph = lock();
    graph["nodes"]["app"]["inputs"] = json!({"flake-utils":"helpers_2"});
    let node = &mut graph["nodes"]["helpers_2"];
    node["original"] = json!({"type":"indirect","id":"flake-utils"});
    node["locked"]["owner"] = json!("numtide");
    node["locked"]["repo"] = json!("flake-utils");
    let lock = graph.to_string();
    assert_eq!(reconcile(source, &lock).unwrap(), resolve(&lock).unwrap());
    // As in Nix, an argument with a default is an input as well.
    let default = source.replace("flake-utils,", "flake-utils ? throw \"default\",");
    assert_eq!(reconcile(&default, &lock), resolve(&lock));
    for pattern in ["{ self, ... }", "args"] {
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
        for source in [source, &default] {
            assert!(
                reconcile(source, &changed.to_string()).is_err(),
                "{part}.{key}"
            );
        }
    }
    let mut other = graph.clone();
    other["nodes"]["app"]["inputs"] = json!({"alias":"helpers_2"});
    graph["nodes"]["helpers_2"]["flake"] = json!(false);
    for source in [source, &default] {
        assert!(reconcile(&source.replace("flake-utils", "alias"), &other.to_string()).is_err());
        assert!(reconcile(source, &graph.to_string()).is_err());
    }
}

// Checked with Nix 2.36.0, which takes the name as a registry ID and keeps the lock.
#[test]
fn an_input_declared_without_a_source_is_the_registry_input_of_its_name() {
    let lib = pin();
    let parts = json!({
        "inputs": {"nixpkgs-lib": ["lib"]},
        "original": {"type":"indirect","id":"flake-parts"},
        "locked": {"type":"github","owner":"hercules-ci","repo":"flake-parts","rev":REV,
                   "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}
    });
    let graph = json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"lib":"lib","flake-parts":"parts"}}, "lib":lib, "parts":parts
    }});
    let source = |inputs: &str| flake(&format!(r#"lib.url = "github:tools/helpers"; {inputs}"#));
    let follows = r#"flake-parts.inputs.nixpkgs-lib.follows = "lib";"#;
    for inputs in [
        follows,
        r#"flake-parts = { flake = true; inputs.nixpkgs-lib.follows = "lib"; };"#,
        "flake-parts = { };",
        "flake-parts.flake = true;",
    ] {
        let lock = graph.to_string();
        assert_eq!(
            reconcile(&source(inputs), &lock),
            Ok(resolve(&lock).unwrap()),
            "{inputs}"
        );
    }
    let mismatch = Err(Error::DeclarationMismatch("flake-parts".into()));
    for inputs in [
        // Without any declaration, only an outputs argument names an input.
        "",
        r#"flake-parts.follows = "lib";"#,
        r#"flake-parts.inputs.nixpkgs-lib.follows = "flake-parts";"#,
        r#"flake-parts.inputs.nixpkgs-lib.url = "github:tools/helpers";"#,
        r#"flake-parts = { url = "github:hercules-ci/flake-parts"; };"#,
        r#"flake-parts = { type = "indirect"; id = "other"; };"#,
    ] {
        assert_eq!(
            reconcile(&source(inputs), &graph.to_string()),
            mismatch,
            "{inputs}"
        );
    }
    assert!(reconcile(&source("flake-parts.flake = 1;"), &graph.to_string()).is_err());
    for original in [
        json!({"type":"github","owner":"hercules-ci","repo":"flake-parts"}),
        json!({"type":"indirect","id":"flake-parts","ref":"main"}),
        json!({"type":"indirect","id":"flake-parts","rev":REV}),
        json!({"type":"indirect","id":"flake-utils"}),
    ] {
        let mut other = graph.clone();
        other["nodes"]["parts"]["original"] = original.clone();
        assert!(
            reconcile(&source(follows), &other.to_string()).is_err(),
            "{original}"
        );
    }
    let mut other = graph.clone();
    other["nodes"]["parts"]["locked"]["owner"] = json!("demo");
    assert!(reconcile(&source(follows), &other.to_string()).is_err());
    // The ID is the input's name, not that of the locked flake.
    let mut other = graph.clone();
    other["nodes"]["app"]["inputs"] = json!({"lib":"lib","parts":"parts"});
    assert_eq!(
        reconcile(
            &source(r#"parts.inputs.nixpkgs-lib.follows = "lib";"#),
            &other.to_string()
        ),
        Err(Error::DeclarationMismatch("parts".into()))
    );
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
fn indirect_inputs_accept_the_flake_scheme_and_exact_attributes() {
    for (reference, accepted, refused) in [
        (
            json!({}),
            [
                r#"lib.url = "nixpkgs";"#,
                r#"lib.url = "flake:nixpkgs";"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; };"#,
            ],
            [
                r#"lib.url = "flake:other";"#,
                r#"lib.url = "flake:nixpkgs/main";"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; ref = "main"; };"#,
                r#"lib = { type = "indirect"; id = "other"; };"#,
                r#"lib = { type = "github"; id = "nixpkgs"; };"#,
                r#"lib = { id = "nixpkgs"; };"#,
            ],
        ),
        (
            json!({"ref":"main"}),
            [
                r#"lib.url = "nixpkgs/main";"#,
                r#"lib.url = "flake:nixpkgs/main";"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; ref = "main"; };"#,
            ],
            [
                r#"lib.url = "flake:nixpkgs";"#,
                r#"lib.url = "flake:nixpkgs/other";"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; };"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; ref = "other"; };"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; rev = "main"; };"#,
                r#"lib = { type = "indirect"; id = "nixpkgs"; ref = "main"; dir = "x"; };"#,
            ],
        ),
    ] {
        let mut lock = lock();
        let node = &mut lock["nodes"]["helpers_2"];
        node["original"] = json!({"type":"indirect", "id":"nixpkgs"});
        for (key, value) in reference.as_object().unwrap() {
            node["original"][key] = value.clone();
        }
        node["locked"]["owner"] = json!("NixOS");
        node["locked"]["repo"] = json!("nixpkgs");
        let text = lock.to_string();
        for input in accepted {
            assert_eq!(
                reconcile(&flake(input), &text).expect(input),
                resolve(&text).unwrap()
            );
        }
        for input in refused {
            assert!(reconcile(&flake(input), &text).is_err(), "{input}");
        }
    }
    // The scheme belongs to indirect references only.
    let direct = flake(r#"lib.url = "flake:github:demo/helpers";"#);
    assert!(reconcile(&direct, &lock().to_string()).is_err());
}

#[test]
fn every_supported_indirect_id_accepts_an_exact_ref_or_revision() {
    for (id, owner, repo) in [
        ("flake-parts", "hercules-ci", "flake-parts"),
        ("flake-utils", "numtide", "flake-utils"),
        ("hydra", "NixOS", "hydra"),
        ("nixpkgs", "NixOS", "nixpkgs"),
        ("systems", "nix-systems", "default"),
    ] {
        for (key, pin, other) in [("ref", "main", "other"), ("rev", REV, &"f".repeat(40))] {
            let mut graph = lock();
            let node = &mut graph["nodes"]["helpers_2"];
            node["original"] = json!({"type":"indirect", "id":id, key:pin});
            node["locked"]["owner"] = json!(owner);
            node["locked"]["repo"] = json!(repo);
            let text = graph.to_string();
            let inputs = |pin: &str| {
                [
                    format!(r#"lib.url = "{id}/{pin}";"#),
                    format!(r#"lib.url = "flake:{id}/{pin}";"#),
                    format!(r#"lib = {{ type = "indirect"; id = "{id}"; {key} = "{pin}"; }};"#),
                ]
            };
            for input in inputs(pin) {
                assert_eq!(
                    reconcile(&flake(&input), &text).expect(&input),
                    resolve(&text).unwrap()
                );
                for (side, key, value) in [
                    ("original", "id", "custom"),
                    ("original", key, other),
                    ("original", "dir", "sub"),
                    ("locked", "type", "gitlab"),
                    ("locked", "owner", "other"),
                    ("locked", "repo", "other"),
                    ("locked", "dir", "sub"),
                    ("locked", "rev", &"0".repeat(40)),
                ] {
                    let mut bad = graph.clone();
                    bad["nodes"]["helpers_2"][side][key] = json!(value);
                    assert!(
                        reconcile(&flake(&input), &bad.to_string()).is_err(),
                        "{input} {side}.{key}"
                    );
                }
            }
            for input in inputs(other).into_iter().chain([
                format!(r#"lib.url = "{id}";"#),
                format!(r#"lib.url = "github:{owner}/{repo}/{pin}";"#),
            ]) {
                assert!(reconcile(&flake(&input), &text).is_err(), "{input}");
            }
            // A ref together with a revision cannot come from Nix.
            graph["nodes"]["helpers_2"]["original"] =
                json!({"type":"indirect", "id":id, "ref":"main", "rev":REV});
            let both = [
                format!(r#"lib.url = "{id}/main/{REV}";"#),
                format!(
                    r#"lib = {{ type = "indirect"; id = "{id}"; ref = "main"; rev = "{REV}"; }};"#
                ),
            ];
            for input in both {
                assert!(
                    reconcile(&flake(&input), &graph.to_string()).is_err(),
                    "{input}"
                );
            }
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
        "flake:nixpkgs",
        "flake:nixpkgs/stable",
        "flake:flake:nixpkgs/nixos-unstable",
        "FLAKE:nixpkgs/nixos-unstable",
        "flake:github:NixOS/nixpkgs/nixos-unstable",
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
fn git_declarations_select_a_locked_directory() {
    let base = "https://github.com/tools/helpers/";
    let root = |query: &str| {
        ROOT.replace("github:tools/helpers", &format!("git+{base}{query}"))
            .to_string()
    };
    // `named` is the option that older Nix releases leave in both URLs.
    let locked = |named: &str, original: Value, locked: Value| {
        let mut graph = git_lock(&format!("{base}{named}"));
        for (record, dir) in [("original", original), ("locked", locked)] {
            let record = &mut graph["nodes"]["helpers_2"][record];
            record["submodules"] = json!(true);
            if !dir.is_null() {
                record["dir"] = dir;
            }
        }
        graph.to_string()
    };
    let dir = json!("packaging/nix");
    for named in ["", "?dir=packaging/nix"] {
        let graph = locked(named, dir.clone(), dir.clone());
        for query in [
            "?dir=packaging/nix&submodules=1",
            "?submodules=1&dir=packaging/nix",
            // Nix strings drop the backslash of an unknown escape.
            "?dir=packaging\\/nix&submodules=1",
        ] {
            let plan = reconcile(&root(query), &graph).unwrap();
            let source = plan.nodes["helpers_2"].source.as_ref().unwrap();
            assert_eq!(source.dir.as_deref(), Some("packaging/nix"));
            assert_eq!(source.repo, base);
            assert!(source.submodules);
        }
        for query in [
            "?submodules=1",
            "?dir=packaging/nix",
            "?dir=packaging&submodules=1",
            "?dir=packaging/nix/&submodules=1",
            "?dir=packaging%2Fnix&submodules=1",
            "?dir=packaging/nix&dir=packaging/nix&submodules=1",
            "?dir=packaging/nix&submodules=1&x=1",
        ] {
            assert!(reconcile(&root(query), &graph).is_err(), "{query}");
        }
    }
    // Every record has to name the one directory.
    let declared = root("?dir=packaging/nix&submodules=1");
    let other = json!("other");
    for (named, original, pinned) in [
        ("?dir=other", &dir, &dir),
        ("?dir=packaging/nix", &other, &other),
        ("?dir=packaging/nix", &dir, &other),
        ("?dir=packaging/nix", &other, &dir),
        ("?dir=packaging/nix", &dir, &Value::Null),
        ("?dir=packaging/nix", &Value::Null, &dir),
        ("?dir=packaging/nix", &Value::Null, &Value::Null),
        ("", &dir, &other),
        ("", &dir, &Value::Null),
        ("", &Value::Null, &dir),
        ("?dir=packaging/nix&x=1", &dir, &dir),
        ("?x=1&dir=packaging/nix", &dir, &dir),
        ("?x=1", &dir, &dir),
    ] {
        let graph = locked(named, original.clone(), pinned.clone());
        assert!(
            reconcile(&declared, &graph).is_err(),
            "{named} {original} {pinned}"
        );
    }
    // The spelling is free, but it is part of the declaration.
    for spelled in ["/a", "a/", "a//b", "./a"] {
        let graph = locked("", json!(spelled), json!(spelled));
        let plan = reconcile(&root(&format!("?dir={spelled}&submodules=1")), &graph).unwrap();
        let source = plan.nodes["helpers_2"].source.as_ref().unwrap();
        assert_eq!(source.dir.as_deref(), Some(spelled));
        let plain = spelled.trim_matches(['.', '/']).replace("//", "/");
        let declared = root(&format!("?dir={plain}&submodules=1"));
        assert!(reconcile(&declared, &graph).is_err(), "{spelled:?}");
    }
    for bad in ["", "..", "../x", "a/../b", "/../a", "a/..", "a b"] {
        let graph = locked("", json!(bad), json!(bad));
        let declared = root(&format!("?dir={bad}&submodules=1"));
        assert!(reconcile(&declared, &graph).is_err(), "{bad:?}");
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
        ("submodules", json!(false)),
        ("shallow", json!(true)),
        ("allRefs", json!(true)),
    ] {
        let mut graph = git_lock(url);
        graph["nodes"]["helpers_2"]["locked"][key] = value;
        assert!(reconcile(&root, &graph.to_string()).is_err(), "{key}");
    }
    // Only the input's own flake can explain submodules that the URL omits, so
    // evaluation checks that flake. A source without a flake cannot.
    let mut graph = git_lock(url);
    graph["nodes"]["helpers_2"]["locked"]["submodules"] = json!(true);
    reconcile(&root, &graph.to_string()).unwrap();
    graph["nodes"]["helpers_2"]["flake"] = json!(false);
    let declared = format!("inputs.lib.url = \"git+{url}\";");
    let source_only = root.replace(&declared, &format!("{declared} inputs.lib.flake = false;"));
    assert_ne!(source_only, root);
    assert!(reconcile(&source_only, &graph.to_string()).is_err());
    graph["nodes"]["helpers_2"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("submodules");
    reconcile(&source_only, &graph.to_string()).unwrap();
}

#[test]
fn github_archive_refs_require_the_exact_declaration_and_a_full_lock_pin() {
    for name in [
        "pull/41/head",
        "pull/41/merge",
        "refs/pull/41/head",
        "refs/pull/41/merge",
        &REV[..7],
        &REV[..12],
        &REV[..39],
    ] {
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
    // Nix keeps the full and the short name of a pull request apart.
    for (locked, declared) in [
        ("refs/pull/41/head", "pull/41/head"),
        ("pull/41/head", "refs/pull/41/head"),
        ("refs/pull/41/head", "refs/pull/41/merge"),
    ] {
        let mut graph = lock();
        graph["nodes"]["helpers_2"]["original"]["ref"] = json!(locked);
        for form in ["/", "?ref="] {
            let source = ROOT.replace("helpers", &format!("helpers{form}{declared}"));
            assert_eq!(
                reconcile(&source, &graph.to_string()),
                Err(Error::DeclarationMismatch("lib".into())),
                "{form}{declared}"
            );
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
        &REV[..6],
        &REV[1..9],
        &REV[..7].to_uppercase(),
        "deadbee",
        "1234567",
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
        "release/8//other",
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
                format!("//{other}//{owner}/helpers{suffix}"),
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

/// Nix 2.36.0 keeps the lock of `FORGE:OWNER/REPO` for every spelling accepted
/// here, and for the refused ones reports an invalid URL, changes the lock or
/// asks the forge for something else.
#[test]
fn empty_components_of_a_forge_path_are_ignored() {
    for (forge, owner, host) in [
        ("github", "tools", "github.com"),
        ("gitlab", "tools", "gitlab.com"),
        ("sourcehut", "~tools", "git.sr.ht"),
    ] {
        let locked = |fields: &[(&str, &str)]| {
            let mut lock = lock();
            for section in ["original", "locked"] {
                let node = &mut lock["nodes"]["helpers_2"][section];
                node["type"] = json!(forge);
                node["owner"] = json!(owner);
                for (key, text) in fields {
                    if section == "original" || *key == "dir" {
                        node[key] = json!(text);
                    }
                }
            }
            lock.to_string()
        };
        let check = |locator: &str, lock: &str| {
            reconcile(&flake(&format!(r#"lib.url = "{forge}:{locator}";"#)), lock)
        };
        let bare = locked(&[]);
        let named = locked(&[("ref", "main")]);
        let pinned = locked(&[("rev", REV)]);
        let subdir = locked(&[("dir", "sub")]);
        let both = locked(&[("dir", "sub"), ("ref", "main")]);
        let paths = [
            format!("/{owner}/helpers"),
            format!("///{owner}/helpers"),
            format!("////{owner}/helpers"),
            format!("{owner}//helpers"),
            format!("{owner}///helpers"),
            format!("{owner}/helpers/"),
            format!("/{owner}//helpers//"),
            format!("//{host}//{owner}/helpers"),
            format!("//{host}/{owner}//helpers/"),
        ];
        for path in &paths {
            for (lock, rest) in [
                (&bare, String::new()),
                (&named, "/main".into()),
                (&named, "//main/".into()),
                (&named, "?ref=main".into()),
                (&pinned, format!("/{REV}")),
                (&pinned, format!("//{REV}//")),
                (&pinned, format!("?rev={REV}")),
                (&subdir, "?dir=sub".into()),
                (&both, "/main?dir=sub".into()),
                (&both, "?dir=sub&ref=main".into()),
            ] {
                let locator = format!("{path}{rest}");
                assert_eq!(
                    check(&locator, lock).unwrap(),
                    resolve(lock).unwrap(),
                    "{forge}:{locator}"
                );
            }
            // The rest must still match the lock entry.
            for (lock, rest) in [
                (&bare, "/main"),
                (&bare, "?ref=main"),
                (&bare, "?dir=sub"),
                (&bare, "/."),
                (&bare, "/%2F"),
                (&bare, "#"),
                (&named, ""),
                (&named, "/other"),
                (&named, "/main/extra"),
                (&named, "?ref=/main"),
                (&named, "?ref=main/"),
                (&named, "/main?ref=main"),
                (&pinned, ""),
                (&pinned, "/main"),
                (&subdir, ""),
                (&subdir, "?dir=/sub"),
                (&subdir, "?dir=sub/"),
                (&both, "?dir=sub"),
                (&both, "/main"),
            ] {
                let locator = format!("{path}{rest}");
                assert_eq!(
                    check(&locator, lock),
                    Err(Error::DeclarationMismatch("lib".into())),
                    "{forge}:{locator}"
                );
            }
        }
        for (lock, locator) in [
            // The owner is in the place of a host.
            (&bare, format!("//{owner}/helpers")),
            (&named, format!("//{owner}/helpers/main")),
            (&bare, format!("//{owner}/{owner}/helpers")),
            // Only two slashes come before a host.
            (&bare, format!("/{host}/{owner}/helpers")),
            (&bare, format!("///{host}/{owner}/helpers")),
            (&bare, format!("{owner}/./helpers")),
            (&bare, format!("{owner}/%2Fhelpers")),
            (&bare, format!("%2F{owner}/helpers")),
            (&bare, format!("/{owner}/other")),
            (&bare, "/other/helpers".into()),
            (&bare, format!("/{owner}/")),
            (&bare, format!("//{host}")),
            (&bare, "/".into()),
            (&bare, "//".into()),
        ] {
            assert_eq!(
                check(&locator, lock),
                Err(Error::DeclarationMismatch("lib".into())),
                "{forge}:{locator}"
            );
        }
    }
    // Slashes stay significant in any other URL.
    let lock = lock().to_string();
    assert!(reconcile(&flake(r#"lib.url = "/github:tools/helpers";"#), &lock).is_err());
}

#[test]
fn a_slashed_ref_is_read_without_its_empty_components() {
    let mut lock = lock();
    lock["nodes"]["helpers_2"]["original"]["ref"] = json!("user/topic");
    let lock = lock.to_string();
    for (rest, same) in [
        ("/user//topic", true),
        ("//user/topic/", true),
        ("?ref=user/topic", true),
        ("?ref=user//topic", false),
        ("/user%2Ftopic", false),
        ("/usertopic", false),
    ] {
        let source = flake(&format!(r#"lib.url = "github:tools/helpers{rest}";"#));
        assert_eq!(reconcile(&source, &lock).is_ok(), same, "{rest}");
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

// Nix 2.36.0 keeps a lock whose halves differ in case, and compares
// flake.nix with the original half only.
#[test]
fn github_names_ignore_case_only_between_the_halves_of_a_lock_node() {
    let mut data = lock();
    data["nodes"]["helpers_2"]["original"]["owner"] = json!("Tools");
    data["nodes"]["helpers_2"]["original"]["repo"] = json!("Helpers");
    let text = data.to_string();
    let urls = [
        r#"lib.url = "github:Tools/Helpers";"#,
        r#"lib = { type = "github"; owner = "Tools"; repo = "Helpers"; };"#,
    ];
    for declared in urls {
        let source = flake(declared);
        assert_eq!(reconcile(&source, &text).unwrap(), resolve(&text).unwrap());
        for (from, to) in [("Tools", "tools"), ("Helpers", "helpers")] {
            assert_eq!(
                reconcile(&source.replace(from, to), &text),
                Err(Error::DeclarationMismatch("lib".into()))
            );
        }
    }
    // Only ASCII case may differ, and only where the forge ignores it.
    for (key, name) in [
        ("owner", "Other"),
        ("owner", "Tools-"),
        ("repo", "Helper"),
        ("repo", "Helpers.git"),
    ] {
        let mut wrong = data.clone();
        wrong["nodes"]["helpers_2"]["original"][key] = json!(name);
        assert!(
            matches!(
                reconcile(&flake(urls[0]), &wrong.to_string()),
                Err(Error::ReplacedInput(_))
            ),
            "{name}"
        );
    }
    for half in ["original", "locked"] {
        data["nodes"]["helpers_2"][half]["type"] = json!("gitlab");
    }
    assert!(matches!(
        reconcile(
            &flake(r#"lib.url = "gitlab:Tools/Helpers";"#),
            &data.to_string()
        ),
        Err(Error::ReplacedInput(_))
    ));
}

// Nix 2.36.1 stores each of these as `original.ref`, unchanged.
#[test]
fn capitalised_refs_match_exactly_on_every_forge_and_in_the_registry() {
    for name in ["Main", "V3", "Release-24.05"] {
        for (original, url) in [
            (
                json!({"type":"gitlab", "owner":"tools", "repo":"helpers"}),
                "gitlab:tools/helpers",
            ),
            (
                json!({"type":"sourcehut", "owner":"~tools", "repo":"helpers"}),
                "sourcehut:~tools/helpers",
            ),
            (json!({"type":"indirect", "id":"nixpkgs"}), "nixpkgs"),
        ] {
            let mut data = lock();
            let node = &mut data["nodes"]["helpers_2"];
            if original["type"] == "indirect" {
                node["locked"]["owner"] = json!("NixOS");
                node["locked"]["repo"] = json!("nixpkgs");
            } else {
                for key in ["type", "owner"] {
                    node["locked"][key] = original[key].clone();
                }
            }
            node["original"] = original;
            node["original"]["ref"] = json!(name);
            let raw = data.to_string();
            let declared = |name: &str| flake(&format!(r#"lib.url = "{url}/{name}";"#));
            assert_eq!(
                reconcile(&declared(name), &raw).expect(url),
                resolve(&raw).unwrap()
            );
            for other in [&name.to_lowercase(), "HEAD", "Other"] {
                assert!(reconcile(&declared(other), &raw).is_err(), "{url}/{other}");
            }
        }
    }
}
