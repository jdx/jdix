//! Fetches the expression locks itself, served by an in-memory fetcher.
//! Attribute sets, contexts and store paths follow Nix 2.36.0 fetching
//! the same kind of request from GitHub.
use super::super::{BTreeMap, LargeSource, SYSTEM};
use super::{
    Archive, Error, FlakeClosure, HASH, REQUEST, REV, SOURCE, archive, grammar, json, lock, node,
};
use mise_pkg_nix_eval::verified::{
    FetchedArchive, Installable, LockedFetch, LockedFetcher, SourceOptions,
    resolve_installable_at_with_sources,
};
use std::sync::Mutex;

const URL: &str = "https://example.com/grammars.tar.gz";
const MODIFIED: u64 = 1_700_000_000;

struct Fetcher {
    nar: Vec<u8>,
    // The hash the fetcher claims, normally that of `nar`.
    hash: String,
    calls: Mutex<Vec<LockedFetch>>,
    fail: bool,
}

impl Fetcher {
    fn new() -> Self {
        let files = grammar();
        Self {
            nar: files.nar,
            hash: files.hash,
            calls: Mutex::default(),
            fail: false,
        }
    }

    fn calls(&self) -> Vec<LockedFetch> {
        self.calls.lock().unwrap().clone()
    }
}

impl LockedFetcher for Fetcher {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        self.calls.lock().unwrap().push(request.clone());
        if self.fail {
            return Err("offline".into());
        }
        Ok(FetchedArchive {
            nar: &self.nar,
            nar_hash: &self.hash,
            last_modified: MODIFIED,
        })
    }
}

fn evaluate(fetcher: Option<&Fetcher>, value: &str) -> Result<FlakeClosure, Error> {
    let flake = r#"{
        outputs = {self}: {
            packages.x86_64-linux.default = let
                src = VALUE;
                version = (builtins.fromJSON (builtins.readFile "${src}/./tree-sitter.json")).metadata.version;
            in derivation {
                name = "grammar-${version}+${src.shortRev}";
                builder = "/ignore"; system = "x86_64-linux";
                inherit src;
                sha = src.narHash;
                commit = src.rev;
                modified = src.lastModifiedDate;
            };
        };
    }"#
    .replace("VALUE", value);
    resolve(fetcher, &flake, &lock(json!({}), json!({})), &[])
}

fn resolve(
    fetcher: Option<&Fetcher>,
    flake: &str,
    lock: &str,
    inputs: &[(&str, &Archive)],
) -> Result<FlakeClosure, Error> {
    let root = archive(&[("flake.nix", flake), ("flake.lock", lock)]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let inputs: Vec<_> = inputs
        .iter()
        .map(|(label, a)| {
            (
                label.to_string(),
                LargeSource::verify(&a.nar, &a.hash).unwrap(),
            )
        })
        .collect();
    let inputs: BTreeMap<_, _> = inputs.iter().map(|(l, s)| (l.clone(), s)).collect();
    Ok(resolve_installable_at_with_sources(
        lock,
        &verified,
        "",
        &inputs,
        SYSTEM,
        Installable::Package("default"),
        SourceOptions {
            fetcher: fetcher.map(|f| f as &dyn LockedFetcher),
            ..Default::default()
        },
    )?
    .closure)
}

fn github(hash: Option<&str>) -> LockedFetch {
    let request = LockedFetch::GitHub {
        owner: "example".into(),
        repo: "grammars".into(),
        rev: REV.into(),
        nar_hash: hash.map(Into::into),
    };
    assert_eq!(
        request.url(),
        format!("https://github.com/example/grammars/archive/{REV}.tar.gz")
    );
    request
}

#[test]
fn github_commits_fetch_with_nix_source_info_and_identity() {
    // The same commit through the root lock has this identity, which
    // Nix 2.36.0 matches. A fetch reports the archive's own lastModified.
    let info = format!(
        r#"{{ lastModified = 1700000000; lastModifiedDate = "20231114221320";
            narHash = "{HASH}"; outPath = "{SOURCE}"; rev = "{REV}"; shortRev = "86d69d5"; }}"#
    );
    for (request, hash) in [
        (REQUEST.to_owned(), None),
        (format!(r#"{REQUEST} narHash = "{HASH}";"#), Some(HASH)),
        // flake-compat passes the locked attributes. Nix ignores this one.
        (
            format!(r#"{REQUEST} narHash = "{HASH}"; lastModified = 5;"#),
            Some(HASH),
        ),
    ] {
        let fetcher = Fetcher::new();
        let expr = format!(
            r#"let src = builtins.fetchTree {{ {request} }}; in
            assert src == {info};
            assert builtins.getContext src.outPath == {{ "{SOURCE}".path = true; }};
            src"#
        );
        let found = evaluate(Some(&fetcher), &expr).unwrap();
        assert_eq!(found.sources, [SOURCE.to_owned()].into());
        assert_eq!(
            found.drv_path,
            "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
        );
        assert_eq!(
            found.outputs()["out"],
            "/nix/store/phpc5v00rpybxdzagxgfxajzy9g449dz-grammar-4.2.0+86d69d5"
        );
        assert_eq!(fetcher.calls(), [github(hash)]);
    }
}

#[test]
fn tarballs_fetch_by_any_sha256_encoding_into_one_tree() {
    // Nix 2.36.0: fetchTarball gives the `source` path with a path context.
    // fetchTree of a tarball keeps a lastModified the request names.
    let fetcher = Fetcher::new();
    let expr = format!(
        r#"let
            sha256 = [
                "69a5762a9af2f0e457783d568902b742deaeb71a3e35f73fb34e042d8f8f05ad"
                "1b85iy7js12fnczzfd9y3avsxpj2nw18jmixg1by9w7jk8m7d9b9"
                "aaV2Kpry8ORXeD1WiQK3Qt6utxo+Nfc/s04ELY+PBa0="
                "{HASH}"
            ];
            paths = map (sha256: builtins.fetchTarball {{ url = "{URL}"; inherit sha256; }}) sha256;
            tree = builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{HASH}"; }};
            named = builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{HASH}"; lastModified = 7; }};
            src = builtins.head paths;
        in
        assert builtins.all (p: p == "{SOURCE}") paths;
        assert builtins.getContext src == {{ "{SOURCE}".path = true; }};
        assert tree == {{ lastModified = 1700000000; lastModifiedDate = "20231114221320";
            narHash = "{HASH}"; outPath = "{SOURCE}"; }};
        assert named.lastModified == 7 && named.lastModifiedDate == "19700101000007";
        tree // {{ shortRev = "x"; rev = "x"; }}"#
    );
    let found = evaluate(Some(&fetcher), &expr).unwrap();
    assert_eq!(found.sources, [SOURCE.to_owned()].into());
    assert_eq!(
        fetcher.calls(),
        [LockedFetch::Tarball {
            url: URL.into(),
            nar_hash: HASH.into()
        }]
    );
}

#[test]
fn unlocked_requests_fail_with_nix_pure_mode_errors_before_fetching() {
    let fetcher = Fetcher::new();
    for (value, message) in [
        (
            format!(r#"builtins.fetchTarball "{URL}""#),
            "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument".to_owned(),
        ),
        (
            format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = ""; }}"#),
            "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument".into(),
        ),
        (
            format!(r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; }}"#),
            format!("in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{URL}'"),
        ),
        (
            r#"builtins.fetchTree { type = "github"; owner = "a"; repo = "b"; }"#.into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input 'github:a/b'".into(),
        ),
        (
            r#"builtins.fetchTree { type = "github"; owner = "a"; repo = "b"; ref = "main"; }"#
                .into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input 'github:a/b/main'"
                .into(),
        ),
    ] {
        let err = evaluate(Some(&fetcher), &value).unwrap_err();
        assert!(
            matches!(err.root(), Error::PureEval(m) if *m == message),
            "{value}: {err}"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn hashes_are_checked_and_failures_are_final() {
    let other = archive(&[("tree-sitter.json", "{}")]);
    let wrong = format!(
        r#"builtins.fetchTree {{ {REQUEST} narHash = "{}"; }}"#,
        other.hash
    );
    let tarball = format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; }}"#);
    // The fetcher reports a different tree than the request pinned.
    let fetcher = Fetcher::new();
    let err = evaluate(Some(&fetcher), &wrong).unwrap_err();
    assert!(matches!(err.root(), Error::Fetch(m) if m.contains("NAR hash mismatch")));
    // The fetcher claims the pinned hash for other bytes.
    let lying = Fetcher {
        nar: other.nar.clone(),
        ..Fetcher::new()
    };
    let err = evaluate(Some(&lying), &tarball).unwrap_err();
    assert!(matches!(err.root(), Error::Fetch(m) if m.contains("verifying")));
    // A transport failure stops evaluation, even under tryEval.
    let failing = Fetcher {
        fail: true,
        ..Fetcher::new()
    };
    for value in [
        tarball.clone(),
        format!("let r = builtins.tryEval ({tarball}); in if r.success then r.value else null"),
    ] {
        let err = evaluate(Some(&failing), &value).unwrap_err();
        assert_eq!(
            err.root(),
            &Error::Fetch(format!("{URL}: offline")),
            "{value}"
        );
    }
}

#[test]
fn fetches_are_lazy_and_need_a_fetcher_and_an_https_url() {
    let fetcher = Fetcher::new();
    let unused = format!(
        r#"let unused = builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; }};
        in builtins.fetchTree {{ {REQUEST} }}"#
    );
    evaluate(Some(&fetcher), &unused).unwrap();
    assert_eq!(fetcher.calls(), [github(None)]);
    let err = evaluate(None, &format!("builtins.fetchTree {{ {REQUEST} }}")).unwrap_err();
    assert!(
        err.to_string()
            .contains("without a matching verified GitHub input")
    );
    let tarball = format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; }}"#);
    assert!(
        evaluate(None, &tarball)
            .unwrap_err()
            .to_string()
            .contains("without a fetcher")
    );
    for value in [
        tarball.replace("https://", "http://"),
        tarball.replace("https://", "https://user@"),
        tarball.replace(".gz", ".gz#x"),
        format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; name = "x"; }}"#),
        format!(r#"builtins.fetchTree {{ {REQUEST} ref = "main"; }}"#),
        format!(
            r#"builtins.fetchTree {{ {} }}"#,
            REQUEST.replace("grammars", "..")
        ),
        format!(
            r#"builtins.fetchTree {{ {} }}"#,
            REQUEST.replace(REV, &REV[..7])
        ),
    ] {
        let err = evaluate(Some(&fetcher), &value).unwrap_err();
        assert!(
            matches!(err.root(), Error::Unsupported(_)),
            "{value}: {err}"
        );
    }
    assert_eq!(fetcher.calls(), [github(None)]);
}

#[test]
fn shallow_git_commits_fetch_like_an_explicit_grant() {
    // Same identity and source info as `shallow::shallow_git_matches_nix_source_info_context_and_identity`.
    let url = "https://gitlab.com/example/grammars";
    let request =
        format!(r#"type = "git"; url = "{url}"; rev = "{REV}"; ref = "HEAD"; shallow = true;"#);
    for (request, hash) in [
        (request.clone(), None),
        (format!(r#"{request} narHash = "{HASH}";"#), Some(HASH)),
    ] {
        let fetcher = Fetcher::new();
        let expr = format!(
            r#"let src = builtins.fetchTree {{ {request} }}; in
            assert src == {{
                lastModified = 1700000000; lastModifiedDate = "20231114221320";
                narHash = "{HASH}"; outPath = "{SOURCE}"; rev = "{REV}";
                shortRev = "86d69d5"; submodules = false;
            }};
            src"#
        );
        let found = evaluate(Some(&fetcher), &expr).unwrap();
        assert_eq!(
            found.drv_path,
            "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
        );
        assert_eq!(
            fetcher.calls(),
            [LockedFetch::Git {
                url: url.into(),
                rev: REV.into(),
                nar_hash: hash.map(Into::into),
            }]
        );
    }
    // Other hosts and options stay unsupported, without a request.
    let fetcher = Fetcher::new();
    for request in [
        format!(
            r#"type = "git"; url = "https://example.com/a/b"; rev = "{REV}"; ref = "HEAD"; shallow = true;"#
        ),
        format!(
            r#"type = "git"; url = "https://gitlab.com/a/b"; rev = "{REV}"; ref = "main"; shallow = true;"#
        ),
    ] {
        let err = evaluate(
            Some(&fetcher),
            &format!("builtins.fetchTree {{ {request} }}"),
        )
        .unwrap_err();
        assert!(
            matches!(err.root(), Error::Unsupported(_)),
            "{request}: {err}"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn lock_trees_win_and_only_a_missing_one_is_fetched() {
    // Nix 2.36.0 accepts a narHash in any SHA-256 encoding.
    let files = grammar();
    let fetcher = Fetcher::new();
    let flake = r#"{
        inputs.a = { url = "github:example/grammars"; flake = false; };
        inputs.b = { url = "github:example/grammars"; flake = false; };
        outputs = { self, ... }: {
            packages.x86_64-linux.default = derivation {
                name = "two"; builder = "/ignore"; system = "x86_64-linux";
                src = builtins.fetchTree { REQUEST
                    narHash = "69a5762a9af2f0e457783d568902b742deaeb71a3e35f73fb34e042d8f8f05ad"; };
            };
        };
    }"#
    .replace("REQUEST", REQUEST);
    let run = |second: &Archive| {
        let lock = lock(
            json!({"a":node(&files),"b":node(second)}),
            json!({"a":"a","b":"b"}),
        );
        resolve(
            Some(&fetcher),
            &flake,
            &lock,
            &[("a", &files), ("b", second)],
        )
    };
    assert_eq!(run(&files).unwrap().sources, [SOURCE.to_owned()].into());
    // Two lock pins disagree: an error, never a download.
    let other = archive(&[("tree-sitter.json", "{}")]);
    let err = run(&other).unwrap_err();
    assert!(
        err.to_string().contains("ambiguous builtins.fetchTree"),
        "{err}"
    );
    assert!(fetcher.calls().is_empty());
}

#[test]
fn a_lock_pin_that_cannot_serve_its_tree_still_fixes_the_fetched_hash() {
    // Without lastModified the lock cannot supply sourceInfo, so the commit
    // is fetched, but only with the lock's NAR hash.
    let files = grammar();
    let fetcher = Fetcher::new();
    let flake = r#"{
        inputs.a = { url = "github:example/grammars"; flake = false; };
        outputs = { self, ... }: {
            packages.x86_64-linux.default = derivation {
                name = "one"; builder = "/ignore"; system = "x86_64-linux";
                src = builtins.fetchTree { REQUEST };
            };
        };
    }"#
    .replace("REQUEST", REQUEST);
    let mut pin = node(&files);
    pin["locked"]
        .as_object_mut()
        .unwrap()
        .remove("lastModified");
    let lock = lock(json!({ "a": pin }), json!({ "a": "a" }));
    let found = resolve(Some(&fetcher), &flake, &lock, &[("a", &files)]).unwrap();
    assert_eq!(found.sources, [SOURCE.to_owned()].into());
    assert_eq!(fetcher.calls(), [github(Some(HASH))]);
}
