use super::{Dirs, FakeCache, Node};
use jdix_nix_build::{BuildError, LocalFlake, PlanOptions};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::source::{LargeSource, nar_from_files};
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
          packages.SYSTEM.copy = app { copy = ./.; };
          packages.SYSTEM.repeated = app { copy = builtins.path { path = "${./.}"; }; };
          packages.SYSTEM.combined = app { root = self; copy = ./.; };
          packages.SYSTEM.named = app {
            copy = builtins.path { path = ./.; name = "named-root"; };
            again = builtins.path { path = "${./.}"; name = "named-again"; };
          };
          packages.SYSTEM.named-subpath = app {
            named = builtins.path { path = ./data; name = "named-data"; };
            unnamed = builtins.path { path = ./data; };
            file = builtins.path { path = ./data/keep; name = "kept-file"; };
            interpolatedRenamed = builtins.path { path = "${./data}"; name = "renamed-interp"; };
            interpolatedUnnamed = builtins.path { path = "${./data}"; };
            chained = builtins.path {
              path = builtins.path { path = ./data; name = "first-data"; };
              name = "second-data";
            };
          };
          packages.SYSTEM.subtree = app {
            directory = ./data;
            file = ./data/keep;
            unused = builtins.seq "${./flake.nix}" "";
          };
          packages.SYSTEM.copied-module = app (import "${./.}/local.nix");
          devShells.SYSTEM.default = app { root = self; copy = ./.; shellHook = "exit 42"; };
          devShells.SYSTEM.copy = app { copy = ./.; };
        };
    }"#
    .replace("SYSTEM", &system);
    let input = tempfile::tempdir().unwrap();
    let root = input.path();
    fs::write(root.join("flake.nix"), flake).unwrap();
    fs::write(
        root.join("local.nix"),
        "{ directory = ./data; file = ./data/keep; }",
    )
    .unwrap();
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
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 41".to_vec(), false))]),
        &[shell],
    );
    (snapshot, closure, cache)
}

#[test]
fn unfiltered_subpaths_are_staged_from_the_immutable_snapshot() {
    assert_subpaths_are_staged("subtree");
}

#[test]
fn subpaths_in_modules_imported_through_a_copied_root_are_staged() {
    assert_subpaths_are_staged("copied-module");
}

fn assert_subpaths_are_staged(package: &str) {
    let (snapshot, closure, cache) = resolve(package);
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let directory = env["directory"].as_str().unwrap();
    let file = env["file"].as_str().unwrap();
    // The filtered source and the two declared copies are the only archives.
    assert_eq!(closure.generated_sources.len(), 3);
    let dirs = Dirs::new();
    let plan = snapshot
        .plan(
            &closure,
            Some("out"),
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
    let object = |path| plan.objects().find(|o| o.store_path == path).unwrap();
    assert_eq!(
        fs::read(object(directory).path.join("drop")).unwrap(),
        b"excluded"
    );
    assert_eq!(fs::read(&object(file).path).unwrap(), b"captured");
    assert!(!cache.requested(directory));
    assert!(!cache.requested(file));
}

#[test]
fn planning_uses_only_referenced_snapshot_and_filtered_sources() {
    for package in ["default", "both", "copy", "combined", "repeated"] {
        let (snapshot, closure, cache) = resolve(package);
        let root = LargeSource::verify(snapshot.try_nar().unwrap(), snapshot.nar_hash())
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
                None,
                &cache.client(),
                dirs.build_dirs(),
                PlanOptions::new(),
                |key| cache.fetch(key),
            )
            .unwrap();
        assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
        let filtered = plan.objects().find(|o| o.store_path == src).unwrap();
        assert_eq!(fs::read(filtered.path.join("keep")).unwrap(), b"captured");
        assert!(!filtered.path.join("drop").exists());
        assert_eq!(
            plan.objects().any(|o| o.store_path == root),
            matches!(package, "both" | "combined")
        );
        let copies = matches!(package, "copy" | "combined" | "repeated");
        if copies {
            let copy = closure.derivations[&closure.drv_path].json["env"]["copy"]
                .as_str()
                .unwrap();
            assert_ne!(copy, root);
            if package == "repeated" {
                let (_, previous) = super::base(copy).split_once('-').unwrap();
                let first = format!("/nix/store/{previous}");
                assert_ne!(first, root);
                assert!(!closure.sources.contains(&first));
                assert!(!cache.requested(&first));
                assert!(!dirs.store.join(previous).exists());
            }
            assert!(!cache.requested(copy));
            let object = plan.objects().find(|o| o.store_path == copy).unwrap();
            assert_eq!(
                fs::read(object.path.join("data/drop")).unwrap(),
                b"excluded"
            );
        }
        // Only the shell, stdenv and filtered data are always needed.
        let roots = usize::from(copies) + usize::from(matches!(package, "both" | "combined"));
        assert_eq!(plan.objects().count(), 3 + roots);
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
        None,
        &cache.client(),
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    );
    assert!(matches!(plan, Err(BuildError::Invalid(m)) if m.contains(&path)));
    assert!(!cache.requested(&path));
    assert!(!dirs.store.join(super::base(&path)).exists());
}

#[test]
fn shell_receipt_rechecks_signed_inputs_and_local_sources_offline() {
    use jdix_nix_build::{DevShellReceipt, Installable};
    use std::os::unix::fs::PermissionsExt;

    let (snapshot, package, cache) = resolve("both");
    let inputs = snapshot.fetch::<io::Empty>(|_| panic!()).unwrap();
    let mut shell = snapshot
        .installable_closure(
            &inputs,
            &format!("{}-linux", std::env::consts::ARCH),
            Installable::DevShell(None),
        )
        .unwrap();
    let dirs = Dirs::new();
    let client = cache.client();
    let (plan, receipt) = snapshot
        .dev_shell_recorded(&shell, &client, &dirs.store, |key| cache.fetch(key))
        .unwrap();
    assert_eq!(plan.shell_hook(), Some("exit 42"));
    let json = serde_json::to_value(receipt).unwrap();
    assert_eq!(json["drv_path"], shell.drv_path);
    assert_eq!(json["narinfos"].as_object().unwrap().len(), 2);
    let receipt: DevShellReceipt = serde_json::from_value(json.clone()).unwrap();
    let replay =
        |r: &DevShellReceipt, c: &FlakeClosure| r.replay(&snapshot, c, &client, &dirs.store);
    assert_eq!(
        replay(&receipt, &shell).unwrap().shell_hook(),
        Some("exit 42")
    );
    let env = &shell.derivations[&shell.drv_path].json["env"];
    for key in ["root", "copy", "src"] {
        let path = env[key].as_str().unwrap();
        assert!(!cache.requested(path));
        assert!(dirs.store.join(super::base(path)).exists());
    }
    assert!(
        matches!(replay(&receipt, &package), Err(BuildError::Invalid(m)) if m.contains("selected development shell"))
    );
    assert!(
        receipt
            .replay(&snapshot, &shell, &client, &Dirs::new().store)
            .is_err()
    );
    assert!(
        receipt
            .replay(&snapshot, &shell, &super::Client::default(), &dirs.store)
            .is_err()
    );
    let stdenv = env["stdenv"].as_str().unwrap();
    let key = super::narinfo_key(stdenv);
    let mut missing = json.clone();
    missing["narinfos"].as_object_mut().unwrap().remove(&key);
    let mut extra = json.clone();
    extra["narinfos"]["extra.narinfo"] = json["narinfos"][&key].clone();
    let mut forged = json.clone();
    forged["narinfos"][&key] = json["narinfos"][&key]
        .as_str()
        .unwrap()
        .replace("Sig: test:", "Sig: forged:")
        .into();
    for bad in [missing, extra, forged] {
        assert!(replay(&serde_json::from_value(bad).unwrap(), &shell).is_err());
    }
    let setup = dirs.store.join(super::base(stdenv)).join("setup");
    let path = env["src"].as_str().unwrap();
    shell.generated_sources.get_mut(path).unwrap().push(0);
    assert!(matches!(replay(&receipt, &shell), Err(BuildError::Invalid(m)) if m.contains(path)));
    shell.generated_sources.get_mut(path).unwrap().pop();
    replay(&receipt, &shell).unwrap();

    let mode = fs::metadata(&setup).unwrap().permissions();
    fs::set_permissions(&setup, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&setup, b"exit 42").unwrap();
    fs::set_permissions(&setup, mode).unwrap();
    assert!(replay(&receipt, &shell).is_err());
}

#[test]
fn copied_root_requires_the_original_snapshot_and_preserves_supplied_bytes() {
    use jdix_nix_build::Installable;

    let (snapshot, _, cache) = resolve("copy");
    let inputs = snapshot.fetch::<io::Empty>(|_| panic!()).unwrap();
    let mut shell = snapshot
        .installable_closure(
            &inputs,
            &format!("{}-linux", std::env::consts::ARCH),
            Installable::DevShell(Some("copy")),
        )
        .unwrap();
    let copy = shell.derivations[&shell.drv_path].json["env"]["copy"]
        .as_str()
        .unwrap()
        .to_owned();
    let stage = |flake: &LocalFlake, shell: &FlakeClosure| {
        flake.dev_shell_recorded(shell, &cache.client(), &Dirs::new().store, |key| {
            cache.fetch(key)
        })
    };
    // A conflicting generated NAR must fail verification even if the
    // unchanged root snapshot would have satisfied the same path.
    shell
        .generated_sources
        .insert(copy.clone(), b"changed".to_vec());
    assert!(matches!(stage(&snapshot, &shell), Err(BuildError::Invalid(m)) if m.contains(&copy)));
    assert!(!cache.requested(&copy));
    shell.generated_sources.remove(&copy);

    let changed = tempfile::tempdir().unwrap();
    fs::write(changed.path().join("flake.nix"), "{}").unwrap();
    let other = LocalFlake::snapshot(changed.path(), |_| true).unwrap();
    assert!(matches!(stage(&other, &shell), Err(BuildError::Unsupported(m)) if m.contains(&copy)));
    assert!(cache.requested(&copy));
}

#[test]
fn whole_copies_of_the_root_under_any_name_are_staged() {
    // nix-direnv uses `builtins.path { path = ./.; name = pname; }`.
    let (snapshot, closure, cache) = resolve("named");
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let copy = env["copy"].as_str().unwrap();
    let again = env["again"].as_str().unwrap();
    assert!(copy.ends_with("-named-root") && again.ends_with("-named-again"));
    assert!(!closure.generated_sources.contains_key(copy));
    assert!(!closure.generated_sources.contains_key(again));
    let dirs = Dirs::new();
    let plan = snapshot
        .plan(
            &closure,
            None,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
    let object = |path| plan.objects().find(|o| o.store_path == path).unwrap();
    assert_eq!(
        fs::read(object(copy).path.join("data/drop")).unwrap(),
        b"excluded"
    );
    assert_eq!(
        fs::read(object(again).path.join("data/keep")).unwrap(),
        b"captured"
    );
    assert!(!cache.requested(copy));
    assert!(!cache.requested(again));
}

#[test]
fn subpath_copies_via_builtins_path_are_exported_and_staged() {
    let (snapshot, closure, cache) = resolve("named-subpath");
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let named = env["named"].as_str().unwrap();
    let unnamed = env["unnamed"].as_str().unwrap();
    let file = env["file"].as_str().unwrap();
    let interp_renamed = env["interpolatedRenamed"].as_str().unwrap();
    let interp_unnamed = env["interpolatedUnnamed"].as_str().unwrap();
    let chained = env["chained"].as_str().unwrap();
    assert!(named.ends_with("-named-data"));
    assert!(unnamed.ends_with("-data"));
    assert!(file.ends_with("-kept-file"));
    assert!(interp_renamed.ends_with("-renamed-interp"));
    assert!(interp_unnamed.ends_with("-data"));
    assert!(chained.ends_with("-second-data"));
    for path in [
        named,
        unnamed,
        file,
        interp_renamed,
        interp_unnamed,
        chained,
    ] {
        assert!(closure.generated_sources.contains_key(path), "{path}");
    }
    let dirs = Dirs::new();
    let plan = snapshot
        .plan(
            &closure,
            None,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(plan.builds(), [closure.drv_path.as_str()]);
    let object = |path| plan.objects().find(|o| o.store_path == path).unwrap();
    assert_eq!(
        fs::read(object(named).path.join("keep")).unwrap(),
        b"captured"
    );
    assert_eq!(
        fs::read(object(unnamed).path.join("drop")).unwrap(),
        b"excluded"
    );
    assert_eq!(fs::read(&object(file).path).unwrap(), b"captured");
    for path in [interp_renamed, interp_unnamed, chained] {
        assert_eq!(
            fs::read(object(path).path.join("keep")).unwrap(),
            b"captured"
        );
    }
    for path in [
        named,
        unnamed,
        file,
        interp_renamed,
        interp_unnamed,
        chained,
    ] {
        assert!(!cache.requested(path), "{path}");
    }
}
