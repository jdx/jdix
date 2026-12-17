use super::{Dirs, FakeCache, Node};
use mise_pkg_nix_build::{BuildError, LocalFlake};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::source::{LargeSource, nar_from_files};
use std::{fs, io};

fn resolve(package: &str) -> (LocalFlake, FlakeClosure, FakeCache) {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
          src = builtins.path {
            name = "selected-files";
            path = ./data;
            filter = path: kind: builtins.baseNameOf path == "keep";
          };
          app = extra: derivation ({
            name = "app";
            inherit system stdenv src;
            builder = shell;
          } // extra);
        in {
          packages.SYSTEM.default = app {};
          packages.SYSTEM.both = app { root = self; };
        };
    }"#
    .replace("SYSTEM", &system);
    let input = tempfile::tempdir().unwrap();
    let root = input.path();
    fs::write(root.join("flake.nix"), flake).unwrap();
    fs::create_dir(root.join("data")).unwrap();
    fs::write(root.join("data/keep"), b"captured").unwrap();
    fs::write(root.join("data/drop"), b"excluded").unwrap();
    let snapshot = LocalFlake::snapshot(root, |_| true).unwrap();
    input.close().unwrap();
    let inputs = snapshot
        .fetch::<io::Empty>(|_| panic!("unexpected input fetch"))
        .unwrap();
    let closure = snapshot.closure(&inputs, &system, package).unwrap();
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let shell = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(b"not a program".to_vec(), true))]);
    cache.add(shell, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[shell]);
    (snapshot, closure, cache)
}

#[test]
fn planning_uses_only_referenced_snapshot_and_filtered_sources() {
    for package in ["default", "both"] {
        let (snapshot, closure, cache) = resolve(package);
        let root = LargeSource::verify(snapshot.nar(), snapshot.nar_hash())
            .unwrap()
            .source_path()
            .unwrap();
        let src = closure.derivations[&closure.drv_path].json["env"]["src"]
            .as_str()
            .unwrap();
        assert!(src.ends_with("-selected-files"));
        assert_eq!(
            closure.generated_sources[src],
            nar_from_files([("keep", b"captured".as_slice(), false)]).unwrap()
        );
        let dirs = Dirs::new();
        let plan = snapshot
            .plan(
                &closure,
                "out",
                &cache.client(),
                &dirs.store,
                &dirs.builds,
                |key| cache.fetch(key),
            )
            .unwrap();
        assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
        let filtered = plan.objects().find(|o| o.store_path == src).unwrap();
        assert_eq!(fs::read(filtered.path.join("keep")).unwrap(), b"captured");
        assert!(!filtered.path.join("drop").exists());
        assert_eq!(
            plan.objects().any(|o| o.store_path == root),
            package == "both"
        );
        assert!(!cache.requested(src));
        assert!(!cache.requested(&root));
        assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    }
}

#[test]
fn generated_bytes_are_reverified_without_cache_fallback() {
    let (snapshot, mut closure, mut cache) = resolve("default");
    let (path, nar) = closure.generated_sources.first_key_value().unwrap();
    let path = path.clone();
    cache.add_nar(&path, nar.clone(), &[]);
    closure.generated_sources.get_mut(&path).unwrap().push(0);
    let dirs = Dirs::new();
    let plan = snapshot.plan(
        &closure,
        "out",
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        |key| cache.fetch(key),
    );
    assert!(matches!(plan, Err(BuildError::Invalid(m)) if m.contains(&path)));
    assert!(!cache.requested(&path));
    assert!(!dirs.store.join(super::base(&path)).exists());
}
