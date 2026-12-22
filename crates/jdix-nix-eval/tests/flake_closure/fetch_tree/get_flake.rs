//! `builtins.getFlake` of commits served by an in-memory fetcher. Accepted
//! references, attribute names and strictness follow Nix 2.36.0.
use super::super::{BTreeMap, LargeSource, SYSTEM, Value};
use super::{Archive, Error, FlakeClosure, REV, archive, closure, github, json, lock};
use jdix_nix_eval::locked_inputs;
use jdix_nix_eval::verified::{
    FetchedArchive, Installable, LockedFetch, LockedFetcher, SourceOptions,
    resolve_installable_at_with_sources,
};
use std::sync::Mutex;

const TARBALL: &str =
    "https://releases.nixos.org/nixos/unstable/nixos-26.11pre1.86d69d58eb7b/nixexprs.tar.xz";
const ZERO: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const PLAIN: &str = r#"{
    nixConfig.extra-substituters = [ "https://cache.example.com" ];
    outputs = { self }: {
        rev = "own";
        name = "plain";
        text = builtins.readFile ./data.txt;
        me = self.outPath;
        seen = self.inputs;
    };
}"#;

/// Serves archives by URL and records every request.
struct Forge {
    archives: BTreeMap<String, Archive>,
    calls: Mutex<Vec<String>>,
}

impl Forge {
    fn new(repos: impl IntoIterator<Item = (&'static str, Archive)>) -> Self {
        let archives = repos
            .into_iter()
            .map(|(repo, files)| {
                let url = if repo.starts_with("https:") {
                    repo.to_owned()
                } else {
                    format!("https://github.com/example/{repo}/archive/{REV}.tar.gz")
                };
                (url, files)
            })
            .collect();
        Self {
            archives,
            calls: Mutex::default(),
        }
    }

    /// The requests since the last call.
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl LockedFetcher for Forge {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        let url = request.url().to_string();
        self.calls.lock().unwrap().push(url.clone());
        let found = self.archives.get(&url).ok_or("not found")?;
        Ok(FetchedArchive {
            nar: &found.nar,
            nar_hash: &found.hash,
            last_modified: 1_700_000_000,
        })
    }
}

fn plain() -> Archive {
    archive(&[("flake.nix", PLAIN), ("data.txt", "data")])
}

/// Evaluate `value` in the root flake as a derivation's environment.
fn evaluate(forge: Option<&Forge>, value: &str) -> Result<FlakeClosure, Error> {
    let flake = format!(
        r#"{{ outputs = {{ self }}: let
            get = builtins.getFlake;
            plain = "github:example/plain/{REV}";
        in {{ packages.x86_64-linux.default = derivation {{
            name = "x"; builder = "/ignore"; system = "x86_64-linux";
            value = {value};
        }}; }}; }}"#
    );
    let text = lock(json!({}), json!({}));
    let root = archive(&[("flake.nix", &flake), ("flake.lock", &text)]);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let options = SourceOptions {
        fetcher: forge.map(|f| f as &dyn LockedFetcher),
        ..Default::default()
    };
    let package = Installable::Package("default");
    let inputs = BTreeMap::new();
    resolve_installable_at_with_sources(&text, &root, "", &inputs, SYSTEM, package, options)
        .map(|found| found.closure)
}

fn value(found: &FlakeClosure) -> String {
    let env = &found.derivations[&found.drv_path].json["env"]["value"];
    env.as_str().unwrap().to_owned()
}

fn root(err: Error) -> Error {
    err.root().clone()
}

#[test]
fn a_pinned_commit_is_called_like_a_locked_flake() {
    let forge = Forge::new([("plain", plain())]);
    let expr = |result: &str| {
        format!(
            r#"let
            flake = get plain;
            tree = builtins.fetchTree {{
                type = "github"; owner = "example"; repo = "plain"; rev = "{REV}";
            }};
        in
        assert builtins.isFunction get;
        assert builtins.attrNames flake == [
            "_type" "inputs" "lastModified" "lastModifiedDate" "me" "name" "narHash" "outPath"
            "outputs" "rev" "seen" "shortRev" "sourceInfo" "text"
        ];
        assert flake.sourceInfo == tree;
        assert flake._type == "flake" && flake.inputs == {{}} && flake.seen == {{}};
        assert flake.rev == "{REV}" && flake.outputs.rev == "own";
        assert flake.text == "data" && flake.me == tree.outPath;
        assert flake == get plain;
        "${{{result}}}""#
        )
    };
    let found = evaluate(Some(&forge), &expr("flake")).unwrap();
    assert_eq!(found.sources, [value(&found)].into());
    assert_eq!(forge.calls().len(), 1);
    // The tree has fetchTree's identity and context.
    let tree = evaluate(Some(&forge), &expr("tree")).unwrap();
    assert_eq!(found.drv_path, tree.drv_path);
}

#[test]
fn references_can_name_the_commit_hash_and_directory_in_other_ways() {
    let hash = plain().hash;
    let escaped = hash.replace('+', "%2B").replace('=', "%3D");
    let forge = Forge::new([("plain", plain())]);
    for reference in [
        format!("github:example/plain?rev={REV}"),
        format!("github:example/plain/{}", REV.to_uppercase()),
        format!("github:example/plain/{REV}/"),
        format!("github:example/plain/{REV}#"),
        format!("github:example/plain/{REV}?dir="),
        format!("github:example/plain/{REV}?host=github.com"),
        format!("github:example/plain/{REV}?narHash={escaped}"),
    ] {
        let expr = format!(r#"(get "{reference}").name + (get "{reference}").rev"#);
        let found = evaluate(Some(&forge), &expr).unwrap();
        assert_eq!(value(&found), format!("plain{REV}"), "{reference}");
        assert_eq!(forge.calls().len(), 1);
    }

    let sub = archive(&[
        (
            "sub/flake.nix",
            r#"{ outputs = { self }: { up = builtins.readFile ../data.txt; }; }"#,
        ),
        ("data.txt", "above"),
    ]);
    let forge = Forge::new([("sub", sub)]);
    let expr = format!(
        r#"let flake = get "github:example/sub/{REV}?dir=sub"; in
        assert flake.outPath == "${{flake.sourceInfo.outPath}}/sub";
        flake.up"#
    );
    assert_eq!(value(&evaluate(Some(&forge), &expr).unwrap()), "above");
    let expr = format!(r#"(get "github:example/sub/{REV}").up"#);
    assert_eq!(
        root(evaluate(Some(&forge), &expr).unwrap_err()),
        Error::Fetch(format!(
            "github:example/sub/{REV}: 'flake.nix' is not a file in the tree"
        ))
    );
}

const URL: &str = "https://example.com/archive/plain.tar.gz";

#[test]
fn a_tarball_pinned_by_its_hash_is_called_like_a_locked_flake() {
    let files = archive(&[
        ("flake.nix", PLAIN),
        ("data.txt", "data"),
        (
            "sub/flake.nix",
            "{ outputs = { self }: { up = builtins.readFile ../data.txt; }; }",
        ),
    ]);
    let hash = files.hash.clone();
    let escaped = hash
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let forge = Forge::new([(URL, files)]);
    for pin in [&hash, &escaped] {
        let expr = format!(
            r#"let
                flake = get "{URL}?narHash={pin}";
                sub = get "{URL}?dir=sub&narHash={pin}";
                tree = builtins.fetchTree {{
                    type = "tarball"; url = "{URL}"; narHash = "{hash}";
                }};
            in
            assert flake._type == "flake" && flake.narHash == "{hash}";
            assert flake.outPath == tree.outPath && flake.sourceInfo.outPath == tree.outPath;
            assert flake.inputs == {{}} && flake.outputs.rev == "own";
            assert flake ? lastModified && !(flake ? other);
            assert sub.up == "data" && sub.outPath == "${{tree}}/sub";
            flake.name + flake.text"#
        );
        let found = evaluate(Some(&forge), &expr).unwrap();
        assert_eq!(value(&found), "plaindata");
        // The parameters are not sent, and both flakes share one download.
        assert_eq!(forge.calls(), [URL]);
    }

    let expr = format!(r#"(get "{URL}?narHash={ZERO}").name"#);
    let err = root(evaluate(Some(&forge), &expr).unwrap_err());
    assert!(matches!(err, Error::Fetch(message) if message.contains("NAR hash mismatch")));
    let expr = format!(r#"(get "{URL}?dir=none&narHash={hash}").name"#);
    assert_eq!(
        root(evaluate(Some(&forge), &expr).unwrap_err()),
        Error::Fetch(format!("{URL}: 'none/flake.nix' is not a file in the tree"))
    );
}

// Nix takes these fields from a `Link` header when the server sends one.
#[test]
fn metadata_that_a_tarball_server_may_set_is_refused() {
    let hash = plain().hash;
    let forge = Forge::new([(URL, plain())]);
    let commit = "rev or revCount of a builtins.getFlake tarball";
    let time = "lastModified of a builtins.getFlake tarball";
    for (expr, expected) in [
        (r#"flake.rev or "dirty""#, commit),
        (r#"flake.sourceInfo.shortRev or "dirty""#, commit),
        (r#"if flake ? rev then "a" else "b""#, commit),
        (
            r#"if builtins.hasAttr "revCount" flake then "a" else "b""#,
            commit,
        ),
        ("toString (builtins.attrNames flake)", commit),
        ("toString (builtins.attrNames flake.sourceInfo)", commit),
        (
            "toString (builtins.length (builtins.attrValues flake))",
            commit,
        ),
        (
            r#"toString (builtins.length (builtins.catAttrs "rev" [ flake ]))"#,
            commit,
        ),
        (
            "toString (builtins.attrNames (builtins.mapAttrs (n: v: n) flake))",
            commit,
        ),
        (
            "toString (builtins.attrNames (builtins.zipAttrsWith (n: v: n) [ flake ]))",
            commit,
        ),
        (
            r#"toString (builtins.attrNames (builtins.intersectAttrs flake { rev = 1; }))"#,
            commit,
        ),
        ("toString flake.lastModified", time),
        ("flake.sourceInfo.lastModifiedDate", time),
    ] {
        let expr = format!(r#"let flake = get "{URL}?narHash={hash}"; in {expr}"#);
        assert_eq!(
            root(evaluate(Some(&forge), &expr).unwrap_err()),
            Error::Unsupported(expected),
            "{expr}"
        );
    }
    // A value that replaces the field or removes it is certain.
    let expr = format!(
        r#"let flake = get "{URL}?narHash={hash}"; in
        assert !(removeAttrs flake [ "rev" ] ? rev);
        (flake // {{ rev = "mine"; }}).rev"#
    );
    assert_eq!(value(&evaluate(Some(&forge), &expr).unwrap()), "mine");
}

#[test]
fn unlocked_and_unsupported_references_never_fetch() {
    let forge = Forge::new([("plain", plain())]);
    let hash = plain().hash;
    for reference in [
        "github:example/plain".to_owned(),
        "github:example/plain/main".into(),
        "github:example/plain/feature/main".into(),
        "github:example/plain?ref=main".into(),
        "github:example/plain/86d69d58eb7b".into(),
        format!("github:example/plain?narHash={hash}"),
        "plain".into(),
        "/tmp/plain".into(),
        "path:/tmp/plain".into(),
        "git+https://github.com/example/plain".into(),
        "https://example.com/plain.tar.gz".into(),
    ] {
        // Like Nix, tryEval does not catch this.
        let expr = format!(r#"toString (builtins.tryEval (get "{reference}")).success"#);
        assert_eq!(
            root(evaluate(Some(&forge), &expr).unwrap_err()),
            Error::PureEval(format!(
                "cannot call 'getFlake' on unlocked flake reference '{reference}'"
            ))
        );
    }
    for reference in [
        format!("github:example/plain/{REV}?ref=main"),
        format!("github:example/plain/main?rev={REV}"),
        format!("github:example/plain/{REV}?rev={REV}"),
        format!("github:example/plain/{REV}?lastModified=5"),
        format!("github:example/plain/{REV}?host=github.example.com"),
        format!("github:example/plain/{REV}?dir=a&dir=b"),
        format!("github:example/plain/{REV}?dir=../up"),
        format!("github:example/plain/{REV}?dir=/up"),
        format!("github:example/plain/{REV}#name"),
        format!("github:../plain/{REV}"),
        format!("github:example/pl%61in/{REV}"),
        format!("gitlab:example/plain/{REV}"),
        format!("git+https://github.com/example/plain?rev={REV}"),
        format!("path:/tmp/plain?narHash={hash}"),
        format!("http://example.com/plain.tar.gz?narHash={hash}"),
        format!("tarball+https://example.com/plain.tar.gz?narHash={hash}"),
        format!("file+https://example.com/plain.tar.gz?narHash={hash}"),
        format!("https://example.com/plain.tar.gz?narHash={hash}&narHash={hash}"),
        format!("https://example.com/plain.tar.gz?narHash={hash}&rev={REV}"),
        format!("https://example.com/plain.tar.gz?narHash={hash}&lastModified=5"),
        format!("https://example.com/plain.tar.gz?narHash={hash}&token=a"),
        format!("https://example.com/plain.tar.gz?narHash={hash}&dir=../up"),
        format!("https://example.com/plain.tar.gz?narHash={hash}#name"),
        format!("https://example.com/plain.tar.gz?rev={REV}"),
    ] {
        let expr = format!(r#"(get "{reference}").name"#);
        assert_eq!(
            root(evaluate(Some(&forge), &expr).unwrap_err()),
            Error::Unsupported(
                "builtins.getFlake expects a pinned github:OWNER/REPO/REV or HTTPS tarball ?narHash= reference"
            ),
            "{reference}"
        );
    }
    for (arg, expected) in [
        ("1", Error::Type("flake reference string")),
        ("{ }", Error::Type("flake reference string")),
        (
            r#""${self}""#,
            Error::Unsupported("builtins.getFlake of a string that refers to a store path"),
        ),
        (
            r#""${plain}?narHash=md5""#,
            Error::Unsupported("getFlake narHash"),
        ),
        (
            // Nix refuses a hash that is not SRI.
            r#""${plain}?narHash=0000000000000000000000000000000000000000000000000000000000000000""#,
            Error::Unsupported("getFlake narHash"),
        ),
        (
            r#""https://example.com/plain.tar.gz?narHash=""#,
            Error::Unsupported("getFlake narHash"),
        ),
    ] {
        let err = evaluate(Some(&forge), &format!("(get ({arg})).name")).unwrap_err();
        assert_eq!(root(err), expected);
    }
    assert!(forge.calls().is_empty());
}

#[test]
fn a_fetched_tree_must_match_the_requested_hash() {
    let forge = Forge::new([("plain", plain())]);
    let expr = format!(r#"(get "${{plain}}?narHash={ZERO}").name"#);
    let err = root(evaluate(Some(&forge), &expr).unwrap_err());
    assert!(matches!(err, Error::Fetch(message) if message.contains("NAR hash mismatch")));
    let err = root(evaluate(None, "(get plain).name").unwrap_err());
    assert!(matches!(err, Error::FetchUnavailable(_)));
}

#[test]
fn the_root_lock_serves_its_own_commit_without_a_fetcher() {
    let files = plain();
    let mut pin = pinned("plain", &files);
    pin["locked"]["lastModified"] = json!(5);
    let root_lock = lock(json!({ "plain": pin }), json!({ "plain": "plain" }));
    let build = |reference: &str| {
        let flake = format!(
            r#"{{
            inputs.plain.url = "github:example/plain";
            outputs = {{ self, plain }}: let flake = builtins.getFlake "{reference}"; in {{
                packages.x86_64-linux.default =
                    assert flake.sourceInfo == plain.sourceInfo && flake.lastModified == 5;
                    derivation {{
                        name = flake.name; builder = "/ignore"; system = "x86_64-linux";
                        src = flake;
                    }};
            }};
        }}"#
        );
        closure(&flake, &root_lock, &[("plain", &files)], "default")
    };
    build(&format!("github:example/plain/{REV}")).unwrap();
    let err = build(&format!("github:example/plain/{REV}?narHash={ZERO}")).unwrap_err();
    assert_eq!(
        root(err),
        Error::Unsupported("builtins.getFlake narHash mismatch")
    );
}

#[test]
fn a_failing_flake_fails_whole_and_can_be_caught() {
    let throws = archive(&[("flake.nix", r#"{ outputs = { self }: throw "boom"; }"#)]);
    let forge = Forge::new([("throws", throws)]);
    let flake = format!(r#"(get "github:example/throws/{REV}")"#);
    let err = root(evaluate(Some(&forge), &format!("{flake}._type")).unwrap_err());
    assert!(err.to_string().contains("boom"), "{err}");
    let caught = format!(r#"if (builtins.tryEval {flake}).success then "yes" else "no""#);
    assert_eq!(value(&evaluate(Some(&forge), &caught).unwrap()), "no");
}

fn pinned(repo: &str, files: &Archive) -> Value {
    let mut node = github(repo, &files.hash);
    node["locked"]["rev"] = json!(REV);
    node
}

#[test]
fn a_flake_lock_pins_the_inputs_by_hash() {
    let leaf = |name: &str| {
        archive(&[(
            "flake.nix",
            &format!(r#"{{ outputs = {{ self }}: {{ name = "{name}"; }}; }}"#),
        )])
    };
    let release = || archive(&[("value.txt", "release")]);
    let nodes = json!({
        "leaf": pinned("leaf", &leaf("leaf")),
        "release": {
            "flake": false,
            "locked": { "type": "tarball", "url": TARBALL, "narHash": release().hash,
                "lastModified": 1 },
            "original": { "type": "tarball", "url": TARBALL }
        }
    });
    let text = lock(nodes, json!({ "leaf": "leaf", "release": "release" }));
    let flake = format!(
        r#"{{
        inputs.leaf.url = "github:example/leaf";
        inputs.release = {{ url = "{TARBALL}"; flake = false; }};
        outputs = {{ self, leaf, release }}: {{
            value = leaf.name + builtins.readFile "${{release}}/value.txt";
        }};
    }}"#
    );
    let app = || archive(&[("flake.nix", &flake), ("flake.lock", &text)]);
    let forge = Forge::new([("app", app()), ("leaf", leaf("leaf")), (TARBALL, release())]);
    let expr = format!(
        r#"let app = get "github:example/app/{REV}"; in
        assert builtins.attrNames app.inputs == [ "leaf" "release" ];
        assert app.inputs.leaf.rev == "{REV}" && app.inputs.leaf._type == "flake";
        app.value"#
    );
    let found = evaluate(Some(&forge), &expr).unwrap();
    assert_eq!(value(&found), "leafrelease");
    assert_eq!(forge.calls().len(), 3);

    // Another tree under the same commit is refused.
    let forge = Forge::new([
        ("app", app()),
        ("leaf", leaf("other")),
        (TARBALL, release()),
    ]);
    let err = root(evaluate(Some(&forge), &expr).unwrap_err());
    assert!(matches!(err, Error::Fetch(message) if message.contains("NAR hash mismatch")));
}

#[test]
fn unpinned_or_unsupported_inputs_are_refused() {
    let leaf = archive(&[("flake.nix", "{ outputs = _: { }; }")]);
    let declared = r#"{ inputs.leaf.url = "github:example/leaf";
        outputs = { self, leaf }: { name = "app"; }; }"#;
    let expr = format!(r#"(get "github:example/app/{REV}").name"#);
    let run = |files: &[(&str, &str)]| {
        let forge = Forge::new([("app", archive(files))]);
        let err = root(evaluate(Some(&forge), &expr).unwrap_err());
        assert_eq!(forge.calls().len(), 1, "no input may be fetched");
        err
    };
    for flake in [
        declared,
        // Only the arguments name it.
        r#"{ outputs = { self, leaf }: { name = "app"; }; }"#,
        r#"{ inputs.leaf.url = "github:example/leaf"; outputs = _: { name = "app"; }; }"#,
    ] {
        assert_eq!(
            run(&[("flake.nix", flake)]),
            Error::Unsupported("builtins.getFlake of a flake with inputs but no flake.lock")
        );
    }

    let mut node = pinned("leaf", &leaf);
    node["locked"]["type"] = json!("gitlab");
    let text = lock(json!({ "leaf": &node }), json!({ "leaf": "leaf" }));
    assert_eq!(
        run(&[("flake.nix", declared), ("flake.lock", &text)]),
        Error::Unsupported(
            "builtins.getFlake of a flake with locked inputs other than GitHub commits and HTTPS files"
        )
    );

    // One unsupported input refuses the lock before its other inputs load.
    let text = lock(
        json!({ "a": pinned("leaf", &leaf), "z": node }),
        json!({ "leaf": "a", "other": "z" }),
    );
    assert_eq!(
        run(&[("flake.nix", declared), ("flake.lock", &text)]),
        Error::Unsupported(
            "builtins.getFlake of a flake with locked inputs other than GitHub commits and HTTPS files"
        )
    );

    // Nix would update a lock that lacks a declared input.
    let text = lock(json!({}), json!({}));
    let err = run(&[("flake.nix", declared), ("flake.lock", &text)]);
    assert!(matches!(err, Error::Inputs(error)
        if matches!(&*error, locked_inputs::Error::AtNode { .. })));
}
