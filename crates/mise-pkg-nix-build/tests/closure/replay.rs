use super::{Dirs, FakeCache, Node, base};
use mise_pkg_nix_build::{BuildError, LocalBuildReceipt, LocalFlake, Origin};
use mise_pkg_nix_eval::verified::FlakeClosure;
use std::os::unix::fs::PermissionsExt;
use std::{fs, io, process::Command};

fn package(message: &str) -> (LocalFlake, FlakeClosure) {
    let system = format!("{}-linux", std::env::consts::ARCH);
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
    let result = root.plan_recorded(&closure, &client, &dirs.store, &dirs.builds, |_| {
        Err::<io::Empty, _>(io::ErrorKind::TimedOut.into())
    });
    assert!(matches!(result, Err(BuildError::Fetch { .. })));
    let record = |c: &FakeCache| {
        root.plan_recorded(&closure, &client, &dirs.store, &dirs.builds, |key| {
            c.fetch(key)
        })
    };
    assert_eq!(record(&cache).unwrap().plan().builds().len(), 2);
    let mut inconsistent = closure.clone();
    inconsistent
        .derivations
        .get_mut(&closure.drv_path)
        .unwrap()
        .outputs
        .insert("out".into(), super::OUT.into());
    let changed = root.plan_recorded(&inconsistent, &client, &dirs.store, &dirs.builds, |key| {
        cache.fetch(key)
    });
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
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        |key| cache.fetch(key),
    );
    assert!(matches!(result, Err(BuildError::Invalid(reason)) if reason.contains("too large")));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to trusted static BusyBox"]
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
        let replay = |source: &LocalFlake, graph: &FlakeClosure, client: &super::Client| {
            receipt.replay(
                source,
                graph,
                client,
                &dir.join("store"),
                &dir.join("builds"),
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

    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let cache = cache(&closure, shell);
    let dirs = Dirs::new();
    let dir = dirs.store.parent().unwrap();
    let client = cache.client();
    let planned = root
        .plan_recorded(&closure, &client, &dirs.store, &dirs.builds, |key| {
            cache.fetch(key)
        })
        .unwrap();
    assert_eq!(planned.plan().builds().len(), 2);
    let (first, receipt) = planned.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
    let pin = receipt.publish(&dir.join("receipt")).unwrap();
    fs::create_dir(dir.join("again")).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "replay::fresh_process"])
        .env_clear()
        .env("MISE_PKG_TEST_REPLAY_PIN", hex::encode(pin))
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(dir.join("verified")).unwrap(), b"ok");
    let dest = dir.join("fresh");
    fs::create_dir(&dest).unwrap();
    let replay = || {
        receipt.replay(
            &root,
            &closure,
            &client,
            &dirs.store,
            &dirs.builds,
            (&dest, &dest),
        )
    };
    let cached = dirs.store.join(base(&first.cached[0].store_path));
    // A missing signed object cannot fall back to a build or download.
    let moved = dirs.store.join("moved");
    fs::rename(&cached, &moved).unwrap();
    assert!(replay().is_err());
    fs::rename(moved, &cached).unwrap();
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
