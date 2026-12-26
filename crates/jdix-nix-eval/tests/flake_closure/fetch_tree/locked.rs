//! Fetches the expression locks itself, served by an in-memory fetcher.
//! Attribute sets, contexts and store paths follow Nix 2.36.0 fetching
//! the same kind of request from GitHub.
use super::super::{BTreeMap, LargeSource, SYSTEM, Value};
use super::{
    Archive, Error, FlakeClosure, HASH, REQUEST, REV, SOURCE, archive, grammar, json, lock, node,
};
use jdix_nix_eval::verified::{
    FetchedArchive, Installable, LockedFetch, LockedFetcher, SourceOptions,
    resolve_installable_at_with_sources,
};
use jdix_store::source::TarballLimits;
use std::sync::Mutex;

#[path = "git.rs"]
mod git;

const URL: &str = "https://example.com/grammars.tar.gz";
const FILE_URL: &str = "https://example.com/tree-sitter.json";
const MODIFIED: u64 = 1_700_000_000;
// Nix 2.36.0 fetching `tree-sitter.json` with `type = "file"`.
const FILE_HASH: &str = "sha256-QMeo4s//veIq3I4siKqBWPU617n+nsMXGUwDX6LNG28=";
const FILE_SOURCE: &str = "/nix/store/zy58wyq3dg4hl4i8dpd4hbfgvmzgah8i-source";
const ZERO: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

struct Fetcher {
    nar: Vec<u8>,
    // The hash the fetcher claims, normally that of `nar`.
    hash: String,
    // The single-file NAR served for a file request.
    file: Vec<u8>,
    calls: Mutex<Vec<LockedFetch>>,
    fail: bool,
}

impl Fetcher {
    fn new() -> Self {
        let files = grammar();
        let file = TarballLimits::default()
            .pin_file(br#"{"metadata":{"version":"4.2.0"}}"#, FILE_HASH)
            .unwrap();
        Self {
            nar: files.nar,
            hash: files.hash,
            file: file.resident_nar().unwrap().to_vec(),
            calls: Mutex::default(),
            fail: false,
        }
    }

    fn sorted_calls(&self) -> Vec<LockedFetch> {
        let mut calls = self.calls();
        calls.sort();
        calls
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
        if let LockedFetch::File { .. } | LockedFetch::Url { .. } = request {
            return Ok(FetchedArchive {
                nar: &self.file,
                nar_hash: FILE_HASH,
                last_modified: 0,
            });
        }
        Ok(FetchedArchive {
            nar: &self.nar,
            nar_hash: &self.hash,
            last_modified: MODIFIED,
        })
    }
}

fn evaluate(fetcher: Option<&dyn LockedFetcher>, value: &str) -> Result<FlakeClosure, Error> {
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
    fetcher: Option<&dyn LockedFetcher>,
    flake: &str,
    lock: &str,
    inputs: &[(&str, &Archive)],
) -> Result<FlakeClosure, Error> {
    let root = archive(&[("flake.nix", flake), ("flake.lock", lock)]);
    resolve_root(fetcher, &root, lock, inputs)
}

fn resolve_root(
    fetcher: Option<&dyn LockedFetcher>,
    root: &Archive,
    lock: &str,
    inputs: &[(&str, &Archive)],
) -> Result<FlakeClosure, Error> {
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
fn a_tree_that_an_expression_fetches_keeps_to_400_000_entries() {
    fn pack(nar: &mut Vec<u8>, tokens: &[&str]) {
        for token in tokens {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
    }
    // The root is an entry too.
    let mut nar = Vec::new();
    pack(&mut nar, &["nix-archive-1", "(", "type", "directory"]);
    for index in 0..400_000 {
        let name = format!("{index:06}");
        pack(&mut nar, &["entry", "(", "name", &name, "node"]);
        pack(&mut nar, &["(", "type", "directory", ")", ")"]);
    }
    pack(&mut nar, &[")"]);
    let mut fetcher = Fetcher::new();
    fetcher.hash = jdix_store::source::nar_hash(&nar);
    fetcher.nar = nar;
    // The lock file may have it as an input.
    assert!(LargeSource::verify(&fetcher.nar, &fetcher.hash).is_ok());
    let value = format!(
        r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{}"; }}"#,
        fetcher.hash
    );
    let err = evaluate(Some(&fetcher), &value).unwrap_err().to_string();
    assert!(err.contains("NAR exceeds entry limit"), "{err}");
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
            format!(r#"builtins.fetchTarball {{ url = "{URL}"; name = "x"; }}"#),
            "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument".into(),
        ),
        (
            format!(r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; }}"#),
            format!("in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{URL}'"),
        ),
        (
            format!(
                r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; lastModified = 5; rev = "{REV}"; }}"#
            ),
            format!("in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{URL}'"),
        ),
        (
            format!(r#"builtins.fetchTree {{ type = "file"; url = "{FILE_URL}"; }}"#),
            format!(
                "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{FILE_URL}'"
            ),
        ),
        (
            r#"builtins.fetchTree { type = "git"; url = "https://example.com/x"; }"#.into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input \
             'git+https://example.com/x?shallow=1'"
                .into(),
        ),
        (
            r#"builtins.fetchTree { type = "git"; url = "https://example.com/x"; shallow = false; }"#
                .into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input \
             'git+https://example.com/x'"
                .into(),
        ),
        (
            r#"builtins.fetchTree { type = "git"; url = "https://example.com/x"; submodules = true; }"#
                .into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input \
             'git+https://example.com/x?shallow=1&submodules=1'"
                .into(),
        ),
        (
            r#"builtins.fetchTree { type = "git"; url = "https://example.com/x.git?foo=bar"; ref = "refs/heads/main"; }"#
                .into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input \
             'git+https://example.com/x.git?foo=***&ref=refs/heads/main&shallow=1'"
                .into(),
        ),
        (
            r#"builtins.fetchTree { type = "gitlab"; owner = "a"; repo = "b"; }"#.into(),
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input 'gitlab:a/b'".into(),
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
    // Nix resolves a reference over the network and then checks the hash.
    for value in [
        format!(
            r#"builtins.fetchTree {{ type = "github"; owner = "a"; repo = "b"; narHash = "{HASH}"; }}"#
        ),
        format!(
            r#"builtins.fetchTree {{ type = "git"; url = "https://example.com/x"; narHash = "{HASH}"; }}"#
        ),
    ] {
        let err = evaluate(Some(&fetcher), &value).unwrap_err();
        assert!(
            matches!(err.root(), Error::Unsupported(m) if m.contains("only by narHash")),
            "{value}: {err}"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn named_tarballs_files_and_lockable_tarballs_match_nix() {
    // Nix 2.36.0 evaluates this to the same derivation. A store name gives
    // the tarball another path. A file is not unpacked and has no time of
    // its own. A lockable tarball echoes rev and revCount, as flake-compat
    // passes them, and keeps the archive's time.
    let fetcher = Fetcher::new();
    let flake = r#"{
        outputs = {self}: {
            packages.x86_64-linux.default = let
                named = builtins.fetchTarball { url = "URL"; sha256 = "HASH"; name = "grammars"; };
                file = builtins.fetchTree { type = "file"; url = "FILE_URL"; narHash = "FILE_HASH"; lastModified = 7; };
                flakehub = builtins.fetchTree { type = "tarball"; url = "URL"; narHash = "HASH"; rev = "REV"; revCount = 42; };
                version = (builtins.fromJSON (builtins.readFile file)).metadata.version;
            in
            assert builtins.removeAttrs file [ "outPath" ] == {
                lastModified = 7; lastModifiedDate = "19700101000007"; narHash = "FILE_HASH"; };
            assert builtins.removeAttrs flakehub [ "outPath" ] == {
                lastModified = 1700000000; lastModifiedDate = "20231114221320"; narHash = "HASH";
                rev = "REV"; revCount = 42; shortRev = "86d69d5"; };
            assert builtins.getContext file.outPath == { "FILE_SOURCE".path = true; };
            assert builtins.readFile (named + "/tree-sitter.json") == builtins.readFile file;
            derivation {
                name = "grammar-${version}+${flakehub.shortRev}";
                builder = "/ignore"; system = "x86_64-linux";
                inherit named;
                file = file.outPath;
                src = flakehub;
                count = flakehub.revCount;
                modified = file.lastModifiedDate;
            };
        };
    }"#
    .replace("FILE_URL", FILE_URL)
    .replace("FILE_HASH", FILE_HASH)
    .replace("FILE_SOURCE", FILE_SOURCE)
    .replace("URL", URL)
    .replace("HASH", HASH)
    .replace("REV", REV);
    let found = resolve(Some(&fetcher), &flake, &lock(json!({}), json!({})), &[]).unwrap();
    assert_eq!(
        found.drv_path,
        "/nix/store/bri9ngh4ygfryi8m9pim1qsz7y7fnqk2-grammar-4.2.0+86d69d5.drv"
    );
    assert_eq!(
        found.outputs()["out"],
        "/nix/store/7ycp2b42kf2j9lf0q6p0mi021sn7bpdj-grammar-4.2.0+86d69d5"
    );
    assert_eq!(
        found.sources,
        [
            "/nix/store/kyn25xcpwmk64clj5s8as6p7bd6jicwb-grammars".to_owned(),
            FILE_SOURCE.to_owned(),
            SOURCE.to_owned(),
        ]
        .into()
    );
    // The named and lockable tarballs share one fetch.
    assert_eq!(
        fetcher.sorted_calls(),
        [
            LockedFetch::Tarball {
                url: URL.into(),
                nar_hash: HASH.into()
            },
            LockedFetch::File {
                url: FILE_URL.into(),
                nar_hash: FILE_HASH.into()
            },
        ]
    );
}

#[test]
fn tarball_names_follow_nix_store_path_rules() {
    // Paths from Nix 2.36.0. An empty name is the URL's base name.
    let fetcher = Fetcher::new();
    let tarball = |name: &str| {
        format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; name = "{name}"; }}"#)
    };
    let expr = format!(
        r#"assert {} == "{SOURCE}";
        assert {} == "/nix/store/yxhi5h10bzzrvbi40h5ix4yncmb3ypik-foo";
        assert {} == "/nix/store/fwnb7xm0m0s3nxxw98mlhnwklnsldbip-grammars.tar.gz";
        assert {} == "/nix/store/37snwgvc8sw89gn4gdyjx3l5lk3apac0-..x";
        # Nix ignores `unpack` given as a string, Boolean or integer.
        assert builtins.all (unpack: (builtins.fetchTree {{
            type = "tarball"; url = "{URL}"; narHash = "{HASH}"; inherit unpack; }}).outPath == "{SOURCE}")
            [ "yes" 0 1 false (builtins.fetchTree {{ {REQUEST} }}).outPath ];
        builtins.fetchTree {{ {REQUEST} }}"#,
        tarball("source"),
        tarball("foo"),
        tarball(""),
        tarball("..x"),
    );
    evaluate(Some(&fetcher), &expr).unwrap();
    assert_eq!(
        fetcher.sorted_calls(),
        [
            github(None),
            LockedFetch::Tarball {
                url: URL.into(),
                nar_hash: HASH.into()
            },
        ]
    );
    for name in [".", "..", ".-x", "..-x", "a b", "a/b", &"x".repeat(212)] {
        let err = evaluate(Some(&fetcher), &tarball(name)).unwrap_err();
        assert!(
            matches!(err.root(), Error::Fetch(m) if m.contains("invalid store path name")),
            "{name}: {err}"
        );
    }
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
    // As in Nix, an empty hash is SHA-256 zero: fetched, then a mismatch.
    for value in [
        format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = ""; }}"#),
        format!(r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = ""; }}"#),
    ] {
        let fetcher = Fetcher::new();
        let err = evaluate(Some(&fetcher), &value).unwrap_err();
        assert!(
            matches!(err.root(), Error::Fetch(m) if m.contains(&format!("expected {ZERO}, got {HASH}"))),
            "{value}: {err}"
        );
        assert_eq!(
            fetcher.calls(),
            [LockedFetch::Tarball {
                url: URL.into(),
                nar_hash: ZERO.into()
            }]
        );
    }
    // A file request never accepts a directory, whatever its hash.
    let directory = Fetcher {
        file: grammar().nar,
        ..Fetcher::new()
    };
    let file = format!(
        r#"builtins.fetchTree {{ type = "file"; url = "{FILE_URL}"; narHash = "{FILE_HASH}"; }}"#
    );
    let err = evaluate(Some(&directory), &file).unwrap_err();
    assert!(
        matches!(err.root(), Error::Fetch(m) if m.contains("verifying")),
        "{err}"
    );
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
    // Without a fetcher, the error names the request Nix would make.
    let err = evaluate(None, &format!("builtins.fetchTree {{ {REQUEST} }}")).unwrap_err();
    assert_eq!(
        err.root(),
        &Error::FetchUnavailable(format!("github:example/grammars/{REV}"))
    );
    assert!(
        err.to_string().contains(&format!(
            "fetching github:example/grammars/{REV} during evaluation is not enabled"
        )),
        "{err}"
    );
    let tarball = format!(r#"builtins.fetchTarball {{ url = "{URL}"; sha256 = "{HASH}"; }}"#);
    assert_eq!(
        evaluate(None, &tarball).unwrap_err().root(),
        &Error::FetchUnavailable(URL.into())
    );
    for value in [
        tarball.replace("https://", "http://"),
        tarball.replace("https://", "https://user@"),
        tarball.replace(".gz", ".gz#x"),
        format!(
            r#"builtins.fetchTree {{ type = "file"; url = "{FILE_URL}"; narHash = "{FILE_HASH}"; name = "x"; }}"#
        ),
        format!(
            r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{HASH}"; rev = "main"; }}"#
        ),
        format!(
            r#"builtins.fetchTree {{ type = "gitlab"; owner = "a"; repo = "b"; rev = "{REV}"; }}"#
        ),
        format!(
            r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{HASH}"; unpack = null; }}"#
        ),
        format!(
            r#"builtins.fetchTree {{ type = "tarball"; url = "{URL}"; narHash = "{HASH}"; unpack = -1; }}"#
        ),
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
        (request.replace(url, &format!("{url}/")), None),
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
                submodules: false,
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

// A second lock read from the flake's own tree, as flake-parts partitions
// load `dev/flake.lock` through a vendored flake-compat: each node's locked
// attributes go to fetchTree unchanged, with `dir` removed.
const PARTITION_FLAKE: &str = r#"{
    inputs.a = { url = "github:example/grammars"; flake = false; };
    outputs = { self, ... }: let
        lock = builtins.fromJSON (builtins.readFile ./dev/flake.lock);
        fetch = node: builtins.fetchTree (node.info or { } // removeAttrs node.locked [ "dir" ]);
        src = fetch lock.nodes.${lock.nodes.${lock.root}.inputs.grammars};
        version = (builtins.fromJSON (builtins.readFile "${src}/./tree-sitter.json")).metadata.version;
    in {
        packages.x86_64-linux.default = derivation {
            name = "grammar-${version}+${src.shortRev}";
            builder = "/ignore"; system = "x86_64-linux";
            inherit src;
            sha = src.narHash;
            commit = src.rev;
            modified = src.lastModifiedDate;
        };
    };
}"#;

fn partition(root_pin: Option<Value>) -> (Archive, String) {
    let files = grammar();
    let mut pin = node(&files);
    pin["locked"]["lastModified"] = json!(MODIFIED);
    pin["locked"]["dir"] = json!("");
    let sub = lock(
        json!({ "grammars": pin }),
        json!({ "grammars": "grammars" }),
    );
    // Only a flake that declares the input may have it in its root lock.
    let (flake, root_lock) = match root_pin {
        Some(pin) => (
            PARTITION_FLAKE.to_owned(),
            lock(json!({ "a": pin }), json!({ "a": "a" })),
        ),
        None => (
            PARTITION_FLAKE.replace(
                r#"inputs.a = { url = "github:example/grammars"; flake = false; };"#,
                "",
            ),
            lock(json!({}), json!({})),
        ),
    };
    let root = archive(&[
        ("flake.nix", &flake),
        ("flake.lock", &root_lock),
        ("dev/flake.lock", &sub),
    ]);
    (root, root_lock)
}

#[test]
fn a_partition_lock_outside_the_root_lock_is_fetched_like_nix() {
    // Nix 2.36.0 fetches the second lock's commit, as for a direct request.
    let (root, lock) = partition(None);
    let fetcher = Fetcher::new();
    let found = resolve_root(Some(&fetcher), &root, &lock, &[]).unwrap();
    assert_eq!(found.sources, [SOURCE.to_owned()].into());
    assert_eq!(
        found.drv_path,
        "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
    );
    assert_eq!(fetcher.calls(), [github(Some(HASH))]);
    // Without a fetcher the error names the commit, not a lock mismatch.
    let err = resolve_root(None, &root, &lock, &[]).unwrap_err();
    assert_eq!(
        err.root(),
        &Error::FetchUnavailable(format!("github:example/grammars/{REV}"))
    );
}

#[test]
fn a_partition_lock_pin_the_root_lock_shares_needs_no_fetch() {
    // The same commit and hash in the root lock serve the request, with or
    // without a fetcher, and give the same derivation.
    let files = grammar();
    let (root, lock) = partition(Some(node(&files)));
    let fetcher = Fetcher::new();
    for fetcher in [Some(&fetcher as &dyn LockedFetcher), None] {
        let found = resolve_root(fetcher, &root, &lock, &[("a", &files)]).unwrap();
        assert_eq!(found.sources, [SOURCE.to_owned()].into());
        assert_eq!(
            found.drv_path,
            "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn fetchurl_fetches_by_any_sha256_encoding_with_flat_store_path() {
    use jdix_store::derivation::FixedHash;
    use sha2::{Digest, Sha256};

    let body = br#"{"metadata":{"version":"4.2.0"}}"#;
    let flat_digest: [u8; 32] = Sha256::digest(body).into();
    let flat = FixedHash::Flat(flat_digest);
    let sri = flat.encode("sri").unwrap();
    let hex = flat.encode("base16").unwrap();
    let nix32 = flat.encode("nix32").unwrap();
    let base64 = flat.encode("base64").unwrap();
    let default_path = jdix_store::identity::flat("tree-sitter.json", flat_digest).unwrap();
    let named_path = jdix_store::identity::flat("custom.json", flat_digest).unwrap();

    let flake = format!(
        r#"{{
            outputs = {{ self }}: {{
                packages.x86_64-linux.default = let
                    a = builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{sri}"; }};
                    b = builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{hex}"; }};
                    c = builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{nix32}"; name = ""; }};
                    d = builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "sha256:{base64}"; name = "custom.json"; }};
                    version = (builtins.fromJSON (builtins.readFile a)).metadata.version;
                in
                    assert builtins.typeOf a == "string";
                    assert a == "{default_path}";
                    assert b == a;
                    assert c == a;
                    assert d == "{named_path}";
                    assert builtins.getContext a == {{ "{default_path}" = {{ path = true; }}; }};
                    derivation {{
                        name = "url-${{version}}";
                        builder = "/ignore";
                        system = "x86_64-linux";
                        inherit a d;
                    }};
            }};
        }}"#
    );
    let fetcher = Fetcher::new();
    let found = resolve(Some(&fetcher), &flake, &lock(json!({}), json!({})), &[]).unwrap();
    assert_eq!(found.sources, [default_path, named_path].into());
    // All four encodings and both names share one underlying fetch.
    assert_eq!(
        fetcher.calls(),
        [LockedFetch::Url {
            url: FILE_URL.into(),
            sha256: sri,
        }]
    );
}

#[test]
fn fetchurl_pure_mode_and_validation_errors() {
    use jdix_store::derivation::FixedHash;
    use sha2::{Digest, Sha256};

    let body = br#"{"metadata":{"version":"4.2.0"}}"#;
    let sri = FixedHash::Flat(Sha256::digest(body).into())
        .encode("sri")
        .unwrap();

    // Unhashed string or attrset is refused in pure mode without calling the fetcher.
    for expr in [
        format!(r#"builtins.fetchurl "{FILE_URL}""#),
        format!(r#"builtins.fetchurl {{ url = "{FILE_URL}"; }}"#),
    ] {
        let fetcher = Fetcher::new();
        let err = evaluate(Some(&fetcher), &expr).unwrap_err();
        assert_eq!(
            err.root(),
            &Error::PureEval(
                "in pure evaluation mode, 'fetchurl' requires a 'sha256' argument".into()
            ),
            "{expr}: {err}"
        );
        assert!(fetcher.calls().is_empty());
    }

    // Empty hash fetches with SHA-256 zero and fails with a mismatch.
    let fetcher = Fetcher::new();
    let err = evaluate(
        Some(&fetcher),
        &format!(r#"builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = ""; }}"#),
    )
    .unwrap_err();
    assert!(
        matches!(err.root(), Error::Fetch(m) if m.contains(&format!("expected {ZERO}, got {sri}"))),
        "{err}"
    );
    assert_eq!(
        fetcher.calls(),
        [LockedFetch::Url {
            url: FILE_URL.into(),
            sha256: ZERO.into(),
        }]
    );

    // Invalid store path names, unexpected attrs, missing url, non-HTTPS URLs, and wrong types.
    let fetcher = Fetcher::new();
    for name in [".", "..", ".-x", "..-x", "a b", "a/b"] {
        let err = evaluate(
            Some(&fetcher),
            &format!(
                r#"builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{sri}"; name = "{name}"; }}"#
            ),
        )
        .unwrap_err();
        assert!(
            matches!(err.root(), Error::Fetch(m) if m.contains("invalid store path name")),
            "{name}: {err}"
        );
    }
    let err = evaluate(
        Some(&fetcher),
        &format!(r#"builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{sri}"; extra = 1; }}"#),
    )
    .unwrap_err();
    assert_eq!(err.root(), &Error::Unexpected("extra".into()));
    let err = evaluate(
        Some(&fetcher),
        &format!(r#"builtins.fetchurl {{ sha256 = "{sri}"; }}"#),
    )
    .unwrap_err();
    assert_eq!(err.root(), &Error::Missing("url".into()));
    let err = evaluate(
        Some(&fetcher),
        &format!(r#"builtins.fetchurl {{ url = "http://example.com/a"; sha256 = "{sri}"; }}"#),
    )
    .unwrap_err();
    assert!(matches!(err.root(), Error::Unsupported(_)), "{err}");
    let err = evaluate(Some(&fetcher), "builtins.fetchurl 42").unwrap_err();
    assert!(matches!(err.root(), Error::Type(_)), "{err}");
    assert!(fetcher.calls().is_empty());

    // Without a fetcher, a valid pinned fetchurl reports FetchUnavailable.
    let err = evaluate(
        None,
        &format!(r#"builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{sri}"; }}"#),
    )
    .unwrap_err();
    assert_eq!(
        err.root(),
        &Error::FetchUnavailable(format!("url+{FILE_URL}"))
    );

    // A directory NAR is never accepted for fetchurl.
    let directory = Fetcher {
        file: grammar().nar,
        ..Fetcher::new()
    };
    let err = evaluate(
        Some(&directory),
        &format!(r#"builtins.fetchurl {{ url = "{FILE_URL}"; sha256 = "{sri}"; }}"#),
    )
    .unwrap_err();
    assert!(
        matches!(err.root(), Error::Fetch(m) if m.contains("verifying")),
        "{err}"
    );
}

#[test]
fn no_error_shows_the_secret_in_a_url() {
    let hash = HASH;
    let mut shown = 0;
    for url in [
        "https://user:SECRET@h.example/a.tgz",
        "https://user:pa/SECRET@h.example/a.tgz",
        "https://user:12 SECRET@h.example/a.tgz",
        "https://user:12'SECRET@h.example/a.tgz",
        "http://user:SECRET@h.example/a.tgz",
        "https://h.example/a.tgz?token=SECRET",
    ] {
        for call in [
            format!(r#"fetchTarball {{ url = "{url}"; sha256 = "{hash}"; }}"#),
            format!(r#"fetchTarball {{ url = "{url}"; sha256 = "{hash}"; name = "a b"; }}"#),
            format!(r#"fetchurl {{ url = "{url}"; sha256 = "{hash}"; }}"#),
            format!(r#"fetchurl {{ url = "{url}"; sha256 = "{hash}"; name = "a"; }}"#),
            format!(r#"fetchTree {{ type = "tarball"; url = "{url}"; }}"#),
            format!(r#"fetchTree {{ type = "file"; url = "{url}"; narHash = "{hash}"; }}"#),
            format!(r#"fetchTree {{ type = "git"; url = "{url}"; }}"#),
            format!(r#"fetchGit "{url}""#),
            format!(r#"fetchGit {{ url = "{url}"; rev = "{REV}"; name = "a b"; }}"#),
            format!(r#"getFlake "{url}""#),
        ] {
            for fetcher in [None, Some(&Refusing as &dyn LockedFetcher)] {
                let error = evaluate(fetcher, &format!("builtins.{call}")).unwrap_err();
                let text = format!("{error} {error:?}");
                assert!(!text.contains("SECRET"), "{call}: {text}");
                shown += usize::from(
                    text.contains("h.example/a.tgz") || text.contains("https://user:***/***"),
                );
            }
        }
    }
    // Most of them still name the host and path.
    assert!(shown > 40, "{shown}");
}

/// A fetcher that quotes the URL in its error.
struct Refusing;

impl LockedFetcher for Refusing {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        Err(format!("cannot GET {}", request.url()))
    }
}
