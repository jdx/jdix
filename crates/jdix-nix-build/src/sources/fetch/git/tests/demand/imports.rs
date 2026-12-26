use super::{Cache, REPO, expected_nar, fixture, grant, pack, sri};
use crate::{
    BuildError, EvaluationStep, Installable, LocalFlake, ShallowGitPolicy, ShallowGitSources,
};
use jdix_store::source::{SourceSnapshot, nar_from_files};
use std::{fs, io};

const SYSTEM: &str = "x86_64-linux";
const AFTER: &str = "https://gitlab.com/example/second";
const SELECT: Installable<'static> = Installable::Package("default");

fn get(url: &str) -> String {
    format!(
        r#"(builtins.fetchTree {{ type = "git"; url = "{url}"; rev = "{}"; ref = "HEAD"; shallow = true; }})"#,
        hex::encode(fixture().rev)
    )
}

fn root(before: bool) -> LocalFlake {
    nested(before, "import producer")
}

fn nested(before: bool, selection: &str) -> LocalFlake {
    let dir = tempfile::tempdir().unwrap();
    let rev = "a".repeat(40);
    fs::create_dir(dir.path().join("nested")).unwrap();
    fs::write(dir.path().join("identity"), &rev).unwrap();
    let flake = r#"{
        outputs = { self }: let
            mk = args: derivation ({ system = "x86_64-linux"; builder = "/never"; } // args);
            producer = mk { name = "generator"; BEFORE };
        in { packages.x86_64-linux.default = assert self.rev == builtins.readFile ../identity; mk { name = SELECTION; }; };
    }"#
    .replace("SELECTION",selection)
    .replace(
        "BEFORE",
        &if before {
            format!("src = {};", get(REPO))
        } else {
            String::new()
        },
    );
    fs::write(dir.path().join("nested/flake.nix"), flake).unwrap();
    LocalFlake::snapshot_at(dir.path(), "nested", |_| true)
        .unwrap()
        .with_git_revision(&rev, 1234, None)
        .unwrap()
}

fn generated() -> SourceSnapshot {
    snapshot(format!("{}.shortRev", get(AFTER)))
}
fn snapshot(file: String) -> SourceSnapshot {
    let dir = tempfile::tempdir().unwrap();
    let expected = nar_from_files([("default.nix", file.as_bytes(), false)]).unwrap();
    fs::write(dir.path().join("default.nix"), file).unwrap();
    let output = SourceSnapshot::capture_output(dir.path()).unwrap();
    assert_eq!(output.nar_hash(), sri(&expected));
    output
}

fn packs() -> Cache {
    let f = fixture();
    let cache = Cache::default();
    cache
        .bytes
        .replace(Some(pack(&f.repo, &f.repo.snapshot(f.rev), true)));
    cache
}

#[test]
fn git_demands_before_and_after_an_import_share_the_same_local_selection() {
    for before in [false, true] {
        let root = root(before);
        let inputs = root
            .fetch::<io::Empty>(|_| panic!("unexpected fetch"))
            .unwrap();
        let cache = packs();
        let pins = [grant(REPO), grant(AFTER)];
        let nar = expected_nar();
        let extra = ShallowGitSources::from_trusted_pins(&[(&pins[0], &nar)]).unwrap();
        let EvaluationStep::NeedsOutput {
            producer: approved, ..
        } = root
            .plan_evaluation(&inputs, SYSTEM, SELECT, &extra.fetch_trees().unwrap(), &[])
            .unwrap()
        else {
            panic!("expected generated output")
        };
        let mut calls = 0;
        let answer = root
            .resolve_with_sources_trusted(
                &inputs,
                SYSTEM,
                SELECT,
                ShallowGitPolicy {
                    root_nar_hash: root.nar_hash(),
                    grants: &pins,
                    cache: &cache,
                },
                |_| -> io::Result<io::Empty> { panic!("network") },
                |producer, trees| {
                    assert_eq!(producer.drv_path, approved.drv_path);
                    assert_eq!(producer.output_name.as_deref(), Some("out"));
                    assert_eq!(cache.opens.get(), usize::from(before));
                    let sources = trees.plan_sources(&root, producer)?;
                    assert_eq!(sources.values().any(|n| **n == nar), before);
                    calls += 1;
                    Ok((approved.outputs()["out"].clone(), generated()))
                },
            )
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(cache.opens.get(), 1 + usize::from(before));
        assert_eq!(
            answer.pins().collect::<Vec<_>>(),
            pins[usize::from(!before)..].iter().collect::<Vec<_>>()
        );
        let rev = hex::encode(fixture().rev);
        assert!(
            answer
                .resolved
                .closure
                .drv_path
                .ends_with(&format!("-{}.drv", &rev[..7]))
        );
    }
}

#[test]
fn no_grant_is_inferred_from_a_producer_or_its_generated_expression() {
    for before in [false, true] {
        let root = root(before);
        let inputs = root
            .fetch::<io::Empty>(|_| panic!("unexpected fetch"))
            .unwrap();
        let cache = packs();
        let mut calls = 0;
        let result = root.resolve_with_sources_trusted(
            &inputs,
            SYSTEM,
            SELECT,
            ShallowGitPolicy {
                root_nar_hash: root.nar_hash(),
                grants: &[],
                cache: &cache,
            },
            |_| -> io::Result<io::Empty> { panic!("network") },
            |producer, _| {
                calls += 1;
                Ok((producer.outputs()["out"].clone(), generated()))
            },
        );
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("matching verified Git input")
        );
        assert_eq!(calls, usize::from(!before));
        assert_eq!(cache.opens.get(), 0);
    }
}

#[test]
fn verified_pack_does_not_authorize_a_generated_import() {
    let root = root(true);
    let inputs = root
        .fetch::<io::Empty>(|_| panic!("unexpected fetch"))
        .unwrap();
    let cache = packs();
    let result = root.resolve_with_sources_trusted(
        &inputs,
        SYSTEM,
        SELECT,
        ShallowGitPolicy {
            root_nar_hash: root.nar_hash(),
            grants: &[grant(REPO), grant(AFTER)],
            cache: &cache,
        },
        |_| -> io::Result<io::Empty> { panic!("network") },
        |_, _| Err(BuildError::Unsupported("refused".into())),
    );
    assert!(matches!(result,Err(BuildError::Unsupported(s)) if s=="refused"));
    assert_eq!(cache.opens.get(), 1);
}

#[test]
fn git_retry_does_not_reset_the_import_budget() {
    let limit = crate::sources::MAX_IMPORTED_OUTPUTS;
    let expr = format!(
        "let go = n: name: if n == 0 then name else go (n - 1) (import (mk {{ inherit name; }})); in go {limit} (import producer)"
    );
    let root = nested(false, &expr);
    let inputs = root
        .fetch::<io::Empty>(|_| panic!("unexpected fetch"))
        .unwrap();
    let cache = packs();
    let mut calls = 0;
    let result = root.resolve_with_sources_trusted(
        &inputs,
        SYSTEM,
        SELECT,
        ShallowGitPolicy {
            root_nar_hash: root.nar_hash(),
            grants: &[grant(AFTER)],
            cache: &cache,
        },
        |_| -> io::Result<io::Empty> { panic!("network") },
        |producer, _| {
            calls += 1;
            assert!(calls <= limit);
            let bytes = if calls == limit {
                generated()
            } else {
                snapshot(format!(r#""step-{calls}""#))
            };
            Ok((producer.outputs()["out"].clone(), bytes))
        },
    );
    let err = result.err().unwrap().to_string();
    assert!(err.contains("import from derivation limit"), "{err}");
    assert_eq!(cache.opens.get(), 1);
    assert_eq!(calls, limit);
}

#[test]
fn local_profile_survives_git_and_generated_source_retries() {
    let root = nested(
        true,
        "let go = n: if n == 0 then true else go (n - 1); in assert go 1100; import producer",
    );
    let inputs = root
        .fetch::<io::Empty>(|_| panic!("unexpected fetch"))
        .unwrap();
    let cache = packs();
    let pins = [grant(REPO), grant(AFTER)];
    let resolve = |root: &LocalFlake| {
        root.resolve_with_sources_trusted(
            &inputs,
            SYSTEM,
            SELECT,
            ShallowGitPolicy {
                root_nar_hash: root.nar_hash(),
                grants: &pins,
                cache: &cache,
            },
            |_| -> io::Result<io::Empty> { panic!("network") },
            |producer, _| Ok((producer.outputs()["out"].clone(), generated())),
        )
    };
    assert!(
        matches!(resolve(&root), Err(BuildError::Invalid(message)) if message.contains("evaluator limits"))
    );
    assert_eq!(cache.opens.get(), 0);
    let root = root.with_closure_profile(crate::ClosureProfile::Nixpkgs);
    let result = resolve(&root).unwrap();
    assert_eq!(cache.opens.get(), 2);
    assert_eq!(
        result.pins().collect::<Vec<_>>(),
        pins.iter().collect::<Vec<_>>()
    );
}
