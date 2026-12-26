use super::{Dirs, FakeCache, Node};
use jdix_nix_build::{ClosureOptions, ClosurePlan, Installable, LocalFlake, ShallowGitSources};
use jdix_nix_eval::locked_inputs::{FetchPin, Location};
use jdix_nix_eval::verified::{SourceOptions, resolve_installable_at_with_sources};
use jdix_store::source::{nar_from_files, nar_hash};
use std::{collections::BTreeMap, fs, io};

fn grammar(name: &str) -> (FetchPin, Vec<u8>) {
    let nar = nar_from_files([("language", name.as_bytes(), false)]).unwrap();
    let pin = FetchPin {
        location: Location::Git {
            url: format!("https://codeberg.org/example/{name}"),
            rev: "1".repeat(40),
            shallow: true,
            submodules: false,
            last_modified: Some(1700000000),
            rev_count: None,
        },
        nar_hash: nar_hash(&nar),
    };
    (pin, nar)
}

#[test]
fn stage_only_requested_git_trees_alongside_local_and_generated_sources() {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        src = builtins.fetchTree {
          type = "git"; url = "https://codeberg.org/example/grammar";
          rev = "1111111111111111111111111111111111111111";
          ref = "HEAD"; shallow = true;
        };
      in { packages.SYSTEM.default = derivation {
        name = builtins.readFile "${src}/language";
        inherit system stdenv src;
        builder = shell;
        copy = builtins.path { path = src; };
        renamed = builtins.path { path = src; name = "parser"; };
        root = self;
        file = ./data;
      }; };
    }"#
    .replace("SYSTEM", &system);
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flake.nix"), flake).unwrap();
    fs::write(root.path().join("data"), "generated").unwrap();
    let snapshot = LocalFlake::snapshot(root.path(), |_| true).unwrap();
    root.close().unwrap();
    let inputs = snapshot
        .fetch::<io::Empty>(|_| panic!("unexpected download"))
        .unwrap();
    assert!(snapshot.closure(&inputs, &system, "default").is_err());
    let (pin, nar) = grammar("grammar");
    let (unused, other) = grammar("unused");
    let extras = ShallowGitSources::from_trusted_pins(&[(&unused, &other), (&pin, &nar)]).unwrap();
    let resolved = resolve_installable_at_with_sources(
        inputs.lock(),
        &snapshot.source().unwrap(),
        "",
        &BTreeMap::new(),
        &system,
        Installable::Package("default"),
        SourceOptions {
            fetch_trees: &extras.fetch_trees().unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    let closure = resolved.closure;
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let src = env["src"].as_str().unwrap();
    let sources = extras.plan_sources(&snapshot, &closure).unwrap();
    let copies = [
        src,
        env["copy"].as_str().unwrap(),
        env["renamed"].as_str().unwrap(),
    ];
    for path in copies {
        assert_eq!(sources.get(path), Some(&nar.as_slice()), "missing {path}");
    }
    assert_eq!(sources.len(), 5);
    assert_eq!(
        sources[env["root"].as_str().unwrap()],
        snapshot.try_nar().unwrap()
    );
    let file = env["file"].as_str().unwrap();
    assert_eq!(sources[file], closure.generated_sources[file]);

    let shell = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(b"not a program".to_vec(), true))]);
    cache.add(shell, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[shell]);
    let dirs = Dirs::new();
    let plan = ClosurePlan::new(
        &closure,
        None,
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_sources(&sources),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
    for path in copies {
        let staged = plan.objects().find(|o| o.store_path == path).unwrap();
        assert_eq!(fs::read(staged.path.join("language")).unwrap(), b"grammar");
        assert!(!cache.requested(path));
    }

    let path = src.to_owned();
    let mut conflicting = closure;
    conflicting
        .generated_sources
        .insert(path, b"different".to_vec());
    assert!(extras.plan_sources(&snapshot, &conflicting).is_err());
}

#[test]
fn refuse_wrong_archives_conflicting_metadata_and_oversized_grants() {
    let (pin, nar) = grammar("grammar");
    let (_, other) = grammar("other");
    assert!(ShallowGitSources::from_trusted_pins(&[(&pin, &other)]).is_err());
    let mut stale = pin.clone();
    let Location::Git { last_modified, .. } = &mut stale.location else {
        unreachable!()
    };
    *last_modified = Some(42);
    assert!(ShallowGitSources::from_trusted_pins(&[(&pin, &nar), (&stale, &nar)]).is_err());
    stale.location = Location::Tarball {
        url: "https://example.invalid/source".into(),
    };
    assert!(ShallowGitSources::from_trusted_pins(&[(&stale, &nar)]).is_err());
    let oversized = |n, bytes: &[u8]| {
        let inputs = vec![(&pin, bytes); n];
        assert!(matches!(
            ShallowGitSources::from_trusted_pins(&inputs),
            Err(jdix_nix_build::BuildError::Invalid(s)) if s.contains("exceed input limits")
        ));
    };
    oversized(512, &nar);
    let chunk = 4 << 20;
    let over_nar = jdix_store::source::LargeSource::MAX_NAR / chunk + 1;
    assert!(over_nar <= 511);
    oversized(over_nar, &vec![0; chunk]);
}

#[test]
fn renamed_whole_trees_share_a_staging_budget() {
    use jdix_nix_eval::verified::FlakeClosure;
    use jdix_store::source::LargeSource;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let (mut pin, _) = grammar("grammar");
    let nar = nar_from_files([("data", vec![0; 1 << 20].as_slice(), false)]).unwrap();
    pin.nar_hash = nar_hash(&nar);
    let index = LargeSource::verify(&nar, &pin.nar_hash).unwrap();
    let extras = ShallowGitSources::from_trusted_pins(&[(&pin, &nar)]).unwrap();
    // Copies of a 1 MiB file exceed LargeSource::MAX_NAR once NAR framing is included.
    let limit_mib = LargeSource::MAX_NAR / (1 << 20);
    let path = |n| {
        index
            .named_path_metered("", &format!("copy-{n}"), |_| Ok(()))
            .unwrap()
    };
    let mut closure = FlakeClosure {
        attribute: "default".into(),
        drv_path: String::new(),
        output_name: None,
        derivations: BTreeMap::new(),
        sources: (0..limit_mib - 1).map(path).collect(),
        generated_sources: BTreeMap::new(),
        generated_texts: BTreeMap::new(),
        generated_text_references: BTreeMap::new(),
        source_derivations: BTreeMap::new(),
        imported_outputs: Default::default(),
    };
    assert_eq!(
        extras.plan_sources(&root, &closure).unwrap().len(),
        limit_mib - 1
    );
    closure.sources.insert(path(limit_mib - 1));
    assert!(extras.plan_sources(&root, &closure).is_err());
}

#[path = "shallow/recorded.rs"]
mod recorded;
