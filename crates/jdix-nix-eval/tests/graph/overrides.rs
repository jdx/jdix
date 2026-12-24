use super::{
    APP, Error, FlakeInput, HELPERS, LEAF, SYSTEM, json, lock, node, plan_locked_package_graph,
    recipe, resolve, root, trees,
};

#[test]
fn override_uses_the_declaring_flakes_path_and_checks_the_replaced_url() {
    let mut lock = lock();
    lock["nodes"]["node_1"]["inputs"]["consumer"] = json!("node_3");
    lock["nodes"]["node_3"] = node("consumer");
    lock["nodes"]["node_3"]["inputs"]["dep"] = json!(["helpers", "copy"]);
    let lock = lock.to_string();
    let app = root(&APP.replace(
        "value = inputs.direct.value;",
        &recipe("inputs.helpers.value"),
    ));
    let helpers = HELPERS.replace(
        "outputs = { self, shared, copy }: { inherit (copy) value; };",
        r#"inputs.consumer.url = "github:sample/consumer";
           inputs.consumer.inputs.dep.follows = "copy";
           outputs = { self, shared, copy, consumer }: { inherit (consumer) value; };"#,
    );
    let consumer = r#"{
        inputs.dep.url = "github:sample/original";
        outputs = { self, dep }: { inherit (dep) value; };
    }"#;
    let plan = |lock: &str, parent: &str, child: &str| {
        let graph = resolve(lock).unwrap();
        let mut inputs = trees(&graph);
        inputs.get_mut("node_1").unwrap().files = root(parent);
        inputs.insert(
            "node_3".into(),
            FlakeInput {
                source: graph.nodes["node_3"].source.as_ref().unwrap(),
                files: root(child),
            },
        );
        if let Some(library) = graph.nodes.get("node_4") {
            inputs.insert(
                "node_4".into(),
                FlakeInput {
                    source: library.source.as_ref().unwrap(),
                    // Unlike every other leaf, so a test can tell it apart.
                    files: root(&LEAF.replace("ok", "library")),
                },
            );
        }
        plan_locked_package_graph(&app, lock, &inputs, SYSTEM, "default")
    };
    let check = |parent: &str, child: &str| plan(&lock, parent, child);
    // Without the parent's replacement, this lock records the child's own path.
    let kept = helpers.replace("inputs.consumer.inputs.dep.follows = \"copy\";", "");
    let mut own: serde_json::Value = serde_json::from_str(&lock).unwrap();
    own["nodes"]["node_3"]["inputs"] =
        json!({"lib": "node_4", "dep": ["helpers", "consumer", "lib"]});
    own["nodes"]["node_4"] = node("library");
    let own = own.to_string();
    let follows = |path: &str| {
        consumer
            .replace(
                "dep.url = \"github:sample/original\"",
                &format!("lib.url = \"github:sample/library\"; inputs.dep.follows = \"{path}\""),
            )
            .replace("{ self, dep }", "{ self, lib, dep }")
    };
    assert_eq!(
        plan(&own, &kept, &follows("lib")).unwrap().args,
        ["library"]
    );
    for url in [
        "github:sample/original?dir=lib&ref=v0.45.2",
        "gitlab:sample/original?dir=lib&ref=v0.45.2",
        "gitlab:sample/original?ref=v0.45.2&dir=lib",
        "gitlab:sample/original?dir=lib&rev=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original?ref=v0.45.2&dir=lib",
        "github:sample/original?ref=pull/1/head&dir=sub",
        "github:sample/original?dir=lib&rev=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original",
        "git+https://github.com/sample/original",
        "git+https://github.com/sample/original.git?shallow=1",
        "git+https://github.com/sample/original?ref=main",
        "git+https://github.com/sample/original?rev=0123456789abcdef0123456789abcdef01234567",
        "git+https://github.com/sample/original?shallow=1&ref=main",
        "git+https://github.com/sample/original?ref=main&submodules=1",
        "git+https://github.com/sample/original?dir=sub/deep&submodules=1",
        "git+https://example.org/sample/original",
        "git+https://example.org/sample/original?ref=refs/heads/main",
        "git+https://example.org/sample/original?ref=nixos-unstable&shallow=1",
        "git+file:///work/original?ref=release/v1.0",
        "github:sample/original/release-26.05?dir=flakes/library",
        "github:sample/original/pull/41/merge?dir=flakes/library",
        "github:sample/original?ref=pull/41/head",
        "github:sample/original/refs/pull/41/head",
        "github:sample/original?ref=refs/pull/41/merge",
        "github:sample/original/user/topic?dir=flakes/library",
        "github:sample/original?ref=user/topic",
        "github:sample/original/0123456789abcdef",
        "github:sample/original?ref=0123456789abcdef",
        "github:sample/original?ref=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original?ref=0123456789abcdef0123456789abcdef01234567&dir=flakes/library",
        "github:sample/original?dir=flakes/library&ref=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original?ref=0123456&dir=flakes/library",
        "github:sample/original?dir=flakes/library&ref=0123456789abcdef",
        "github:sample/original?rev=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original?dir=flakes/library",
        "github://github.com/sample/original/release-26.05",
        "gitlab://gitlab.com/sample/original?ref=main",
        "sourcehut://git.sr.ht/~sample/original?ref=main",
        "github:/sample/original",
        "github:///sample/original/release-26.05",
        "github:sample//original",
        "github:sample/original//main",
        "github:sample/original/ref//extra",
        "github://github.com//sample/original",
        "gitlab:/sample/original?ref=main",
        "gitlab:/sample//original/main?host=gitlab.example.org",
        "sourcehut:/~sample/original/main/",
        "sourcehut://git.sr.ht//~sample/original",
        "github:sample/original/",
        "github:sample/original//",
        "github:sample/original/?dir=flakes/library",
        "github:sample/original/?ref=release-26.05",
        "github:sample/original/?rev=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original/release-26.05/",
        "github:sample/original/release-26.05/?dir=flakes/library",
        "github:sample/original/0123456789abcdef0123456789abcdef01234567/",
        // easy-template declares FlakeHub ranges that the root replaces.
        "https://flakehub.com/f/NixOS/nixpkgs/0.1",
        "https://flakehub.com/f/ipetkov/crane/*",
        "https://flakehub.com/f/ipetkov/crane/%2A?dir=x",
        "https://example.org/releases/active",
        "https://Example.org/lib.tar.gz",
        "https://[::1]/lib.tar.gz",
        "https://example.org/data.json?version=1&raw=true",
        "file+https://example.org/data.tar.gz",
        "tarball+https://example.org/releases/active",
        "file:///dev/null",
        "file+file:///dev/null",
        "gitlab:sample/original/0123456789abcdef0123456789abcdef01234567?dir=flakes/library",
        "nixpkgs",
        "nixpkgs/some-branch",
        "flake:nixpkgs/some-branch/0123456789abcdef0123456789abcdef01234567",
        "gitlab:sample/original/nixos-26.05",
        "gitlab:sample/original?ref=nixos-26.05",
        "gitlab:sample/original/deadbeef",
        "gitlab:sample/original?ref=deadbeef",
        "gitlab:sample/original?rev=0123456789abcdef0123456789abcdef01234567",
        "gitlab:sample/original?dir=flakes/library",
        "gitlab:sample/original?host=gitlab.example.org",
        "gitlab:sample/original/main?host=gitlab.example.org",
        "gitlab:sample/original/0123456789abcdef0123456789abcdef01234567?host=gitlab.example.org",
        "gitlab:sample/original?host=gitlab.example.org&dir=flakes/library",
        "gitlab:sample/original?dir=flakes/library&host=gitlab.example.org",
        "gitlab:sample/original?ref=main&host=gitlab.example.org",
        "gitlab:sample/original/main?host=gitlab.example.org&dir=flakes/library",
        "gitlab:sample/original/deadbeef?host=gitlab.example.org",
        "gitlab:sample/original?ref=deadbeef&host=gitlab.example.org",
        "gitlab:sample/original?host=gitlab.example.org&ref=deadbeef",
        "gitlab:sample/original/deadbeef?host=gitlab.example.org&dir=flakes/library",
    ] {
        let child = consumer.replace("github:sample/original", url);
        assert_eq!(check(&helpers, &child).unwrap().args, ["ok"], "{url}");
    }
    // A relative input that the parent replaces is never read, so its path
    // need not exist.
    for dep in [
        r#"url = "path:./sub";"#,
        r#"url = "path:sub";"#,
        r#"url = "path:.."; "#,
        r#"url = "path:../../../../out";"#,
        r#"url = "path:.//sub";"#,
        r#"url = "./sub";"#,
        r#"url = "../sub";"#,
        "url = ./sub;",
        r#"type = "path"; path = "./sub";"#,
        r#"type = "path"; path = "sub"; flake = false;"#,
        r#"url = "./sub"; inputs.nixpkgs.follows = "nixpkgs";"#,
    ] {
        let child = consumer.replace(
            r#"inputs.dep.url = "github:sample/original";"#,
            &format!("inputs.dep = {{ {dep} }};"),
        );
        assert_eq!(check(&helpers, &child).unwrap().args, ["ok"], "{dep}");
        // Without the replacement it needs a lock node of its own.
        let parent = helpers.replace("inputs.consumer.inputs.dep.follows = \"copy\";", "");
        assert!(matches!(check(&parent, &child), Err(Error::Inputs(_))));
    }
    for dep in [
        r#"url = "path:/srv/sub";"#,
        r#"url = "/srv/sub";"#,
        r#"url = "path:";"#,
        r#"url = "path:./sub?dir=lib";"#,
        // Unlike a string, a path literal may never leave the source tree.
        "url = ../../sub;",
        r#"type = "path"; path = ./sub;"#,
        r#"type = "path"; path = "/srv/sub";"#,
        r#"type = "path"; path = "./sub"; extra = "x";"#,
        r#"type = "path"; url = "./sub";"#,
        r#"type = "path";"#,
        r#"path = "./sub";"#,
        r#"url = "./sub"; flake = 0;"#,
    ] {
        let child = consumer.replace(
            r#"inputs.dep.url = "github:sample/original";"#,
            &format!("inputs.dep = {{ {dep} }};"),
        );
        let result = check(&helpers, &child);
        assert!(result.is_err(), "{dep}");
    }
    // Nix 2.36.0 never resolves a follows path that the parent replaces, even
    // when it names nothing. karamel declares one that eurydice replaces.
    for path in [
        "other/nixpkgs",
        "missing",
        "a/b-c.d_e",
        "dep",
        "",
        "/",
        "a//b",
        "nixpkgs/",
        "/nixpkgs",
    ] {
        // Without the parent's replacement the path must match the lock.
        assert!(
            matches!(plan(&own, &kept, &follows(path)), Err(Error::Inputs(_))),
            "{path}"
        );
        for extra in [
            "",
            "inputs.dep.flake = false;",
            r#"inputs.dep.inputs.nixpkgs.follows = "nixpkgs";"#,
        ] {
            let child = consumer
                .replace(
                    "dep.url = \"github:sample/original\"",
                    &format!("dep.follows = \"{path}\""),
                )
                .replace("outputs =", &format!("{extra} outputs ="));
            assert_eq!(
                check(&helpers, &child).unwrap(),
                check(&helpers, consumer).unwrap(),
                "{child}"
            );
        }
    }
    for declaration in [
        r#"dep.follows = "../nixpkgs""#,
        r#"dep.follows = "a..b/c""#,
        r#"dep.follows = "a//..""#,
        r#"dep.follows = "a//./b""#,
        r#"dep.follows = (throw "computed")"#,
        r#"dep = { follows = "nixpkgs"; url = "github:sample/original"; }"#,
        r#"dep = { follows = "nixpkgs"; extra = "x"; }"#,
        r#"dep = { follows = "nixpkgs"; flake = 0; }"#,
        r#"dep = { follows = "nixpkgs"; inputs.lib.url = "github:sample/lib"; }"#,
    ] {
        let child = consumer.replace("dep.url = \"github:sample/original\"", declaration);
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{child}"
        );
    }
    for query in [
        "ref=0123456789abcdef0123456789abcdef01234567&ref=main",
        "ref=0123456789abcdef0123456789abcdef01234567&dir=../library",
        "ref=0123456789abcdef0123456789abcdef01234567&dir=flakes/library&dir=flakes/library",
        "dir=flakes/library&ref=0123456789abcdef0123456789abcdef01234567&dir=flakes/library",
        "rev=0123456789abcdef0123456789abcdef01234567&ref=main",
        "ref=012345&dir=flakes/library",
        "ref=ABCDEF0&dir=flakes/library",
        "ref=0123456&dir=../library",
        "ref=0123456&ref=0123456&dir=flakes/library",
        "rev=0123456&dir=flakes/library",
    ] {
        let child = consumer.replace("sample/original", &format!("sample/original?{query}"));
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{query}"
        );
    }
    // An abbreviated GitLab commit has at least eight lower-case digits.
    for tail in [
        "/deadbee?host=gitlab.example.org",
        "/DEADBEEF?host=gitlab.example.org",
        "/deadbeef?host=gitlab.example.org&ref=main",
        "/deadbeef?host=gitlab.example.org/x",
        "?ref=deadbee&host=gitlab.example.org",
        "?rev=deadbeef&host=gitlab.example.org",
    ] {
        let child = consumer.replace(
            "github:sample/original",
            &format!("gitlab:sample/original{tail}"),
        );
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{tail}"
        );
    }
    let implicit = r#"{ outputs = { self, dep }: { inherit (dep) value; }; }"#;
    assert_eq!(check(&helpers, implicit).unwrap().args, ["ok"]);
    let default = implicit.replace("self, dep", "self, dep ? null");
    assert_eq!(check(&helpers, &default).unwrap().args, ["ok"]);
    let flagged = helpers.replace(
        "dep.follows",
        "dep.flake = false; inputs.consumer.inputs.dep.follows",
    );
    assert_eq!(check(&flagged, consumer).unwrap().args, ["ok"]);
    assert!(check(&flagged.replace("= false", "= 0"), consumer).is_err());
    for child in [
        implicit.replace("self, dep", "self, ..."),
        implicit.replace("{ self, dep }", "args"),
    ] {
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{child}"
        );
    }
    for parent in [
        helpers.replace("dep.follows = \"copy\"", "dep.follows = \"shared\""),
        helpers.replace("dep.follows", "extra.follows"),
        helpers.replace("dep.follows", "dep.url"),
        helpers.replace("dep.follows", "shared.follows"),
        helpers.replace("inputs.consumer.inputs.dep.follows = \"copy\";", ""),
    ] {
        assert!(matches!(check(&parent, consumer), Err(Error::Inputs(_))));
        assert!(matches!(check(&parent, implicit), Err(Error::Inputs(_))));
        assert!(matches!(check(&parent, &default), Err(Error::Inputs(_))));
    }
    // Nix 2.36.0 never locks the replaced input, so it ignores the child's
    // own overrides of that input's dependencies. Real flakes such as
    // devenv and xdg-desktop-portal-hyprland declare them.
    let nested = [
        r#"inputs.dep.inputs.nixpkgs.follows = "nixpkgs";"#,
        r#"inputs.dep.inputs = { nixpkgs.follows = ""; lib.follows = "a/b-c.d_e"; };"#,
        r#"inputs.dep = { inputs.nixpkgs.follows = "nixpkgs"; flake = false; };"#,
        // As TrevRPC overrides an input of gomod2nix's flake-utils.
        r#"inputs.dep.inputs = { nixpkgs.follows = "nixpkgs"; utils.inputs.systems.follows = "systems"; };"#,
        r#"inputs.dep.inputs.a.inputs.b.inputs.c.follows = "gone/too";"#,
        r#"inputs.dep.inputs = { nixpkgs.follows = "/"; lib.follows = "//lib"; };"#,
        r#"inputs.dep.inputs = { nixpkgs.follows = "nixpkgs/"; lib.follows = "a//b"; };"#,
        r#"inputs.dep.inputs = { nixpkgs.follows = "self"; lib.follows = "a/self/b"; };"#,
        r#"inputs.dep.inputs.self.follows = "nixpkgs";"#,
    ];
    for overrides in nested {
        let child = consumer.replace("outputs =", &format!("{overrides} outputs ="));
        assert_eq!(
            check(&helpers, &child).unwrap(),
            check(&helpers, consumer).unwrap(),
            "{child}"
        );
        // Without the parent's replacement the child's overrides need lock edges.
        let parent = helpers.replace("inputs.consumer.inputs.dep.follows = \"copy\";", "");
        assert!(matches!(check(&parent, &child), Err(Error::Inputs(_))));
    }
    for overrides in [
        r#"inputs.dep.inputs = { };"#,
        r#"inputs.dep.inputs.nixpkgs.url = "github:sample/nixpkgs";"#,
        r#"inputs.dep.inputs.nixpkgs = { follows = "nixpkgs"; flake = false; };"#,
        r#"inputs.dep.inputs.nixpkgs.inputs = { };"#,
        r#"inputs.dep.inputs.nixpkgs.inputs.lib = { };"#,
        r#"inputs.dep.inputs.nixpkgs.inputs.lib.url = "github:sample/lib";"#,
        r#"inputs.dep.inputs.nixpkgs.inputs.lib.follows = "../lib";"#,
        r#"inputs.dep.inputs.nixpkgs.inputs."1x".follows = "lib";"#,
        r#"inputs.dep.inputs.nixpkgs.inputs.lib.follows = (throw "computed");"#,
        r#"inputs.dep.inputs.nixpkgs = { flake = 0; inputs.lib.follows = "lib"; };"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "../nixpkgs";"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "a//..";"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "/1x";"#,
        r#"inputs.dep.inputs."1x".follows = "nixpkgs";"#,
        r#"inputs.dep.inputs."bad..name".follows = "nixpkgs";"#,
        r#"inputs.dep.inputs."trailing.".follows = "nixpkgs";"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "ok.";"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "a..b/c";"#,
        r#"inputs.dep.inputs.nixpkgs.follows = (throw "computed");"#,
        r#"inputs.dep.inputs.nixpkgs.follows = "nixpkgs"; inputs.dep.flake = 0;"#,
    ] {
        let child = consumer.replace("outputs =", &format!("{overrides} outputs ="));
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{child}"
        );
    }
    // Nix has no limit of its own. Here `inputs` may nest up to 16 deep.
    let nested = |depth| {
        let names = "a.inputs.".repeat(depth);
        consumer.replace(
            "outputs =",
            &format!("inputs.dep.inputs.{names}b.follows = \"b\"; outputs ="),
        )
    };
    check(&helpers, &nested(15)).unwrap();
    assert!(matches!(
        check(&helpers, &nested(16)),
        Err(Error::Inputs(_))
    ));
    // Nix 2.36.0 uses the replacement's flake status, even when the
    // child requested a non-flake. The selected flake exports value.
    for flag in ["false", "true"] {
        let child = consumer.replace(
            "outputs =",
            &format!("inputs.dep.flake = {flag}; outputs ="),
        );
        assert_eq!(
            check(&helpers, &child).unwrap(),
            check(&helpers, consumer).unwrap()
        );
    }
    // The attribute form of each source, and no source at all, as in Nix 2.36.0.
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let github = r#"type = "github"; owner = "sample"; repo = "original";"#;
    let registry = r#"type = "indirect"; id = "nixpkgs";"#;
    let git = r#"type = "git"; url = "https://example.org/original.git";"#;
    let file = r#"type = "file"; url = "https://example.org/data.json";"#;
    let with = |attributes: &str| {
        consumer.replace(
            r#"inputs.dep.url = "github:sample/original";"#,
            &format!("inputs.dep = {{ {attributes} }};"),
        )
    };
    for attributes in [
        String::new(),
        "flake = false;".into(),
        r#"inputs.nixpkgs.follows = "nixpkgs";"#.into(),
        github.into(),
        format!(r#"{github} flake = false; inputs.nixpkgs.follows = "nixpkgs";"#),
        format!(r#"{github} ref = "refs/pull/1/head"; dir = "flakes/library";"#),
        format!(r#"{github} rev = "{rev}"; narHash = "{hash}";"#),
        format!(r#"{github} host = "git.example.org"; ref = "release/v1";"#),
        r#"type = "gitlab"; owner = "group%2Fsub"; repo = "original"; ref = "main";"#.into(),
        format!(r#"type = "sourcehut"; owner = "~sample"; repo = "original"; rev = "{rev}";"#),
        registry.into(),
        format!(r#"{registry} ref = "nixos-26.05"; rev = "{rev}"; dir = "lib";"#),
        git.into(),
        format!(r#"{git} ref = "main"; rev = "{rev}"; dir = "lib"; narHash = "{hash}";"#),
        format!(r#"{git} submodules = true; shallow = false; allRefs = true;"#),
        file.into(),
        format!(r#"{file} narHash = "{hash}"; flake = false;"#),
        r#"type = "file"; url = "file:///dev/null"; flake = false;"#.into(),
        r#"type = "tarball"; url = "https://example.org/releases/active"; dir = "lib";"#.into(),
    ] {
        let child = with(&attributes);
        assert_eq!(check(&helpers, &child).unwrap().args, ["ok"], "{child}");
    }
    for attributes in [
        format!(r#"{github} ref = "main"; rev = "{rev}";"#),
        format!(r#"{github} ref = "a..b";"#),
        format!(r#"{github} ref = "-x";"#),
        format!(r#"{github} rev = "0123456789ab";"#),
        format!(r#"{github} host = "bad host";"#),
        format!(r#"{github} submodules = true;"#),
        format!(r#"{github} url = "github:sample/original";"#),
        format!(r#"{github} follows = "shared";"#),
        format!(r#"{github} flake = 0;"#),
        format!(r#"{github} inputs.nixpkgs.follows = "../nixpkgs";"#),
        r#"type = "github"; owner = "sample";"#.into(),
        r#"type = "github"; owner = "sample"; repo = 1;"#.into(),
        r#"type = "github"; owner = "sample"; repo = (throw "computed");"#.into(),
        r#"owner = "sample"; repo = "original";"#.into(),
        r#"type = "indirect";"#.into(),
        r#"type = "indirect"; id = "1x";"#.into(),
        format!(r#"{registry} owner = "sample";"#),
        r#"type = "git";"#.into(),
        format!(r#"{git} submodules = "1";"#),
        format!(r#"{git} ref = "a b";"#),
        format!(r#"{git} owner = "sample";"#),
        format!(r#"{file} ref = "main";"#),
        // Nix accepts these. A child naming a host path or an unknown type
        // stays refused.
        r#"type = "path"; path = "/outside";"#.into(),
        r#"type = "file"; url = "file:///outside";"#.into(),
        r#"type = "other"; url = "https://example.org/original";"#.into(),
    ] {
        let child = with(&attributes);
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{child}"
        );
    }
    // The same query forms as for a direct input, and one pin at most.
    for suffix in [
        "?ref=".into(),
        "?rev=".into(),
        "?rev=main".into(),
        "?ref=HEAD".into(),
        "?ref=deadbee".into(),
        "?ref=DEADBEEF".into(),
        "?ref=a..b".into(),
        "?ref=main/extra".into(),
        "?tag=main".into(),
        "?ref=main&ref=main".into(),
        "?dir=../x&ref=main".into(),
        "?dir=x&dir=x&ref=main".into(),
        "/main?dir=x&ref=main".into(),
        "/main?ref=main".into(),
        "/main?ref=other".into(),
        format!("?rev={}", &rev[..12]),
        format!("?ref={rev}"),
        format!("?ref=main&rev={rev}"),
        format!("/main?rev={rev}"),
        format!("/{rev}?rev={rev}"),
        format!("/{rev}?ref=main"),
        "?host=".into(),
        "?host=bad host".into(),
        "?host=user@example.org".into(),
        "?host=example.org/path".into(),
        "?host=example.org&host=example.org".into(),
        "?host=example.org&dir=".into(),
        "?host=example.org&dir=../x".into(),
        "?host=example.org&token=x".into(),
        "?host=example.org&".into(),
        "?host=example.org&ref=HEAD".into(),
        "?host=example.org&rev=main".into(),
        "/main?host=example.org&ref=main".into(),
        "/main/extra?host=example.org".into(),
        format!("?host=example.org&ref=main&rev={rev}"),
        format!("/{rev}?host=example.org&ref=main"),
    ] {
        let url = format!("gitlab:sample/original{suffix}");
        let child = consumer.replace("github:sample/original", &url);
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{url}"
        );
    }
    for child in [
        consumer.replace(
            "github:sample/original",
            "git+https://user@example.org/sample/original",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://example.org/sample/original?ref=refs/../main",
        ),
        consumer.replace(
            "github:sample/original",
            "git+file:///work/original?submodules=1",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://github.com/sample/original?ref=main&ref=dev",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://github.com/sample/original?lfs=1",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://github.com/sample/original?dir=../sub",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://github.com/sample/original?dir=sub&dir=sub",
        ),
        consumer.replace("github:sample/original", "path:/outside"),
        consumer.replace("github:sample/original", "nixpkgs/a..b"),
        consumer.replace("github:sample/original", "nixpkgs//some-branch"),
        consumer.replace("github:sample/original", "flake:nixpkgs?dir=lib"),
        consumer.replace(
            "github:sample/original",
            "github://example.org/sample/original",
        ),
        consumer.replace(
            "github:sample/original",
            "github://github.com:443/sample/original",
        ),
        consumer.replace(
            "github:sample/original",
            "gitlab://github.com/sample/original",
        ),
        consumer.replace("github:sample/original", "github://sample/original"),
        consumer.replace("github:sample/original", "github://sample/original/main"),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?dir=../library",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?dir=lib&host=other",
        ),
        consumer.replace("github:sample/original", "github:sample/original/abcdef"),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?rev=0123456789abcdef",
        ),
        consumer.replace("github:sample/original", "github:sample/"),
        consumer.replace("github:sample/original", "github:/sample//"),
        consumer.replace("github:sample/original", "github:sample/original/../"),
        consumer.replace("github:sample/original", "github:sample/original/?dir=../"),
        consumer.replace(
            "github:sample/original",
            "github:sample/original/?dir=lib/..",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?rev=0123456789abcdef0123456789abcdef01234567&dir=../sub",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?rev=0123456789ABCDEF0123456789abcdef01234567",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original/pull/0/head",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original/pull/1/merge?dir=..",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?ref=pull/1/head&dir=sub&dir=sub",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?dir=sub&ref=main&rev=0123456789abcdef0123456789abcdef01234567",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original/main?dir=sub&ref=main",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original/branch?ref=pull/1/head",
        ),
        consumer.replace(
            "github:sample/original",
            "gitlab:sample/original/pull/1/head",
        ),
        consumer.replace(
            "github:sample/original",
            "gitlab:sample/original/nixos-26.05/extra",
        ),
        consumer.replace("dep.url", "dep.follows"),
        consumer.replace("outputs =", "inputs.dep.flake = 0; outputs ="),
        consumer.replace("outputs =", "inputs.dep.flake = !true; outputs ="),
        consumer.replace(
            "outputs =",
            "inputs.dep.flake = true; inputs.dep.extra = false; outputs =",
        ),
        consumer.replace("\"github:sample/original\"", "(throw \"computed\")"),
    ] {
        assert!(matches!(check(&helpers, &child), Err(Error::Inputs(_))));
    }
}

#[test]
fn follows_to_the_root_reuses_the_lazy_flake_value() {
    let mut library = node("library");
    library["inputs"] = json!({"back":[]});
    let lock = json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"lib":"library"}}, "library":library
    }})
    .to_string();
    let graph = resolve(&lock).unwrap();
    let library = FlakeInput {
        source: graph.nodes["library"].source.as_ref().unwrap(),
        files: root(
            r#"{
          inputs.back.url = "github:sample/original";
          outputs = { self, back }: { value = back.marker; };
        }"#,
        ),
    };
    let app = root(&format!(
        r#"{{
          inputs.lib.url = "github:sample/library";
          inputs.lib.inputs.back.follows = "";
          outputs = inputs: {{ marker = "root marker"; {} }};
        }}"#,
        recipe("inputs.lib.value")
    ));
    let result = plan_locked_package_graph(
        &app,
        &lock,
        &[("library".into(), library)].into(),
        SYSTEM,
        "default",
    )
    .unwrap();
    assert_eq!(result.args, ["root marker"]);
}

#[test]
fn follows_to_a_source_only_target_never_evaluates_its_flake() {
    let mut data = node("data");
    data["flake"] = json!(false);
    let mut child = node("child");
    child["inputs"] = json!({"dep":["data"]});
    let lock = json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"child":"child","data":"data"}}, "child":child,"data":data
    }})
    .to_string();
    let graph = resolve(&lock).unwrap();
    let app = root(&format!(
        r#"{{
        inputs.child.url = "github:sample/child";
        inputs.child.inputs.dep.follows = "data";
        inputs.data = {{ url = "github:sample/data"; flake = false; }};
        outputs = inputs: {{ {} }};
    }}"#,
        recipe("inputs.child.value")
    ));
    for flag in ["false", "true"] {
        let child = FlakeInput {
            source: graph.nodes["child"].source.as_ref().unwrap(),
            files: root(&format!(
                r#"{{
                inputs.dep = {{ url = "github:sample/original"; flake = {flag}; }};
                outputs = {{ self, dep }}: {{ value = import dep; }};
            }}"#
            )),
        };
        let mut files = root("not a valid flake {{");
        files.insert("default.nix".into(), r#""source""#.into());
        let data = FlakeInput {
            source: graph.nodes["data"].source.as_ref().unwrap(),
            files,
        };
        let inputs = [("child".into(), child), ("data".into(), data)].into();
        let result = plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default").unwrap();
        assert_eq!(result.args, ["source"]);
    }
}

#[test]
fn direct_url_override_of_child_input_checks_parent_url_and_marks_child_overridden() {
    let mut child = node("child");
    child["inputs"] = json!({"dep": "replacement"});
    let replacement = node("replacement");
    let lock = json!({
        "version": 7,
        "root": "app",
        "nodes": {
            "app": {"inputs": {"child": "child"}},
            "child": child,
            "replacement": replacement,
        }
    })
    .to_string();
    let graph = resolve(&lock).unwrap();
    let app = format!(
        r#"{{
          inputs.child.url = "github:sample/child";
          inputs.child.inputs.dep.url = "github:sample/replacement";
          outputs = inputs: {{ {} }};
        }}"#,
        recipe("inputs.child.value")
    );
    let child_flake = r#"{
        inputs.dep.url = "https://github.com/sample/original/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";
        outputs = { self, dep }: { inherit (dep) value; };
    }"#;
    let replacement_flake = r#"{ outputs = { self }: { value = "replaced"; }; }"#;
    let run = |parent: &str, child_src: &str| {
        let inputs = [
            (
                "child".into(),
                FlakeInput {
                    source: graph.nodes["child"].source.as_ref().unwrap(),
                    files: root(child_src),
                },
            ),
            (
                "replacement".into(),
                FlakeInput {
                    source: graph.nodes["replacement"].source.as_ref().unwrap(),
                    files: root(replacement_flake),
                },
            ),
        ]
        .into();
        plan_locked_package_graph(&root(parent), &lock, &inputs, SYSTEM, "default")
    };

    assert_eq!(run(&app, child_flake).unwrap().args, ["replaced"]);

    for bad_parent in [
        app.replace("github:sample/replacement", "github:sample/other"),
        app.replace(
            r#"inputs.child.inputs.dep.url = "github:sample/replacement";"#,
            "",
        ),
        app.replace(r#""github:sample/replacement""#, r#"(throw "computed")"#),
    ] {
        assert!(
            matches!(run(&bad_parent, child_flake), Err(Error::Inputs(_))),
            "{bad_parent}"
        );
    }

    // The replaced declaration can also be a relative path, in any spelling
    // Nix accepts. The path need not exist.
    let declared = |dep: &str| {
        format!(
            "{{ inputs.dep = {{ {dep} }}; outputs = {{ self, dep }}: {{ inherit (dep) value; }}; }}"
        )
    };
    for dep in [
        "url = ./sub;",
        "url = ./.;",
        "url = ./sub; flake = true;",
        "url = ./sub; shallow = true;",
        "url = ./sub; submodules = false;",
        "url = ./sub; flake = true; shallow = false; submodules = true;",
        r#"url = "path:./sub";"#,
        r#"url = "path:./sub"; shallow = true; submodules = true;"#,
        r#"url = "./sub";"#,
        r#"type = "path"; path = "./sub";"#,
    ] {
        assert_eq!(
            run(&app, &declared(dep)).unwrap().args,
            ["replaced"],
            "{dep}"
        );
    }
    for dep in [
        r#"type = "path"; path = ./sub;"#,
        "url = ./sub; extra = true;",
        "url = ./sub; shallow = 1;",
        r#"url = ./sub; submodules = "true";"#,
        "url = ../sub; shallow = true;",
        r#"url = ./sub; dir = "lib";"#,
        r#"url = ./. + "/sub";"#,
        "url = [ ./sub ];",
        "url = 1;",
    ] {
        assert!(
            matches!(run(&app, &declared(dep)), Err(Error::Inputs(_))),
            "{dep}"
        );
    }

    let bad_child = child_flake.replace(
        r#""https://github.com/sample/original/archive/0123456789abcdef0123456789abcdef01234567.tar.gz""#,
        r#"(throw "computed")"#,
    );
    assert!(matches!(run(&app, &bad_child), Err(Error::Inputs(_))));
}

#[test]
fn live_nested_follows_override_marks_grandchild_input_overridden() {
    let mut a = node("a");
    a["inputs"] = json!({"b": "b"});
    let mut b = node("b");
    b["inputs"] = json!({"c": ["x"]});
    let x = node("x");
    let lock = json!({
        "version": 7,
        "root": "app",
        "nodes": {
            "app": {"inputs": {"a": "a", "x": "x"}},
            "a": a,
            "b": b,
            "x": x,
        }
    })
    .to_string();
    let graph = resolve(&lock).unwrap();
    let app = format!(
        r#"{{
          inputs.x.url = "github:sample/x";
          inputs.a.url = "github:sample/a";
          inputs.a.inputs.b.inputs.c.follows = "x";
          outputs = inputs: {{ {} }};
        }}"#,
        recipe("inputs.a.value")
    );
    let a_flake = r#"{
        inputs.b.url = "github:sample/b";
        outputs = { self, b }: { inherit (b) value; };
    }"#;
    let b_flake = r#"{
        inputs.c.url = "github:sample/original";
        outputs = { self, c }: { inherit (c) value; };
    }"#;
    let x_flake = r#"{ outputs = { self }: { value = "from-x"; }; }"#;
    let run = |parent: &str| {
        let inputs = [
            (
                "a".into(),
                FlakeInput {
                    source: graph.nodes["a"].source.as_ref().unwrap(),
                    files: root(a_flake),
                },
            ),
            (
                "b".into(),
                FlakeInput {
                    source: graph.nodes["b"].source.as_ref().unwrap(),
                    files: root(b_flake),
                },
            ),
            (
                "x".into(),
                FlakeInput {
                    source: graph.nodes["x"].source.as_ref().unwrap(),
                    files: root(x_flake),
                },
            ),
        ]
        .into();
        plan_locked_package_graph(&root(parent), &lock, &inputs, SYSTEM, "default")
    };

    assert_eq!(run(&app).unwrap().args, ["from-x"]);

    for bad_parent in [
        app.replace(r#"follows = "x""#, r#"follows = "a""#),
        app.replace(r#"inputs.a.inputs.b.inputs.c.follows = "x";"#, ""),
        app.replace(r#"follows = "x""#, r#"follows = (throw "computed")"#),
    ] {
        assert!(
            matches!(run(&bad_parent), Err(Error::Inputs(_))),
            "{bad_parent}"
        );
    }

    // An intermediate flake's own override of `b.inputs.c` is superseded by
    // the root's override, so it must still be accepted when literal and
    // rejected when non-literal.
    let run_with_mid = |mid_flake: &str| {
        let inputs = [
            (
                "a".into(),
                FlakeInput {
                    source: graph.nodes["a"].source.as_ref().unwrap(),
                    files: root(mid_flake),
                },
            ),
            (
                "b".into(),
                FlakeInput {
                    source: graph.nodes["b"].source.as_ref().unwrap(),
                    files: root(b_flake),
                },
            ),
            (
                "x".into(),
                FlakeInput {
                    source: graph.nodes["x"].source.as_ref().unwrap(),
                    files: root(x_flake),
                },
            ),
        ]
        .into();
        plan_locked_package_graph(&root(&app), &lock, &inputs, SYSTEM, "default")
    };
    let superseded_follows = r#"{
        inputs.b.url = "github:sample/b";
        inputs.b.inputs.c.follows = "other";
        outputs = { self, b }: { inherit (b) value; };
    }"#;
    let superseded_url = r#"{
        inputs.b.url = "github:sample/b";
        inputs.b.inputs.c.url = "github:sample/other";
        outputs = { self, b }: { inherit (b) value; };
    }"#;
    assert_eq!(run_with_mid(superseded_follows).unwrap().args, ["from-x"]);
    assert_eq!(run_with_mid(superseded_url).unwrap().args, ["from-x"]);

    let bad_superseded = superseded_follows.replace(r#""other""#, r#"(throw "computed")"#);
    assert!(matches!(
        run_with_mid(&bad_superseded),
        Err(Error::Inputs(_))
    ));
}
