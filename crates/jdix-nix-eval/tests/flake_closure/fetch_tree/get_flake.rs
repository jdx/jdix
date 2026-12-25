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
        format!("github:example/plain//{REV}//"),
        format!("github:/example//plain/{REV}"),
        format!("github:///example/plain/{REV}"),
        format!("github://github.com/example/plain/{REV}"),
        format!("github:example/plain/?rev={REV}"),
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

// `flake` is a tarball. Nix takes these fields from a `Link` header when the
// server sends one, so whether the flake has `rev`, `shortRev` and `revCount`
// is unknown.
fn evaluate_tarball(expr: &str) -> Result<FlakeClosure, Error> {
    let hash = plain().hash;
    let forge = Forge::new([(URL, plain())]);
    let expr = format!(
        r#"let flake = get "{URL}?narHash={hash}"; info = flake.sourceInfo;
            bare = removeAttrs flake [ "rev" "shortRev" "revCount" ];
            only = name: removeAttrs info (builtins.filter (n: n != name) [
                "outPath" "narHash" "lastModified" "lastModifiedDate" "rev" "shortRev" "revCount" ]);
            show = value: if value then "true" else "false";
            names = set: toString (builtins.attrNames set); in {expr}"#
    );
    evaluate(Some(&forge), &expr)
}

#[test]
fn metadata_that_a_tarball_server_may_set_is_refused() {
    let commit = "rev or revCount of a builtins.getFlake tarball";
    let time = "lastModified of a builtins.getFlake tarball";
    for (expr, expected) in [
        // Find a field by its name.
        ("flake.rev", commit),
        (r#"flake.rev or "dirty""#, commit),
        (r#"info.shortRev or "dirty""#, commit),
        ("show (flake ? rev)", commit),
        ("show (flake ? rev.x)", commit),
        (r#"show (builtins.hasAttr "revCount" flake)"#, commit),
        (r#"builtins.getAttr "rev" flake"#, commit),
        ("with { rev = 1; }; with flake; toString rev", commit),
        ("let inherit (flake) rev; in rev", commit),
        (r#"show (builtins.catAttrs "rev" [ flake ] == [ ])"#, commit),
        // Nix finds the flake's own `rev` when the server names no commit.
        (
            r#"show (builtins.unsafeGetAttrPos "rev" flake == null)"#,
            commit,
        ),
        // Call a function with a pattern.
        (r#"({ rev, ... }: "x") flake"#, commit),
        (r#"({ shortRev, ... }: "x") flake"#, commit),
        (r#"({ revCount, ... }: "x") flake"#, commit),
        (r#"({ rev, ... }@args: "x") info"#, commit),
        (r#"({ rev ? 1, ... }: "x") flake"#, commit),
        (
            r#"({ outPath, ... }@args: show (args ? rev)) flake"#,
            commit,
        ),
        (
            r#"({ outPath, narHash, lastModified, lastModifiedDate }: "x") info"#,
            commit,
        ),
        (
            r#"({ outPath, narHash, lastModified, lastModifiedDate, rev ? 1, shortRev ? 1, revCount ? 1 }: "x") info"#,
            commit,
        ),
        // Need all the names or their number.
        ("names flake", commit),
        ("names info", commit),
        ("show (builtins.attrValues flake == [ ])", commit),
        ("show (info == info)", commit),
        ("show (only \"rev\" == { })", commit),
        ("show ({ } == only \"shortRev\")", commit),
        ("show ([ (only \"revCount\") ] != [ { } ])", commit),
        ("show (info == removeAttrs info [ \"rev\" ])", commit),
        ("show (info != bare.sourceInfo)", commit),
        ("show (builtins.elem info [ (info // { x = 1; }) ])", commit),
        // Force every field.
        (r#"builtins.deepSeq (info // times) "x""#, commit),
        (
            "builtins.toJSON (removeAttrs (info // times) [ \"outPath\" ])",
            commit,
        ),
        ("builtins.toXML (info // times)", commit),
        (
            r#"(derivation (info // times // { name = "x"; system = "x"; builder = "x"; })).drvPath"#,
            commit,
        ),
        // Make another set, which is as uncertain.
        ("names (builtins.mapAttrs (n: v: n) flake)", commit),
        ("(builtins.mapAttrs (n: v: n) flake).rev", commit),
        ("show (builtins.mapAttrs (n: v: n) flake ? rev)", commit),
        ("names (builtins.zipAttrsWith (n: v: n) [ flake ])", commit),
        (
            "toString (builtins.zipAttrsWith (n: builtins.length) [ flake { rev = 1; } ]).rev",
            commit,
        ),
        ("names (builtins.intersectAttrs flake { rev = 1; })", commit),
        ("names (builtins.intersectAttrs { rev = 1; } flake)", commit),
        (
            "show (builtins.intersectAttrs { rev = 1; } flake == { })",
            commit,
        ),
        (
            "show (builtins.intersectAttrs (bare // { rev = 1; }) flake ? rev)",
            commit,
        ),
        (
            "toString (builtins.intersectAttrs flake { rev = 1; }).rev",
            commit,
        ),
        (r#"show (removeAttrs flake [ "rev" ] ? shortRev)"#, commit),
        (r#"names (removeAttrs flake [ "rev" "shortRev" ])"#, commit),
        ("show ((flake // { x = 1; }) ? rev)", commit),
        ("names (flake // { rev = 1; })", commit),
        ("names ({ x = 1; } // info)", commit),
        (
            r#"show ((derivation (info // { name = "x"; system = "x"; builder = "x"; })) ? rev)"#,
            commit,
        ),
        // These fields always exist.
        ("toString flake.lastModified", time),
        ("info.lastModifiedDate", time),
    ] {
        let expr =
            format!(r#"let times = {{ lastModified = 1; lastModifiedDate = "1"; }}; in {expr}"#);
        assert_eq!(
            root(evaluate_tarball(&expr).unwrap_err()),
            Error::Unsupported(expected),
            "{expr}"
        );
    }
}

#[test]
fn results_that_do_not_depend_on_tarball_metadata_are_allowed() {
    let bare = "_type inputs lastModified lastModifiedDate me name narHash outPath outputs seen sourceInfo text";
    for (expr, expected) in [
        ("show (flake ? narHash)", "true"),
        ("show (flake ? lastModified)", "true"),
        ("show (flake ? other)", "false"),
        (r#"flake.other or "none""#, "none"),
        ("with flake; _type", "flake"),
        ("({ _type, other ? _type, ... }: other) flake", "flake"),
        ("(flake // { x = \"x\"; }).x", "x"),
        ("(flake // { x = \"x\"; })._type", "flake"),
        ("({ x = \"x\"; } // flake).x", "x"),
        // A value that replaces the field or removes it is certain.
        ("(flake // { rev = \"mine\"; }).rev", "mine"),
        ("({ rev, ... }: rev) (flake // { rev = \"mine\"; })", "mine"),
        (r#"show (removeAttrs flake [ "rev" ] ? rev)"#, "false"),
        ("names bare", bare),
        (
            "names (flake // { rev = 1; shortRev = 1; revCount = 1; })",
            "_type inputs lastModified lastModifiedDate me name narHash outPath outputs rev revCount seen shortRev sourceInfo text",
        ),
        ("(builtins.mapAttrs (n: v: n) flake).text", "text"),
        ("names (builtins.mapAttrs (n: v: n) bare)", bare),
        (
            "toString (builtins.zipAttrsWith (n: builtins.length) [ flake { _type = 1; } ])._type",
            "2",
        ),
        (
            "names (builtins.intersectAttrs { _type = 1; } flake)",
            "_type",
        ),
        (
            "names (builtins.intersectAttrs flake { _type = 1; })",
            "_type",
        ),
        (
            "(builtins.intersectAttrs { rev = 1; _type = 1; } flake)._type",
            "flake",
        ),
        (
            r#"toString (builtins.length (builtins.catAttrs "_type" [ flake ]))"#,
            "1",
        ),
        // The sizes differ whether or not the unknown fields exist.
        ("show (flake == { })", "false"),
        ("show ({ a = 1; } != flake)", "true"),
        ("show (builtins.elem flake [ { } 1 ])", "false"),
        (
            r#"show (builtins.unsafeGetAttrPos "rev" bare == null)"#,
            "true",
        ),
        (
            "toString (builtins.length (builtins.genericClosure { startSet = [ (flake // { key = 1; }) ]; operator = x: [ ]; }))",
            "1",
        ),
        (
            "(builtins.listToAttrs [ { name = \"rev\"; value = flake; } ]).rev._type",
            "flake",
        ),
        ("show (builtins.isAttrs flake)", "true"),
        (
            "show (builtins.toJSON flake == builtins.toJSON flake.outPath)",
            "true",
        ),
    ] {
        let found = evaluate_tarball(expr).unwrap_or_else(|err| panic!("{expr}: {err}"));
        assert_eq!(value(&found), expected, "{expr}");
    }
}

#[test]
fn unlocked_and_unsupported_references_never_fetch() {
    let forge = Forge::new([("plain", plain())]);
    let hash = plain().hash;
    for reference in [
        "github:example/plain".to_owned(),
        "github:example/plain/main".into(),
        "github:example/plain/feature/main".into(),
        format!("github:example/plain/{REV}/x"),
        "gitlab:/example//plain".into(),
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
    for user in ["SECRET/x@", "user:SECRET/x@", "SECRET@"] {
        for host in ["github://", "gitlab://", "sourcehut://"] {
            let expr = format!(r#"get "{host}{user}github.com/o/r""#);
            let err = root(evaluate(Some(&forge), &expr).unwrap_err());
            assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
        }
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
        format!("gitlab:/example//plain/{REV}"),
        format!("git+https://github.com/example/plain?rev={REV}"),
        format!("path:/tmp/plain?narHash={hash}"),
        format!("path:./plain?narHash={hash}"),
        format!("path:///nix/store/00000000000000000000000000000000-source?narHash={hash}"),
        format!("/nix/store/00000000000000000000000000000000-source?narHash={hash}"),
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
                "builtins.getFlake expects a pinned github:OWNER/REPO/REV, or an HTTPS tarball or path:/nix/store/ source with ?narHash="
            ),
            "{reference}"
        );
    }
    // Nix ignores the host.
    for host in [
        "example.com",
        "example",
        "user@github.com",
        "github.com:443",
    ] {
        let expr = format!(r#"(get "github://{host}/example/plain/{REV}").name"#);
        assert_eq!(
            root(evaluate(Some(&forge), &expr).unwrap_err()),
            Error::Unsupported(
                "builtins.getFlake of github://HOST/OWNER/REPO/REV with a host other than github.com"
            ),
            "{host}"
        );
    }
    // The same URL rules as for fetchTarball.
    for url in [
        "https://user:pw@example.com/plain.tar.gz",
        "https://example.com/plain tar.gz",
        "https://example.com/plain\u{1}.tar.gz",
        "https://example.com/plaín.tar.gz",
    ] {
        let expr = format!(r#"(get "{url}?narHash={hash}").name"#);
        assert_eq!(
            root(evaluate(Some(&forge), &expr).unwrap_err()),
            Error::Unsupported("builtins.fetchTarball expects an HTTPS URL"),
            "{url}"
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
        (
            r#""https://example.com/plain.tar.gz?narHash=sha256:0000000000000000000000000000000000000000000000000000000000000000""#,
            Error::Unsupported("getFlake narHash"),
        ),
        (
            r#""https://example.com/plain.tar.gz?narHash=sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==""#,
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

// Nix 2.36.0 neither applies nor mentions these settings, but refuses a value
// that is not a literal string, integer, Boolean or list of strings.
#[test]
fn the_settings_of_a_loaded_flake_are_ignored() {
    let run = |config: &str| {
        let flake = format!(r#"{{ {config} outputs = {{ self }}: {{ name = "app"; }}; }}"#);
        let forge = Forge::new([("app", archive(&[("flake.nix", &flake)]))]);
        let expr = format!(r#"(get "github:example/app/{REV}").name"#);
        evaluate(Some(&forge), &expr)
            .map(|found| value(&found))
            .map_err(root)
    };
    for config in [
        r#"nixConfig.unknown = "a";"#,
        r#"nixConfig = { unknown = [ "a" "b" ]; other = 1; sandbox = false; };"#,
        r#"nixConfig.extra-trusted-substituters = "https://cache.example.com";"#,
        "nixConfig.allow-import-from-derivation = true;",
    ] {
        assert_eq!(run(config).as_deref(), Ok("app"), "{config}");
    }
    for config in [
        "nixConfig.unknown = null;",
        "nixConfig.unknown = { a = 1; };",
        "nixConfig.unknown = [ 1 ];",
        r#"nixConfig.unknown = "a" + "b";"#,
        r#"nixConfig = "a";"#,
        "unknown = 1;",
    ] {
        assert!(matches!(run(config), Err(Error::Inputs(_))), "{config}");
    }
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

    // Nor can it name a local repository or directory.
    let mut git = pinned("leaf", &leaf);
    git["original"] = json!({ "type": "git", "url": "file:///work/leaf" });
    git["locked"] = json!({ "type": "git", "url": "file:///work/leaf", "rev": REV,
        "narHash": git["locked"]["narHash"], "lastModified": 1, "revCount": 1 });
    let mut path = pinned("leaf", &leaf);
    path["original"] = json!({ "type": "path", "path": "/work/leaf" });
    path["locked"] = json!({ "type": "path", "path": "/work/leaf",
        "narHash": path["locked"]["narHash"], "lastModified": 1 });
    for (url, node) in [("git+file:///work/leaf", git), ("path:/work/leaf", path)] {
        let declared = declared.replace("github:example/leaf", url);
        assert_eq!(
            run(&[("flake.nix", &declared)]),
            Error::Unsupported("builtins.getFlake of a flake with inputs but no flake.lock")
        );
        let text = lock(json!({ "leaf": node }), json!({ "leaf": "leaf" }));
        let err = run(&[("flake.nix", &declared), ("flake.lock", &text)]);
        assert!(
            matches!(err, Error::Unsupported(_) | Error::Inputs(_)),
            "{url}: {err}"
        );
    }

    // Nix would update a lock that lacks a declared input.
    let text = lock(json!({}), json!({}));
    let err = run(&[("flake.nix", declared), ("flake.lock", &text)]);
    // The error names the flake whose lock it is about.
    let name = format!("github:example/app/{REV}");
    assert!(matches!(err, Error::Inputs(error)
        if matches!(&*error, locked_inputs::Error::AtNode { node, error }
            if *node == name && matches!(**error, locked_inputs::Error::AtNode { .. }))));
}

/// The root flake, whose `sub` flake loads the flake beside it from the same
/// tree, called through one locked input or as the root itself.
const OUTER: &str = r#"{ outputs = { self }: {
    name = "outer";
    text = builtins.readFile ./data.txt;
    src = self;
    known = builtins.attrNames self.sourceInfo;
}; }"#;

fn nested(sub: &str) -> Archive {
    archive(&[
        ("flake.nix", OUTER),
        ("data.txt", "data"),
        ("dir/flake.nix", "{ outputs = _: { name = \"dir\"; }; }"),
        ("sub/flake.nix", sub),
    ])
}

/// Evaluate `value` with the held tree `tree`, the `path:` reference to it
/// without parameters `at` and its hash `hash`, all without context.
fn evaluate_held(forge: Option<&Forge>, value: &str) -> Result<FlakeClosure, Error> {
    let tree = nested("{ outputs = _: { }; }");
    let mut pin = pinned("tree", &tree);
    pin["locked"]["lastModified"] = json!(5);
    let text = lock(json!({ "tree": pin }), json!({ "tree": "tree" }));
    let flake = format!(
        r#"{{ inputs.tree.url = "github:example/tree"; outputs = {{ self, tree }}: let
            plain = builtins.unsafeDiscardStringContext;
            get = text: builtins.getFlake (plain text);
            at = "path:${{tree.sourceInfo}}"; hash = tree.narHash;
        in {{ packages.x86_64-linux.default = derivation {{
            name = "x"; builder = "/ignore"; system = "x86_64-linux";
            value = {value};
        }}; }}; }}"#
    );
    let root = archive(&[("flake.nix", &flake), ("flake.lock", &text)]);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let tree = LargeSource::verify(&tree.nar, &tree.hash).unwrap();
    let options = SourceOptions {
        fetcher: forge.map(|f| f as &dyn LockedFetcher),
        ..Default::default()
    };
    let package = Installable::Package("default");
    let inputs = BTreeMap::from([("tree".to_owned(), &tree)]);
    resolve_installable_at_with_sources(&text, &root, "", &inputs, SYSTEM, package, options)
        .map(|found| found.closure)
}

#[test]
fn a_held_store_path_is_called_like_a_locked_flake() {
    let expr = |result: &str| {
        format!(
            r#"let flake = get "${{at}}?narHash=${{hash}}"; in
            assert builtins.attrNames flake == [
                "_type" "inputs" "known" "name" "outPath" "outputs" "sourceInfo" "src" "text"
            ];
            assert flake.known == [ "outPath" ] && flake.inputs == {{ }};
            assert flake.outPath == tree.outPath && flake.sourceInfo.outPath == tree.outPath;
            assert flake.name + flake.text == "outerdata";
            "${{{result}}}""#
        )
    };
    let found = evaluate_held(None, &expr("flake")).unwrap();
    assert_eq!(found.sources, [value(&found)].into());
    // The tree keeps the input's store path and context.
    let tree = evaluate_held(None, &expr("tree")).unwrap();
    assert_eq!(found.drv_path, tree.drv_path);

    let escaped = r#"builtins.replaceStrings [ "+" "/" "=" ] [ "%2B" "%2F" "%3D" ] hash"#;
    for (reference, expected) in [
        (format!(r#""${{at}}?narHash=${{{escaped}}}""#), "outer"),
        (r#""${at}?dir=&narHash=${hash}#""#.into(), "outer"),
        (r#""${at}?dir=dir&narHash=${hash}""#.into(), "dir"),
    ] {
        let found = evaluate_held(None, &format!("(get ({reference})).name")).unwrap();
        assert_eq!(value(&found), expected, "{reference}");
    }
    let expr = r#"let flake = get "${at}?dir=dir&narHash=${hash}"; in
        assert flake.outPath == "${tree}/dir"; flake.sourceInfo.outPath"#;
    let found = evaluate_held(None, expr).unwrap();
    assert_eq!(found.sources, [value(&found)].into());
}

#[test]
fn a_flake_in_a_subdirectory_can_load_the_root_of_its_own_tree() {
    let sub = r#"{ outputs = { self }: let
        flake = builtins.getFlake (builtins.unsafeDiscardStringContext
            "path:${self.sourceInfo}?narHash=${self.narHash}");
    in {
        inherit (flake) name;
        packages.x86_64-linux.default = derivation {
            name = flake.name + flake.text; builder = "/ignore"; system = "x86_64-linux";
            inherit (flake) src;
        };
    }; }"#;
    // The root flake's own tree.
    let text = lock(json!({}), json!({}));
    let own = nested(sub);
    let source = LargeSource::verify(&own.nar, &own.hash).unwrap();
    let inputs = BTreeMap::new();
    let package = Installable::Package("default");
    let options = SourceOptions::default();
    let found = resolve_installable_at_with_sources(
        &text, &source, "sub", &inputs, SYSTEM, package, options,
    )
    .unwrap()
    .closure;
    assert_eq!(found.sources, [source.source_path().unwrap()].into());

    // A tree that the evaluation fetched.
    let forge = Forge::new([("tree", nested(sub))]);
    let expr = format!(r#"(get "github:example/tree/{REV}?dir=sub").name"#);
    assert_eq!(value(&evaluate(Some(&forge), &expr).unwrap()), "outer");
    assert_eq!(forge.calls().len(), 1);
}

#[test]
fn a_held_flake_gets_its_locked_inputs_from_the_fetcher() {
    let leaf = || archive(&[("flake.nix", r#"{ outputs = _: { name = "leaf"; }; }"#)]);
    let text = lock(
        json!({ "leaf": pinned("leaf", &leaf()) }),
        json!({ "leaf": "leaf" }),
    );
    let app = |files: &[(&str, &str)]| {
        let flake = r#"{ inputs.leaf.url = "github:example/leaf";
            outputs = { self, leaf }: { name = "app-" + leaf.name; }; }"#;
        archive(&[&[("flake.nix", flake)], files].concat())
    };
    let expr = format!(
        r#"let
            tree = builtins.fetchTree {{
                type = "github"; owner = "example"; repo = "app"; rev = "{REV}";
            }};
        in (get (builtins.unsafeDiscardStringContext
            "path:${{tree}}?narHash=${{tree.narHash}}")).name"#
    );
    let forge = Forge::new([("app", app(&[("flake.lock", &text)])), ("leaf", leaf())]);
    assert_eq!(value(&evaluate(Some(&forge), &expr).unwrap()), "app-leaf");
    assert_eq!(forge.calls().len(), 2);

    let forge = Forge::new([("app", app(&[])), ("leaf", leaf())]);
    assert_eq!(
        root(evaluate(Some(&forge), &expr).unwrap_err()),
        Error::Unsupported("builtins.getFlake of a flake with inputs but no flake.lock")
    );
    assert_eq!(forge.calls().len(), 1);
}

#[test]
fn a_path_that_is_not_a_held_tree_with_its_hash_is_refused() {
    let forge = Forge::new([]);
    let run = |reference: &str| {
        let expr = format!("(get ({reference})).name");
        root(evaluate_held(Some(&forge), &expr).unwrap_err())
    };
    let missing = "path:/nix/store/00000000000000000000000000000000-source";
    for reference in [
        format!(r#""{missing}?narHash=${{hash}}""#),
        r#""${at}/?narHash=${hash}""#.into(),
        r#""${at}/dir?narHash=${hash}""#.into(),
        // Copies that evaluation made, even of the whole tree.
        r#""path:${builtins.path { path = "${tree}/dir"; name = "source"; }}?narHash=${hash}""#
            .into(),
        r#""path:${builtins.path { path = tree.outPath; name = "other"; }}?narHash=${hash}""#
            .into(),
    ] {
        assert_eq!(
            run(&reference),
            Error::Unsupported(
                "builtins.getFlake of a store path that is not the root of a source this evaluation holds"
            ),
            "{reference}"
        );
    }
    assert_eq!(
        run(&format!(r#""${{at}}?narHash={ZERO}""#)),
        Error::Unsupported("builtins.getFlake narHash mismatch")
    );
    for hash in ["", "md5-AAAAAAAAAAAAAAAAAAAAAA==", "sha256:00"] {
        assert_eq!(
            run(&format!(r#""${{at}}?narHash={hash}""#)),
            Error::Unsupported("getFlake narHash")
        );
    }
    assert!(matches!(run("at"), Error::PureEval(message)
        if message.starts_with("cannot call 'getFlake' on unlocked flake reference 'path:/nix/")));
    assert_eq!(
        run(r#""${at}?dir=none&narHash=${hash}""#),
        Error::Fetch(format!(
            "path:{}: 'none/flake.nix' is not a file in the tree",
            LargeSource::verify(
                &nested("{ outputs = _: { }; }").nar,
                &nested("{ outputs = _: { }; }").hash
            )
            .unwrap()
            .source_path()
            .unwrap()
        ))
    );
    for parameter in [
        "narHash=${hash}",
        "lastModified=5",
        "rev=86d69d58eb7b0c5e0e9e6d2b4f3a1c2d3e4f5a6b",
        "revCount=3",
        "submodules=1",
        "foo=1",
        "dir=../up",
        "dir=./dir",
    ] {
        assert!(
            matches!(run(&format!(r#""${{at}}?narHash=${{hash}}&{parameter}""#)),
                Error::Unsupported(message) if message.starts_with("builtins.getFlake expects")),
            "{parameter}"
        );
    }
    assert!(forge.calls().is_empty());
}
