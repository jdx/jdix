use super::super::LargeSource;
use super::{Error, HASH, REQUEST, REV, SOURCE, external::evaluate, grammar};
use jdix_nix_eval::locked_inputs::{FetchPin, Location};
use jdix_nix_eval::verified::FetchTree;

const URL: &str = "https://gitlab.com/example/grammars";

pub(super) fn pin(url: &str) -> FetchPin {
    FetchPin {
        nar_hash: HASH.into(),
        location: Location::Git {
            url: url.into(),
            rev: REV.into(),
            shallow: true,
            submodules: false,
            last_modified: Some(1_700_000_000),
            rev_count: None,
        },
    }
}

fn request(url: &str) -> String {
    format!(r#"type = "git"; url = "{url}"; rev = "{REV}"; ref = "HEAD"; shallow = true;"#)
}

#[test]
fn shallow_git_matches_nix_source_info_context_and_identity() {
    // Nix 2.36.0 on the same synthetic commit via shallow local Git.
    let files = grammar();
    let archive = LargeSource::verify(&files.nar, HASH).unwrap();
    for url in [
        URL,
        "https://codeberg.org/a/b.git",
        "https://git.sr.ht/~a/b",
    ] {
        let pin = pin(url);
        let tree = FetchTree::from_trusted_shallow_git(&pin, &archive).unwrap();
        let expr = format!(
            r#"let
            src = builtins.fetchTree {{ {} }};
        in assert src == {{
            lastModified = 1700000000; lastModifiedDate = "20231114221320";
            narHash = "{HASH}"; outPath = "{SOURCE}"; rev = "{REV}";
            shortRev = "86d69d5"; submodules = false;
        }};
        assert builtins.getContext src.outPath == {{ "{SOURCE}".path = true; }};
        src"#,
            request(url)
        );
        let result = evaluate(&[tree], &expr).unwrap();
        assert_eq!(result.sources, [SOURCE.to_owned()].into());
        assert_eq!(
            result.drv_path,
            "/nix/store/w15gjkyg93cwgqys1q187fxgg9akl6v8-grammar-4.2.0+86d69d5.drv"
        );
        assert_eq!(
            result.outputs()["out"],
            "/nix/store/phpc5v00rpybxdzagxgfxajzy9g449dz-grammar-4.2.0+86d69d5"
        );
    }
}

#[test]
fn git_requests_require_the_exact_authorized_identity_and_options() {
    let files = grammar();
    let archive = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin(URL);
    let tree = || FetchTree::from_trusted_shallow_git(&pin, &archive).unwrap();
    let req = request(URL);
    let expr = format!(r#"fetchTree {{ {req} narHash = "{HASH}"; }}"#);
    evaluate(&[tree()], &expr).unwrap();
    assert!(matches!(
        evaluate(&[], &expr).unwrap_err().root(),
        Error::MissingShallowGit(request)
            if &*request.url == URL && &*request.rev == REV && request.nar_hash.as_deref() == Some(HASH)
    ));
    assert!(matches!(
        evaluate(&[tree(), tree()], &expr),
        Err(Error::InvalidPackage("duplicate Git fetchTree pin"))
    ));
    for invalid in [
        REQUEST.into(),
        request("https://gitlab.com/example/grammars.git"),
        req.replace("gitlab.com", "codeberg.org"),
        req.replace(REV, &REV[..7]),
        req.replace(REV, super::super::REV),
        req.replace("HEAD", "main"),
        req.replace(r#"ref = "HEAD";"#, ""),
        req.replace("shallow = true;", ""),
        req.replace("true", "false"),
        req.replace("true", r#""true""#),
        format!("{req} submodules = true;"),
        format!(r#"{req} narHash = "wrong";"#),
    ] {
        let err = evaluate(&[tree()], &format!("fetchTree {{ {invalid} }}")).unwrap_err();
        assert!(
            err.to_string().contains("fetchTree")
                || matches!(err.root(), Error::FetchUnavailable(_)),
            "{invalid}: {err}"
        );
    }
}

#[test]
fn reject_invalid_or_unbound_shallow_git_pins() {
    let files = grammar();
    let archive = LargeSource::verify(&files.nar, HASH).unwrap();
    let reject = |p: &FetchPin| {
        assert!(
            FetchTree::from_trusted_shallow_git(p, &archive).is_err(),
            "{p:?}"
        )
    };
    for url in [
        "file:///repo",
        "http://gitlab.com/a/b",
        "https://user@gitlab.com/a/b",
        "https://gitlab.com/../b",
        "https://gitlab.com/a/b?foo",
        "https://gitlab.com/a/b#ref",
        "https://gitlab.com/a/b/c",
        "https://host.invalid/a/b",
        "https://git.sr.ht/a/b",
    ] {
        reject(&pin(url));
    }
    reject(&FetchPin {
        nar_hash: super::archive(&[("other", "file")]).hash,
        ..pin(URL)
    });
    for (revision, shallow, time, count) in [
        ("0".repeat(40), true, Some(1), None),
        ("123".into(), true, Some(1), None),
        (REV.into(), false, Some(1), None),
        (REV.into(), true, None, None),
        (REV.into(), true, Some(u64::MAX), None),
        (REV.into(), true, Some(1), Some(1)),
    ] {
        reject(&FetchPin {
            location: Location::Git {
                url: URL.into(),
                rev: revision,
                shallow,
                submodules: false,
                last_modified: time,
                rev_count: count,
            },
            ..pin(URL)
        });
    }
}
