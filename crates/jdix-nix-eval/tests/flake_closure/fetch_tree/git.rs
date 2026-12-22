//! `builtins.fetchGit` of a full revision. Nix 2.36.0 gives a commit without
//! export-ignore attributes the same tree, store path and attributes from
//! fetchGit as from a pinned Git fetchTree, plus `revCount`. Expected values
//! come from Nix fetching an equivalent local repository.
use super::super::external;
use super::super::shallow::pin;
use super::{
    Error, Fetcher, HASH, LargeSource, LockedFetch, REV, SOURCE, archive, evaluate, grammar,
};
use jdix_nix_eval::verified::FetchTree;

const URL: &str = "https://github.com/example/grammars";
// The derivation of `shallow_git_commits_fetch_like_an_explicit_grant`.
const DRV: &str = "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv";

fn git(submodules: bool, nar_hash: Option<&str>) -> LockedFetch {
    LockedFetch::Git {
        url: URL.into(),
        rev: REV.into(),
        nar_hash: nar_hash.map(Into::into),
        submodules,
    }
}

fn expect(args: &str, submodules: bool) -> String {
    format!(
        r#"let src = builtins.fetchGit {{ {args} }}; in
        assert builtins.attrNames src == [
            "lastModified" "lastModifiedDate" "narHash" "outPath" "rev" "revCount"
            "shortRev" "submodules"
        ];
        assert builtins.removeAttrs src ["revCount"] == {{
            lastModified = 1700000000; lastModifiedDate = "20231114221320";
            narHash = "{HASH}"; outPath = "{SOURCE}"; rev = "{REV}";
            shortRev = "86d69d5"; submodules = {submodules};
        }};
        assert builtins.getContext src.outPath == {{ "{SOURCE}".path = true; }};
        src"#
    )
}

#[test]
fn full_revisions_fetch_the_tree_of_a_pinned_git_fetch_tree() {
    for (args, submodules, hash) in [
        (format!(r#"url = "{URL}"; rev = "{REV}";"#), false, None),
        // nixpkgs' importCargoLock for a Git dependency.
        (
            format!(r#"url = "{URL}"; rev = "{REV}"; allRefs = true; submodules = true;"#),
            true,
            None,
        ),
        (
            format!(
                r#"url = "{URL}"; rev = "{REV}"; ref = "main"; shallow = true;
                exportIgnore = false; lfs = false; narHash = "{HASH}";"#
            ),
            false,
            Some(HASH),
        ),
        // Nix gives the URL of a repository page the same source.
        (format!(r#"url = "{URL}/"; rev = "{REV}";"#), false, None),
        (format!(r#"url = "{URL}//"; rev = "{REV}";"#), false, None),
    ] {
        let fetcher = Fetcher::new();
        let found = evaluate(Some(&fetcher), &expect(&args, submodules)).unwrap();
        assert_eq!(found.drv_path, DRV, "{args}");
        assert_eq!(found.sources, [SOURCE.to_owned()].into());
        assert_eq!(fetcher.calls(), [git(submodules, hash)]);
    }
}

#[test]
fn rev_count_is_zero_for_a_shallow_fetch_and_unknown_otherwise() {
    // Nix counts the commits of a full clone, here one, and reports zero
    // for a shallow one. A tree fetched by commit has no count to report.
    let fetcher = Fetcher::new();
    let shallow = format!(
        r#"let src = builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; shallow = true; }};
        in assert src.revCount == 0; src"#
    );
    assert_eq!(evaluate(Some(&fetcher), &shallow).unwrap().drv_path, DRV);
    let full = format!(
        r#"let src = builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; }};
        in assert src.revCount > 0; src"#
    );
    let err = evaluate(Some(&fetcher), &full).unwrap_err();
    assert!(matches!(err.root(), Error::Unsupported(_)), "{err}");
}

#[test]
fn unlocked_requests_fail_with_nix_pure_mode_errors_before_fetching() {
    let fetcher = Fetcher::new();
    for (value, query) in [
        (format!(r#""{URL}""#), "?exportIgnore=1".to_owned()),
        (format!(r#"{{ url = "{URL}"; }}"#), "?exportIgnore=1".into()),
        (
            format!(r#"{{ url = "{URL}"; ref = "main"; submodules = true; allRefs = true; }}"#),
            "?ref=main&submodules=1".into(),
        ),
        (
            format!(r#"{{ url = "{URL}"; shallow = true; exportIgnore = false; }}"#),
            "?shallow=1".into(),
        ),
        (
            format!(r#"{{ url = "{URL}?dir=x"; ref = "refs/tags/v1"; }}"#),
            "?dir=x&exportIgnore=1&ref=refs/tags/v1".into(),
        ),
        (
            format!(r#"{{ url = "{URL}"; lfs = true; }}"#),
            "?exportIgnore=1&lfs=1".into(),
        ),
    ] {
        let err = evaluate(Some(&fetcher), &format!("builtins.fetchGit {value}")).unwrap_err();
        assert_eq!(
            err.root(),
            &Error::PureEval(format!(
                "in pure evaluation mode, 'fetchGit' doesn't fetch unlocked input 'git+{URL}{query}'"
            )),
            "{value}"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn requests_nix_would_answer_differently_fail_closed_without_fetching() {
    let fetcher = Fetcher::new();
    let base = format!(r#"url = "{URL}"; rev = "{REV}";"#);
    for args in [
        format!("{base} lfs = true;"),
        format!("{base} verifyCommit = true;"),
        format!(r#"{base} publicKey = "AAAA";"#),
        format!("{base} revCount = 1;"),
        format!(r#"{base} narHash = "wrong";"#),
        base.replace("github.com", "example.com"),
        base.replace(URL, "https://example.com/example/grammars/"),
        base.replace(URL, "https://github.com/example/"),
        base.replace(URL, &format!("{URL}/tree/")),
        base.replace("https://", "http://"),
        base.replace("https://", "https://user@"),
        base.replace(REV, &REV[..7]),
        format!(r#"url = "{URL}"; rev = 1;"#),
        format!(r#"url = "{URL}"; rev = "{REV}"; shallow = "yes";"#),
    ] {
        let err = evaluate(Some(&fetcher), &format!("builtins.fetchGit {{ {args} }}")).unwrap_err();
        assert!(
            matches!(err.root(), Error::Unsupported(_) | Error::Type(_)),
            "{args}: {err}"
        );
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn an_unsupported_host_is_named_as_the_reason() {
    let fetcher = Fetcher::new();
    let reason_with = |call: &str, url: &str, rev: &str, extra: &str| {
        let args = format!(r#"url = "{url}"; rev = "{rev}"; {extra}"#);
        let expr = match call {
            "fetchGit" => format!("builtins.fetchGit {{ {args} }}"),
            _ => format!(
                r#"builtins.fetchTree {{ type = "git"; ref = "HEAD"; shallow = true; {args} }}"#
            ),
        };
        evaluate(Some(&fetcher), &expr)
            .unwrap_err()
            .root()
            .to_string()
    };
    let reason = |call: &str, url: &str, rev: &str| reason_with(call, url, rev, "");
    for (call, other) in [
        (
            "fetchGit",
            "builtins.fetchGit expects an HTTPS URL and a full revision",
        ),
        (
            "fetchTree",
            "builtins.fetchTree expects a pinned GitHub or shallow Git request",
        ),
    ] {
        let url = "https://example.com/example/grammars";
        let err = reason_with(call, url, REV, r#"narHash = "wrong";"#);
        assert!(err.contains(other), "{err}");
        for url in [
            "https://example.com/example/grammars",
            "https://example.com/grammars.git",
            "https://github.com.example.com/example/grammars",
            "https://example.com:8443/example/grammars",
            "https://example.com?example/grammars",
        ] {
            let err = reason(call, url, REV);
            assert!(err.contains("from a host other than github.com"), "{err}");
            // The URL can hold private locations, so it is not repeated.
            assert!(!err.contains("example"), "{err}");
        }
        // These are refused for another reason than their host.
        for (url, rev) in [
            (URL, &REV[..7]),
            ("https://github.com/example", REV),
            ("https://example.com/example/grammars", &REV[..7]),
            ("https://example.com/example/grammars", &"0".repeat(40)),
            ("https://user@github.com/example/grammars", REV),
            ("https://user:a/b@github.com/example/grammars", REV),
            ("https://github.com:8443/example/grammars", REV),
            ("https://github.com?example/grammars", REV),
            ("https://github.com#example/grammars", REV),
            ("https://GitHub.com/example/grammars", REV),
            ("http://example.com/example/grammars", REV),
        ] {
            let err = reason(call, url, rev);
            assert!(err.contains(other), "{url}: {err}");
        }
    }
    assert!(fetcher.calls().is_empty());
}

#[test]
fn export_ignore_attributes_fail_closed() {
    // Nix 2.36.0 drops export-ignore paths unless submodules are fetched
    // and never applies export-subst.
    let json = r#"{"metadata":{"version":"4.2.0"}}"#;
    let served = |files: &[(&str, &str)]| {
        let tree = archive(files);
        Fetcher {
            nar: tree.nar,
            hash: tree.hash,
            ..Fetcher::new()
        }
    };
    let base = format!(r#"url = "{URL}"; rev = "{REV}";"#);
    let fetch = |fetcher: &Fetcher, args: &str| {
        evaluate(Some(fetcher), &format!("builtins.fetchGit {{ {args} }}"))
    };
    for files in [
        [
            ("tree-sitter.json", json),
            (".gitattributes", "docs export-ignore\n"),
        ],
        [
            ("tree-sitter.json", json),
            ("sub/.gitattributes", "*.md export-ignore\n"),
        ],
        // Git applies a macro and a quoted pattern too.
        [
            ("tree-sitter.json", json),
            (".gitattributes", "[attr]skip export-ignore\ndocs skip\n"),
        ],
        [
            ("tree-sitter.json", json),
            (".gitattributes", "\"docs\" export-ignore\n"),
        ],
        [
            ("tree-sitter.json", json),
            (".gitattributes", "\"docs\"export-ignore\n"),
        ],
        [
            ("tree-sitter.json", json),
            (".gitattributes", "docs export-ignore\0junk\n"),
        ],
        [
            ("tree-sitter.json", json),
            (".gitattributes", "\"#docs\" export-ignore\n"),
        ],
        [
            ("tree-sitter.json", json),
            (".gitattributes", "\x0c#docs export-ignore\n"),
        ],
    ] {
        let fetcher = served(&files);
        for args in [
            base.clone(),
            format!("{base} exportIgnore = true; submodules = true;"),
        ] {
            let err = fetch(&fetcher, &args).unwrap_err();
            assert!(
                err.to_string().contains("export-ignore"),
                "{files:?} {args}: {err}"
            );
        }
        fetch(&fetcher, &format!("{base} exportIgnore = false;")).unwrap();
        fetch(&fetcher, &format!("{base} submodules = true;")).unwrap();
    }
    // Git 2.56 filters nothing for comments, unset or unspecified
    // attributes, or export-subst.
    for attributes in [
        "tree-sitter.json export-subst\n",
        "# docs export-ignore\n",
        "  # docs export-ignore\n",
        "* -export-ignore\n",
        "* !export-ignore\n",
    ] {
        let fetcher = served(&[("tree-sitter.json", json), (".gitattributes", attributes)]);
        fetch(&fetcher, &base).unwrap();
    }
}

#[test]
fn submodules_come_from_a_fetcher_and_never_from_a_grant() {
    let files = archive(&[
        ("tree-sitter.json", r#"{"metadata":{"version":"4.2.0"}}"#),
        (".gitmodules", "[submodule \"sub\"]\n"),
        ("sub/file", "expanded"),
    ]);
    let hash = files.hash.clone();
    let fetcher = Fetcher {
        nar: files.nar.clone(),
        hash: files.hash,
        ..Fetcher::new()
    };
    let expr = |submodules: bool, extra: &str| {
        format!(
            r#"let src = builtins.fetchGit {{
                url = "{URL}"; rev = "{REV}"; submodules = {submodules}; {extra}
            }}; in
            assert src.submodules == {submodules};
            assert builtins.readFile "${{src}}/sub/file" == "expanded";
            src"#
        )
    };
    // The two trees of one commit are separate requests, even when nothing
    // but `submodules` tells them apart.
    for (extra, nar_hash) in [
        (String::new(), None),
        (format!(r#"narHash = "{hash}";"#), Some(&*hash)),
    ] {
        let fetcher = Fetcher {
            nar: files.nar.clone(),
            hash: hash.clone(),
            ..Fetcher::new()
        };
        let both = format!(
            "builtins.seq ({}) ({})",
            expr(false, ""),
            expr(true, &extra)
        );
        evaluate(Some(&fetcher), &both).unwrap();
        assert_eq!(fetcher.calls(), [git(false, None), git(true, nar_hash)]);
    }

    // A grant covers the tree without its submodules only.
    let archive = LargeSource::verify(&files.nar, &hash).unwrap();
    let mut pin = pin(URL);
    pin.nar_hash = hash;
    let tree = || FetchTree::from_trusted_shallow_git(&pin, &archive).unwrap();
    external::evaluate(&[tree()], &expr(false, "")).unwrap();
    let err = external::evaluate(&[tree()], &expr(true, "")).unwrap_err();
    assert!(err.to_string().contains("submodules"), "{err}");
    let fetcher = Fetcher {
        calls: Default::default(),
        ..fetcher
    };
    external::evaluate_with(&[tree()], Some(&fetcher), &expr(true, "")).unwrap();
    assert_eq!(fetcher.calls(), [git(true, None)]);
}

#[test]
fn a_grant_without_submodules_serves_a_request_for_them_despite_a_fetcher() {
    let files = grammar();
    let archive = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin(URL);
    let tree = || FetchTree::from_trusted_shallow_git(&pin, &archive).unwrap();
    let args = format!(r#"url = "{URL}"; rev = "{REV}"; allRefs = true; submodules = true;"#);
    let offline = Fetcher {
        fail: true,
        ..Fetcher::new()
    };
    let expr = expect(&args, true);
    let found = external::evaluate_with(&[tree()], Some(&offline), &expr).unwrap();
    assert_eq!(found.drv_path, DRV);
    assert_eq!(offline.calls(), []);
    // Without the grant, the same request needs the fetcher.
    external::evaluate_with(&[], Some(&offline), &expr).unwrap_err();
    assert_eq!(offline.calls(), [git(true, None)]);
}

#[test]
fn names_follow_nix_store_paths() {
    // `nix-store --print-fixed-path --recursive sha256` of the same NAR.
    let fetcher = Fetcher::new();
    let named = format!(
        r#"let src = builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; name = "grammars"; }};
        in assert src.outPath == "/nix/store/kyn25xcpwmk64clj5s8as6p7bd6jicwb-grammars"; src"#
    );
    let found = evaluate(Some(&fetcher), &named).unwrap();
    assert_eq!(
        found.sources,
        ["/nix/store/kyn25xcpwmk64clj5s8as6p7bd6jicwb-grammars".to_owned()].into()
    );
    let invalid = format!(r#"builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; name = "a b"; }}"#);
    let err = evaluate(Some(&fetcher), &invalid).unwrap_err();
    assert!(matches!(err.root(), Error::Fetch(_)), "{err}");
    assert_eq!(fetcher.calls(), [git(false, None)]);
}

#[test]
fn an_explicit_grant_serves_fetch_git_without_a_fetcher() {
    let files = grammar();
    let archive = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin(URL);
    let tree = || FetchTree::from_trusted_shallow_git(&pin, &archive).unwrap();
    let args = format!(r#"url = "{URL}"; rev = "{REV}"; allRefs = true; submodules = true;"#);
    let expr = expect(&args, true);
    assert_eq!(external::evaluate(&[tree()], &expr).unwrap().drv_path, DRV);
    // Without the grant, the caller learns which commit to authorize.
    assert!(matches!(
        external::evaluate(&[], &expr).unwrap_err().root(),
        Error::MissingShallowGit(request)
            if &*request.url == URL && &*request.rev == REV && request.nar_hash.is_none()
    ));
    // A grant serves only its own name, so another name is refused before
    // the caller is asked to authorize anything.
    let named =
        format!(r#"builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; name = "grammars"; }}"#);
    for trees in [vec![], vec![tree()]] {
        let err = external::evaluate(&trees, &named).unwrap_err();
        assert!(matches!(err.root(), Error::Unsupported(_)), "{err}");
    }
    // A conflicting hash fails against the grant under any name.
    let wrong = format!("sha256-{}=", "A".repeat(43));
    for name in ["source", "grammars"] {
        let expr = format!(
            r#"builtins.fetchGit {{ url = "{URL}"; rev = "{REV}"; name = "{name}"; narHash = "{wrong}"; }}"#
        );
        let err = external::evaluate(&[tree()], &expr).unwrap_err();
        assert!(
            err.to_string().contains("narHash mismatch"),
            "{name}: {err}"
        );
    }
}
