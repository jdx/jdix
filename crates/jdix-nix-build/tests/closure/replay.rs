use super::{Dirs, FakeCache, Node, base};
use jdix_nix_build::{BuildDirs, BuildError, LocalBuildReceipt, LocalFlake, Origin, PlanOptions};
use jdix_nix_eval::verified::FlakeClosure;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::{fs, io, process::Command};

pub(super) fn package(message: &str) -> (LocalFlake, FlakeClosure) {
    let system = format!("{}-{}", std::env::consts::ARCH, super::OS);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/unused"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
          manual = derivation {
            name = "manual"; inherit system stdenv;
            src = ./.;
            builder = shell;
            args = [ "-ec" ''
              IFS= read -r text < "$src/message"
              echo "Hello $text! $src" > "$out"
            '' ];
          };
        in {
          packages.SYSTEM.default = derivation {
            name = "greet"; inherit system stdenv manual;
            builder = shell;
            args = [ "-ec" ''echo "$manual $builder" > "$out"'' ];
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    fs::write(dir.path().join("message"), message).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let inputs = root.fetch::<io::Empty>(|_| panic!()).unwrap();
    let closure = root.closure(&inputs, &system, "default").unwrap();
    (root, closure)
}

fn cache(closure: &FlakeClosure, shell: Vec<u8>) -> FakeCache {
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    cache.add(boot, Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[boot]);
    cache
}

#[test]
fn only_definite_misses_can_be_recorded() {
    let (root, closure) = package("world\n");
    let mut cache = cache(&closure, b"not executed".to_vec());
    let dirs = Dirs::new();
    let client = cache.client();
    let result = root.plan_recorded(
        &closure,
        "out",
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |_| Err::<io::Empty, _>(io::ErrorKind::TimedOut.into()),
    );
    assert!(matches!(result, Err(BuildError::Fetch { .. })));
    let record = |c: &FakeCache| {
        root.plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| c.fetch(key),
        )
    };
    assert_eq!(record(&cache).unwrap().plan().builds().len(), 2);
    let mut inconsistent = closure.clone();
    inconsistent
        .derivations
        .get_mut(&closure.drv_path)
        .unwrap()
        .outputs
        .insert("out".into(), super::OUT.into());
    let changed = root.plan_recorded(
        &inconsistent,
        "out",
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    );
    assert!(matches!(changed, Err(BuildError::Invalid(reason)) if reason.contains("inconsistent")));
    cache.add(&closure.outputs()["out"], Node::File(vec![], false), &[]);
    assert!(matches!(record(&cache), Err(BuildError::Unsupported(_))));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn planning_reserves_space_for_the_complete_encoded_receipt() {
    let (root, mut closure) = package("world\n");
    let cache = cache(&closure, b"not executed".to_vec());
    let dirs = Dirs::new();
    // A selection with a large label fits the raw budget, but the signed
    // inputs, JSON escaping and local records must fit alongside it.
    closure.attribute = "x".repeat(16 * 1024 * 1024 - 4096) + &"\n".repeat(1800);
    let result = root.plan_recorded(
        &closure,
        "out",
        &cache.client(),
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    );
    assert!(matches!(result, Err(BuildError::Invalid(reason)) if reason.contains("too large")));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn fresh_process() {
    let (root, closure) = package("world\n");
    if let Some(pin) = std::env::var_os("MISE_PKG_TEST_REPLAY_PIN") {
        // The parent passes only its independent digest. No cache bodies,
        // builder shell location or inherited environment are available.
        let pin = hex::decode(pin.as_encoded_bytes())
            .unwrap()
            .try_into()
            .unwrap();
        let dir = std::env::current_dir().unwrap();
        let receipt = LocalBuildReceipt::open(&dir.join("receipt"), pin).unwrap();
        let client = FakeCache::new().client();
        let dest = dir.join("again");
        let store = dir.join("store");
        let builds = dir.join("builds");
        let replay = |source: &LocalFlake, graph: &FlakeClosure, client: &super::Client| {
            receipt.replay(
                source,
                (graph, "out"),
                client,
                BuildDirs::new(&store, &builds),
                PlanOptions::new(),
                (&dest, &dest),
            )
        };
        assert!(replay(&package("changed\n").0, &closure, &client).is_err());
        assert!(replay(&root, &closure, &super::Client::default()).is_err());
        let mut changed = closure.clone();
        changed.derivations.remove(&closure.drv_path);
        assert!(replay(&root, &changed, &client).is_err());
        let mut changed = closure.clone();
        changed.derivations.get_mut(&closure.drv_path).unwrap().json["args"][1] = "exit 12".into();
        assert!(replay(&root, &changed, &client).is_err());
        assert_eq!(dest.read_dir().unwrap().count(), 0);
        let report = replay(&root, &closure, &client).unwrap();
        assert_eq!(report.built.len(), 2);
        assert_eq!(
            report
                .origins
                .values()
                .filter(|o| matches!(o, Origin::Built { .. }))
                .count(),
            2
        );
        assert!(report.origins.values().any(|o| *o == Origin::LocalSource));
        assert!(report.origins.values().any(|o| *o == Origin::Cache));
        let objects = &report.relocation.objects;
        let manual = objects
            .iter()
            .find(|o| o.source.store_path == report.built[0].store_path)
            .unwrap();
        assert!(
            fs::read_to_string(&manual.path)
                .unwrap()
                .starts_with("Hello world!")
        );
        assert!(
            fs::read_to_string(&objects[0].path)
                .unwrap()
                .contains(manual.path.to_str().unwrap())
        );
        fs::write(dir.join("verified"), b"ok").unwrap();
        return;
    }

    let shell = super::build_shell();
    let cache = cache(&closure, shell);
    let dirs = Dirs::new();
    let dir = dirs.store.parent().unwrap();
    let client = cache.client();
    let planned = root
        .plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(planned.plan().builds().len(), 2);
    let (first, receipt) = planned.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
    let pin = receipt.publish(&dir.join("receipt")).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir.join("again"))
        .unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--include-ignored", "--exact", "replay::fresh_process"])
        .env_clear()
        .env("MISE_PKG_TEST_REPLAY_PIN", hex::encode(pin))
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(dir.join("verified")).unwrap(), b"ok");
    let dest = dir.join("fresh");
    fs::DirBuilder::new().mode(0o700).create(&dest).unwrap();
    let replay = || {
        receipt.replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dest, &dest),
        )
    };
    // The build was made with another recipe than the one that it is replayed for.
    let mut other: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("receipt")).unwrap()).unwrap();
    other["built"][0]["recipe_id"] = other["built"][1]["recipe_id"].clone();
    fs::remove_file(dir.join("receipt")).unwrap();
    let result = super::earlier::open_receipt(&dirs, &other).replay(
        &root,
        (&closure, "out"),
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        (&dest, &dest),
    );
    assert!(matches!(result, Err(BuildError::Invalid(m)) if m == "changed local recipe"));
    let cached = dirs.store.join(base(&first.cached[0].store_path));
    // A missing signed object cannot fall back to a build or download.
    let moved = dirs.store.join("moved");
    jdix_core::sealed::rename(&cached, &moved).unwrap();
    assert!(replay().is_err());
    jdix_core::sealed::rename(&moved, &cached).unwrap();
    let local = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(&first.built[0].store_path)))
        .find(|p| p.is_file())
        .unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&local, b"changed").unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(replay(), Err(BuildError::Output(_))));
    assert_eq!(dest.read_dir().unwrap().count(), 0);
}

// Only Linux runs apps from a local package.
#[cfg(target_os = "linux")]
#[test]
fn a_fixed_file_receipt_does_not_authorize_an_app() {
    use super::{SRC_DRV, SRC_TEXT, src};
    let (root, _) = package("root\n");
    let mut closure = super::closure();
    closure.drv_path = SRC_DRV.into();
    let cache = FakeCache::new();
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root
        .plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |k| cache.fetch(k),
        )
        .unwrap();
    let (package, saved) = plan
        .realize_trusted_with_downloads(|_| Ok(SRC_TEXT))
        .unwrap();
    let app = jdix_nix_build::ResolvedInstallable {
        closure: closure.clone(),
        program: Some(src().into()),
        ignored_nix_config: Vec::new(),
    };
    assert!(package.sandboxed_app(&app).is_err());
    let restore = || {
        saved
            .restore_package(
                &root,
                &closure,
                "out",
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
            )
            .unwrap()
    };
    assert!(
        matches!(restore().sandboxed_app(&app), Err(BuildError::Invalid(reason)) if reason.contains("executable store file"))
    );
    let mut changed = app.clone();
    changed.closure.attribute.push_str(".other");
    assert!(
        matches!(restore().sandboxed_app(&changed), Err(BuildError::Invalid(reason)) if reason.contains("does not match"))
    );
    let mut ambiguous = app;
    ambiguous
        .closure
        .derivations
        .get_mut(SRC_DRV)
        .unwrap()
        .outputs
        .insert("other".into(), src().into());
    assert!(
        matches!(restore().sandboxed_app(&ambiguous), Err(BuildError::Invalid(reason)) if reason.contains("one named app output"))
    );
}

#[test]
fn fixed_root_requires_explicit_download_then_rechecks_both_hashes() {
    use super::{SRC_DRV, SRC_TEXT, SRC_URL, src};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;

    let (root, _) = package("root\n");
    let mut closure = super::closure();
    closure.drv_path = SRC_DRV.into();
    let cache = FakeCache::new();
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = || {
        root.plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap()
    };
    let planned = plan();
    assert_eq!(planned.plan().fetches(), [SRC_DRV]);
    assert!(planned.plan().builds().is_empty());
    assert!(matches!(
        planned.execute_trusted(&dirs.prefix, &dirs.prefix),
        Err(BuildError::Unsupported(_))
    ));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    let bad = plan().execute_trusted_with_downloads(
        |_| Ok(b"wrong".as_slice()),
        &dirs.prefix,
        &dirs.prefix,
    );
    assert!(matches!(bad, Err(BuildError::Fixed { .. })));
    let (first, receipt) = plan()
        .execute_trusted_with_downloads(
            |url| {
                assert_eq!(url, SRC_URL);
                Ok(SRC_TEXT)
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    let dir = dirs.builds.parent().unwrap();
    let path = dir.join("receipt");
    let pin = receipt.publish(&path).unwrap();
    let saved = LocalBuildReceipt::open(&path, pin).unwrap();
    let replay = |r: &LocalBuildReceipt, dst: &Dirs| {
        r.replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dst.prefix, &dst.prefix),
        )
    };
    let dst = Dirs::new();
    let next = replay(&saved, &dst).unwrap();
    assert_eq!(next.fetched, first.fetched);
    assert_eq!(next.origins[src()], Origin::Fetched);
    assert!(next.built.is_empty() && next.cached.is_empty());
    assert_eq!(
        fs::read(&next.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );
    // Supply a matching test pin to reach the checks past authentication.
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], 9);
    let mut downgraded = json.clone();
    downgraded["version"] = 8.into();
    downgraded["inputs"]["target"] = serde_json::json!({"Directory": "out"});
    let bytes = serde_json::to_vec(&downgraded).unwrap();
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        LocalBuildReceipt::open(&path, Sha256::digest(&bytes).into()),
        Err(BuildError::Unsupported(_))
    ));
    for field in ["drv", "store_path", "nar_hash"] {
        let mut changed = json.clone();
        changed["fetched"][0][field] = "wrong".into();
        let bytes = serde_json::to_vec(&changed).unwrap();
        fs::write(&path, &bytes).unwrap();
        let forged = LocalBuildReceipt::open(&path, Sha256::digest(&bytes).into()).unwrap();
        assert!(replay(&forged, &Dirs::new()).is_err());
    }
    let original = dirs
        .builds
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = original.join(base(src()));
    let other = dir.join("other");
    fs::rename(&original, &other).unwrap();
    assert!(replay(&saved, &Dirs::new()).is_err());
    symlink(&other, &original).unwrap();
    assert!(replay(&saved, &Dirs::new()).is_err());
    fs::remove_file(&original).unwrap();
    fs::rename(other, &original).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"tampered").unwrap();
    assert!(matches!(
        replay(&saved, &Dirs::new()),
        Err(BuildError::Fixed { .. })
    ));
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn mixed_downloads_replay() {
    use super::{BUILDER, BUSYBOX, ROOT_DRV, SRC_DRV, SRC_TEXT, SRC_URL, STDENV, src};
    let shell = super::build_shell();
    let mut cache = FakeCache::new();
    super::populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV]);
    let mut closure = super::with_second_source();
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["keep_src"] = "1".into();
    let (root, _) = package("mixed\n");
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = || {
        root.plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap()
    };
    let recorded = plan();
    assert_eq!(recorded.plan().builds().len(), 2);
    assert_eq!(recorded.plan().fetches(), [SRC_DRV]);
    assert!(matches!(
        recorded.execute_trusted(&dirs.prefix, &dirs.prefix),
        Err(BuildError::Unsupported(_))
    ));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    let upstream = super::Upstream::new(SRC_URL, SRC_TEXT);
    let (report, receipt) = plan()
        .execute_trusted_with_downloads(|url| upstream.get(url), &dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(upstream.requested(), [SRC_URL]);
    let dst = Dirs::new();
    let again = receipt
        .replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dst.prefix, &dst.prefix),
        )
        .unwrap();
    assert_eq!(again.origins[src()], Origin::Fetched);
    assert_eq!(report.origins, again.origins);
    assert_eq!(report.built, again.built);
    assert_eq!(report.fetched, again.fetched);
    assert_eq!(report.cached, again.cached);

    // The same graph can produce an import. Its download must survive replay
    // and the embedded path must keep its logical store spelling.
    let raw = Dirs::new();
    let plan = jdix_nix_build::RecordedPlan::for_source(
        &root,
        &closure,
        &client,
        raw.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    )
    .unwrap();
    let upstream = super::Upstream::new(SRC_URL, SRC_TEXT);
    let (snapshot, receipt) = plan
        .execute_source_trusted_with_downloads(|url| upstream.get(url))
        .unwrap();
    assert_eq!(upstream.requested(), [SRC_URL]);
    let replay = || {
        receipt.replay_source(
            &root,
            &closure,
            &client,
            raw.build_dirs(),
            PlanOptions::new(),
        )
    };
    let restored = replay().unwrap();
    assert_eq!(restored.nar(), snapshot.nar());
    assert_eq!(
        restored.index().unwrap().file("share/src-path").unwrap(),
        format!("{}\n", src()).as_bytes()
    );
    let download = raw
        .builds
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path().join(base(src())))
        .find(|path| path.is_file())
        .unwrap();
    fs::rename(download, raw.builds.join("removed")).unwrap();
    assert!(replay().is_err());
}

#[test]
fn recorded_dev_shell_with_whole_flake_input_tree_restores_offline() {
    use sha2::{Digest, Sha256};

    let f = super::flake_with_data_input(b"not executed");
    let client = f.cache.client();
    let dirs = Dirs::new();
    let recorded = f
        .root
        .plan_dev_shell_recorded(
            &f.dev_shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
            |key| f.cache.fetch(key),
        )
        .unwrap();
    assert!(!f.cache.requested(&f.data_path));
    assert!(recorded.plan().builds().is_empty());
    let (shell, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&f.dev_shell, |_| -> io::Result<io::Empty> {
            panic!("unexpected download")
        })
        .unwrap();
    assert!(shell.inputs().any(|o| o.store_path == f.data_path));

    let receipt_path = dirs.store.parent().unwrap().join("input-shell-receipt");
    let pin = receipt.publish(&receipt_path).unwrap();
    let receipt = LocalBuildReceipt::open(&receipt_path, pin).unwrap();

    // Restore fails closed if with_inputs is omitted or comes from another lock.
    assert!(
        receipt
            .restore_dev_shell(
                &f.root,
                &f.dev_shell,
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
            )
            .is_err()
    );
    let other_lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;
    let wrong_inputs = jdix_nix_build::FetchedSources::fetch(
        other_lock,
        Sha256::digest(other_lock).into(),
        |_| -> io::Result<io::Empty> { panic!() },
    )
    .unwrap();
    assert!(matches!(
        receipt.restore_dev_shell(
            &f.root,
            &f.dev_shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&wrong_inputs),
        ),
        Err(BuildError::Invalid(_))
    ));

    let restored = receipt
        .restore_dev_shell(
            &f.root,
            &f.dev_shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
        )
        .unwrap();
    assert!(restored.inputs().any(|o| o.store_path == f.data_path));
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn recorded_package_with_whole_flake_input_tree_builds_and_restores_offline() {
    let shell = super::build_shell();
    let f = super::flake_with_data_input(&shell);
    let client = f.cache.client();
    let dirs = Dirs::new();
    let recorded = f
        .root
        .plan_recorded(
            &f.package,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
            |key| f.cache.fetch(key),
        )
        .unwrap();
    assert!(!f.cache.requested(&f.data_path));
    let (report, receipt) = recorded
        .execute_trusted(&dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(report.origins[&f.data_path], Origin::LocalSource);
    let relocated_data = report
        .relocation
        .objects
        .iter()
        .find(|o| o.source.store_path == f.data_path)
        .unwrap();
    assert_eq!(
        fs::read_to_string(&report.relocation.objects[0].path).unwrap(),
        format!("from-flake-input {}\n", relocated_data.path.display())
    );

    let receipt_path = dirs.store.parent().unwrap().join("input-pkg-receipt");
    let pin = receipt.publish(&receipt_path).unwrap();
    let receipt = LocalBuildReceipt::open(&receipt_path, pin).unwrap();
    assert!(
        receipt
            .restore_package(
                &f.root,
                &f.package,
                "out",
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
            )
            .is_err()
    );

    let replay_dirs = Dirs::new();
    let replayed = receipt
        .replay(
            &f.root,
            (&f.package, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
            (&replay_dirs.prefix, &replay_dirs.prefix),
        )
        .unwrap();
    assert_eq!(replayed.origins[&f.data_path], Origin::LocalSource);
    let replayed_data = replayed
        .relocation
        .objects
        .iter()
        .find(|o| o.source.store_path == f.data_path)
        .unwrap();
    assert_eq!(
        fs::read_to_string(&replayed.relocation.objects[0].path).unwrap(),
        format!("from-flake-input {}\n", replayed_data.path.display())
    );
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[path = "replay/app.rs"]
mod app;

#[derive(Default)]
struct Archives(std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>);

impl jdix_nix_build::SourceCache for Archives {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        let nar = self.0.borrow().get(hash).cloned();
        Ok(nar.map(|nar| Box::new(io::Cursor::new(nar)) as _))
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        self.0.borrow_mut().insert(hash.into(), nar.into());
        Ok(())
    }
}

#[test]
fn replays_offline_when_some_inputs_were_never_fetched() {
    use super::{SRC_TEXT, SRC_URL};
    use jdix_nix_build::Request;
    use jdix_store::source::{nar_from_files, nar_hash};
    use sha2::{Digest, Sha256};

    let system = format!("{}-{}", std::env::consts::ARCH, super::OS);
    let library = r#"{ outputs = { self }: { mk = args: derivation (args // {
      builder = "/unused"; __structuredAttrs = true;
      outputHashMode = "flat"; outputHashAlgo = "sha256";
    }); }; }"#;
    let nar = nar_from_files([("flake.nix", library.as_bytes(), false)]).unwrap();
    let node = |repo: &str, hash: &str| {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        serde_json::json!({
            "locked": {
                "type": "github", "owner": "demo", "repo": repo, "rev": rev, "narHash": hash,
            },
            "original": {"type": "github", "owner": "demo", "repo": repo},
        })
    };
    let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "gone": "gone"}},
        "lib": node("lib", &nar_hash(&nar)),
        "gone": node("gone", &nar_hash(b"never seen")),
    }});
    let flake = format!(
        r#"{{
      inputs.lib.url = "github:demo/lib";
      inputs.gone.url = "github:demo/gone";
      outputs = {{ self, lib, gone }}: {{
        packages.{system}.default = lib.mk {{
          name = "src.txt"; system = "{system}"; urls = [ "{SRC_URL}" ];
          outputHash = "{}";
        }};
        packages.{system}.broken = derivation {{
          name = gone.name; system = "{system}"; builder = "/unused";
        }};
      }};
    }}"#,
        hex::encode(Sha256::digest(SRC_TEXT))
    );
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("flake.nix"), flake).unwrap();
    fs::write(source.path().join("flake.lock"), lock.to_string()).unwrap();
    let archives = Archives::default();
    archives.0.borrow_mut().insert(nar_hash(&nar), nar);
    // Each evaluation starts from the files again, with no network.
    let resolve = || {
        let root = LocalFlake::snapshot(source.path(), |_| true).unwrap();
        let inputs = root
            .fetch_available(&archives, |request: &Request<'_>| {
                assert!(request.url.contains("demo/gone"), "{}", request.url);
                Err::<io::Empty, _>(io::Error::other("offline"))
            })
            .unwrap();
        assert_eq!(inputs.unavailable().keys().collect::<Vec<_>>(), ["gone"]);
        let err = root.closure(&inputs, &system, "broken").unwrap_err();
        assert!(err.to_string().contains("offline"), "{err}");
        let closure = root.closure(&inputs, &system, "default").unwrap();
        (root, closure)
    };
    let cache = FakeCache::new();
    let client = cache.client();
    let dirs = Dirs::new();
    let (root, closure) = resolve();
    let (first, receipt) = root
        .plan_recorded(
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap()
        .execute_trusted_with_downloads(|_| Ok(SRC_TEXT), &dirs.prefix, &dirs.prefix)
        .unwrap();
    let path = dirs.builds.parent().unwrap().join("receipt");
    let pin = receipt.publish(&path).unwrap();
    drop((root, closure, receipt));

    let (root, closure) = resolve();
    let dst = Dirs::new();
    let again = LocalBuildReceipt::open(&path, pin)
        .unwrap()
        .replay(
            &root,
            (&closure, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dst.prefix, &dst.prefix),
        )
        .unwrap();
    assert_eq!(again.fetched, first.fetched);
    assert_eq!(
        fs::read(&again.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );
}
