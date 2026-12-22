use super::super::{BTreeMap, LargeSource, SYSTEM};
use super::{Error, FlakeClosure, HASH, REQUEST, REV, SOURCE, archive, grammar, json, lock, node};
use jdix_nix_eval::locked_inputs::{Forge, Source};
use jdix_nix_eval::verified::{
    FetchTree, Installable, LockedFetcher, SourceOptions, resolve_installable_at_with_sources,
};

fn pin() -> Source {
    Source {
        forge: Forge::Github,
        host: None,
        owner: "example".into(),
        repo: "grammars".into(),
        rev: REV.into(),
        nar_hash: HASH.into(),
        last_modified: Some(1_700_000_000),
        rev_count: None,
        dir: None,
        submodules: false,
    }
}

pub(super) fn evaluate(trees: &[FetchTree<'_>], value: &str) -> Result<FlakeClosure, Error> {
    evaluate_with(trees, None, value)
}

pub(super) fn evaluate_with(
    trees: &[FetchTree<'_>],
    fetcher: Option<&dyn LockedFetcher>,
    value: &str,
) -> Result<FlakeClosure, Error> {
    let flake = r#"{
        outputs = {self}: {
            packages.x86_64-linux.default = assert self.inputs == {}; let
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
    }"#.replace("VALUE",value);
    let lock = lock(json!({}), json!({}));
    let root = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    Ok(resolve_installable_at_with_sources(
        &lock,
        &verified,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package("default"),
        SourceOptions {
            fetch_trees: trees,
            fetcher,
            ..Default::default()
        },
    )?
    .closure)
}

#[test]
fn explicit_pin_matches_the_locked_fixture_without_adding_an_input() {
    let files = grammar();
    let verified = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin();
    let tree = FetchTree::from_trusted_pin(&pin, &verified).unwrap();
    let request = format!("builtins.fetchTree {{ {REQUEST} }}");
    assert!(evaluate(&[], &request).is_err());
    let actual = evaluate(&[tree], &request).unwrap();
    let expected = super::resolve(&files, node(&files), REQUEST).unwrap();
    assert_eq!(actual.drv_path, expected.drv_path);
    assert_eq!(actual.outputs(), expected.outputs());
    assert_eq!(actual.sources, expected.sources);
}

#[test]
fn knowing_the_store_path_or_digest_never_selects_a_tree() {
    let files = grammar();
    let verified = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin();
    let trees = [FetchTree::from_trusted_pin(&pin, &verified).unwrap()];
    // Force the attempted lookup, then use a valid request so accepting the
    // first operation would silently produce a successful closure.
    for attempt in [
        format!(r#"builtins.path {{ path = "{SOURCE}/tree-sitter.json"; }}"#),
        format!(r#"builtins.appendContext "{SOURCE}" {{ "{SOURCE}".path = true; }}"#),
        format!(r#"builtins.readFile "{SOURCE}/tree-sitter.json""#),
        format!(r#"fetchTree {{ type = "github"; narHash = "{HASH}"; }}"#),
        format!(
            r#"fetchTree {{ type = "tarball"; url = "https://example.invalid"; narHash = "{HASH}"; }}"#
        ),
        format!(
            r#"fetchTree {{ {} narHash = "{HASH}"; }}"#,
            REQUEST.replace("grammars", "other")
        ),
        format!(
            r#"fetchTree {{ {} }}"#,
            REQUEST.replace(REV, super::super::REV)
        ),
    ] {
        let expr = format!("builtins.seq ({attempt}) (fetchTree {{ {REQUEST} }})");
        assert!(evaluate(&trees, &expr).is_err(), "{attempt}");
    }
}

#[test]
fn only_complete_github_pins_can_be_bound_to_an_archive() {
    let files = grammar();
    let verified = LargeSource::verify(&files.nar, HASH).unwrap();
    for invalid in [
        Source {
            forge: Forge::GithubGit,
            ..pin()
        },
        Source {
            owner: "bad@host".into(),
            ..pin()
        },
        Source {
            repo: "../name".into(),
            ..pin()
        },
        Source {
            rev: "0".repeat(40),
            ..pin()
        },
        Source {
            rev: "abc".into(),
            ..pin()
        },
        Source {
            last_modified: None,
            ..pin()
        },
        Source {
            last_modified: Some(u64::MAX),
            ..pin()
        },
        Source {
            rev_count: Some(3),
            ..pin()
        },
        Source {
            dir: Some("sub".into()),
            ..pin()
        },
        Source {
            nar_hash: archive(&[("different", "file")]).hash,
            ..pin()
        },
    ] {
        assert!(
            FetchTree::from_trusted_pin(&invalid, &verified).is_err(),
            "{invalid:?}"
        );
    }
}

#[test]
fn extras_cannot_replace_or_shadow_a_lock_node_or_exceed_the_shared_limit() {
    let files = grammar();
    let archive_data = LargeSource::verify(&files.nar, HASH).unwrap();
    let pin = pin();
    let extra = || FetchTree::from_trusted_pin(&pin, &archive_data).unwrap();
    let lock = lock(json!({"tree":node(&files)}), json!({"data":"tree"}));
    let flake = r#"{
        inputs.data = { url = "github:example/grammars"; flake = false; };
        outputs = { self, data }: { packages.x86_64-linux.default =
            derivation { name = "no-fetch"; builder = "/ignore"; system = "x86_64-linux"; };
        };
    }"#;
    let root = archive(&[("flake.nix", flake), ("flake.lock", &lock)]);
    let verified = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let resolve = |inputs: &BTreeMap<String, &LargeSource<'_>>, trees: &[FetchTree<'_>]| {
        resolve_installable_at_with_sources(
            &lock,
            &verified,
            "",
            inputs,
            SYSTEM,
            Installable::Package("default"),
            SourceOptions {
                fetch_trees: trees,
                ..Default::default()
            },
        )
    };
    let inputs = BTreeMap::from([("tree".to_owned(), &archive_data)]);
    resolve(&inputs, &[]).unwrap();
    assert!(matches!(
        resolve(&BTreeMap::new(), &[extra()]),
        Err(Error::Inputs(_))
    ));
    assert!(matches!(
        resolve(&inputs, &[extra()]),
        Err(Error::InvalidPackage("duplicate GitHub fetchTree pin"))
    ));
    let request = format!("fetchTree {{ {REQUEST} }}");
    assert!(matches!(
        evaluate(&[extra(), extra()], &request),
        Err(Error::InvalidPackage("duplicate GitHub fetchTree pin"))
    ));
    // Requests ignore ASCII case in GitHub names, so another spelling of the
    // locked repository or of an extra tree overlaps it as well.
    let mut respelled = [pin.clone(), pin.clone()];
    respelled[0].owner = "Example".into();
    respelled[1].repo = "Grammars".into();
    for pin in &respelled {
        let other = || FetchTree::from_trusted_pin(pin, &archive_data).unwrap();
        for result in [
            resolve(&inputs, &[other()]).map(drop),
            evaluate(&[extra(), other()], &request).map(drop),
        ] {
            assert!(matches!(
                result,
                Err(Error::InvalidPackage("duplicate GitHub fetchTree pin"))
            ));
        }
    }
    // Another revision of the same repository is a tree of its own.
    let mut other_rev = respelled[0].clone();
    other_rev.rev = "1".repeat(40);
    let other = || FetchTree::from_trusted_pin(&other_rev, &archive_data).unwrap();
    resolve(&inputs, &[other()]).unwrap();
    // The request gets its own revision, also when the other one comes first.
    let closure = evaluate(&[other(), extra()], &request).unwrap();
    let derivation = &closure.derivations[&closure.drv_path].json;
    assert_eq!(derivation["env"]["commit"], REV);
    let many: Vec<_> = (0..512).map(|_| extra()).collect();
    assert!(matches!(evaluate(&many, &request), Err(Error::Limit)));
}
