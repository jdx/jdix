use super::*;
use crate::gc::{Entry, Inventory, Reason, Registry, Root, RootKind};
use std::collections::BTreeSet;
use std::io::BufRead;
use std::process::{Command, Stdio};

mod auto;
mod concurrent;
#[cfg(target_os = "linux")]
mod foreign;
mod history;
mod install;
mod keep;
mod links;
mod locked;
mod reclaim;
mod superseded;

fn fixture() -> Cache {
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    Cache::new(&bytes, &bytes)
}

fn identity(cache: &Cache) -> Object {
    cache
        .client
        .resolve(ROOT, |key| Ok(cache.fetch(key)))
        .unwrap()
        .remove(0)
}

fn inventory<'a>(entries: &'a [Entry<'a>]) -> Inventory<'a> {
    Inventory {
        complete: true,
        entries,
        roots: &[],
    }
}

fn reason(object: &Object, kind: RootKind) -> Reason<'_> {
    Reason::Root(Root {
        kind,
        store_path: &object.store_path,
        nar_hash: &object.nar_hash,
    })
}

#[test]
fn active_publishers_prevent_snapshots_in_both_layouts() {
    for verbatim in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        let cache = fixture();
        let fetch = |key: &str| {
            if key.starts_with("nar/") {
                // Before the stage even exists the store may look empty.
                let err = registry.observe(&inventory(&[]), 1, 0).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
                let err = registry.plan(&inventory(&[]), 1, 0).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            }
            Ok(cache.fetch(key))
        };
        if verbatim {
            cache.client.install_verbatim(ROOT, &store, fetch).unwrap();
        } else {
            cache.client.install(ROOT, &store, fetch).unwrap();
        }
        // With no recorded proof, the object counts as a local output:
        // kept, and never a candidate.
        let plan = registry.plan(&inventory(&[]), 1, 0).unwrap();
        assert!(plan.objects.is_empty());
        assert!(store.join(NAME).exists());
    }
}

#[test]
fn overlapping_leases_hand_off_to_durable_roots() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let object = identity(&cache);
    let first = registry.lease(&object).unwrap();
    assert!(registry.plan(&inventory(&[]), 1, 0).is_err());
    cache.install(&store).unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: Some(0),
    }];
    let evidence = inventory(&entries);
    let second = Registry::open(&store).unwrap();
    let lease = second.lease(&object).unwrap();
    drop(first);
    let held = registry.plan(&evidence, 9, 1).unwrap();
    assert_eq!(
        held.objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Lease)])
    );
    assert_eq!(held.objects[0].unreferenced_since, None);
    lease.record_receipt().unwrap();
    lease.record_receipt().unwrap();
    drop(lease);
    registry.pin(&object).unwrap();
    let reopened = Registry::open(&store).unwrap();
    let retained = reopened.plan(&evidence, 10, 0).unwrap();
    assert_eq!(
        retained.objects[0].reasons,
        BTreeSet::from([
            reason(&object, RootKind::Receipt),
            reason(&object, RootKind::Pin)
        ])
    );
    assert_eq!(retained.candidate_nar_bytes, 0);
}

#[test]
fn a_signed_object_is_found_by_its_path_to_lease() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    assert_eq!(registry.signed(ROOT).unwrap(), None);
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );
    // The object as authenticated, though read without the key.
    let object = identity(&cache);
    let found = registry.signed(ROOT).unwrap().unwrap();
    assert_eq!(found, object);
    // It leases, and the lease keeps it through reclaim long past grace.
    let lease = registry.lease(&found).unwrap();
    for now in [1, 100] {
        let reclaimed = registry
            .reclaim(&cache.client, now, 10, 10, || Ok(vec![]))
            .unwrap();
        assert_eq!(reclaimed.objects, 0);
    }
    drop(lease);
    // A proof that no longer matches the identity recorded with it is
    // refused, never taken for another object.
    let proof = store
        .join(".mise-pkg-roots-v1/narinfo-v1")
        .join(format!("{}.narinfo", &NAME[..32]));
    let text = fs::read_to_string(&proof).unwrap();
    let size = format!("NarSize: {}", object.nar_size);
    fs::write(&proof, text.replace(&size, "NarSize: 1")).unwrap();
    let error = registry.signed(ROOT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    fs::write(&proof, text).unwrap();
    // Unrooted, it goes once grace has passed again, and with nothing at
    // the path, there is nothing to lease.
    let reclaim = |now| {
        registry
            .reclaim(&cache.client, now, 10, 10, || Ok(vec![]))
            .unwrap()
            .objects
    };
    assert_eq!(reclaim(200), 0);
    assert_eq!(reclaim(211), 1);
    assert_eq!(registry.signed(ROOT).unwrap(), None);
}

// This is the same synthetic test executable running without inherited
// environment or credentials. Exit directly to skip every Rust destructor.
#[test]
fn lease_process() {
    if std::env::var_os("MISE_PKG_TEST_LEASE_CHILD").is_none() {
        return;
    }
    let registry = Registry::open(Path::new("store")).unwrap();
    let object = identity(&fixture());
    let lease = registry.lease(&object).unwrap();
    println!("\nlease ready");
    io::stdout().flush().unwrap();
    let mut request = String::new();
    io::stdin().read_line(&mut request).unwrap();
    if request.trim() == "receipt" {
        lease.record_receipt().unwrap();
    }
    std::process::exit(0);
}

#[test]
fn process_exit_releases_lease_but_retains_committed_receipt() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let evidence = inventory(&entries);
    for request in ["exit", "receipt"] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::tests::gc::lease_process", "--nocapture"])
            .current_dir(temp.path())
            .env_clear()
            .env("MISE_PKG_TEST_LEASE_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap() == "lease ready");
        let snapshot = registry.plan(&evidence, 10, 0);
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(ready);
        assert_eq!(
            snapshot.unwrap().objects[0].reasons,
            BTreeSet::from([reason(&object, RootKind::Lease)])
        );
        let after = registry.plan(&evidence, 11, 0).unwrap();
        assert_eq!(after.objects[0].is_candidate(), request == "exit");
        assert_eq!(fs::read(store.join(NAME)).unwrap(), b"data");
    }
}

#[test]
fn stale_inventory_or_corrupt_evidence_never_produces_a_plan() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let mut evidence = inventory(&entries);
    evidence.complete = false;
    assert!(registry.plan(&evidence, 1, 0).is_err());
    evidence.complete = true;
    let stage = Stage::new(&store, NAME.len()).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
    assert!(stage.dir.path().exists());
    drop(stage);
    let mut other = object.clone();
    other.nar_hash = format!("sha256:{}", "0".repeat(52));
    let lease = registry.lease(&other).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
    drop(lease);
    assert!(registry.plan(&evidence, 1, 0).unwrap().objects[0].is_candidate());
    let path = store.join(NAME);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&path, "edit").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"edit");
    fs::rename(&path, temp.path().join("moved")).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
}

#[test]
fn only_uncommitted_private_staging_files_are_ignored() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let directory = store.join(".mise-pkg-roots-v1");
    let pending = directory.join(".pending-0123456789abcdef");
    let mut file = File::create_new(&pending).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    file.write_all(b"receipt\n/nix/st").unwrap();
    drop(file);
    registry.plan(&inventory(&[]), 1, 0).unwrap();
    assert!(pending.exists());
    fs::rename(&pending, directory.join("0".repeat(64))).unwrap();
    assert!(registry.plan(&inventory(&[]), 1, 0).is_err());
}

#[test]
fn corrupt_or_redirected_receipts_fail_closed() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let evidence = inventory(&entries);
    registry.pin(&object).unwrap();
    let directory = store.join(".mise-pkg-roots-v1");
    let pin = fs::read_dir(&directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // A valid-looking change to an idle lease must not hide a live pin.
    let body = fs::read_to_string(&pin).unwrap();
    fs::write(&pin, body.replacen("pin", "lease", 1)).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
    assert!(registry.pin(&object).is_err());
    let outside = temp.path().join("outside");
    fs::rename(&pin, &outside).unwrap();
    fs::write(&outside, body).unwrap();
    symlink(&outside, &pin).unwrap();
    assert!(registry.plan(&evidence, 1, 0).is_err());
    assert!(registry.pin(&object).is_err());
    fs::rename(&directory, temp.path().join("previous")).unwrap();
    assert!(Registry::open(&store).is_err());
    assert!(registry.plan(&evidence, 1, 0).is_err());
    symlink(temp.path().join("previous"), &directory).unwrap();
    assert!(Registry::open(&store).is_err());
    assert!(registry.plan(&evidence, 1, 0).is_err());
}

#[test]
fn a_durable_root_binds_the_signed_edges_even_when_nar_bytes_match() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let original = fixture().install(&store).unwrap().remove(0).object;
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let changed = identity(&Cache::signed(ROOT, ROOT, &bytes, &bytes));
    assert_eq!(changed.nar_hash, original.nar_hash);
    assert_ne!(changed.references, original.references);
    registry.pin(&original).unwrap();
    assert!(registry.pin(&changed).is_err());
    let entries = [Entry {
        object: &changed,
        unreferenced_since: None,
    }];
    assert!(registry.plan(&inventory(&entries), 0, 0).is_err());
    let entries = [Entry {
        object: &original,
        unreferenced_since: None,
    }];
    let lease = registry.lease(&changed).unwrap();
    assert!(registry.plan(&inventory(&entries), 0, 0).is_err());
    assert!(lease.record_receipt().is_err());
    drop(lease);
    assert!(!registry.plan(&inventory(&entries), 0, 0).unwrap().objects[0].is_candidate());
}

#[test]
fn conflicting_pin_and_receipt_have_exactly_one_durable_winner() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let pin = fixture();
    // Both sets of signed metadata match the installed bytes. Only the
    // declared edges differ, so registration must arbitrate the conflict.
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let receipt = Cache::signed(ROOT, ROOT, &bytes, &bytes);
    let first = pin.install(&store).unwrap().remove(0).object;
    let second = identity(&receipt);
    assert_eq!(first.nar_hash, second.nar_hash);
    assert_ne!(first.references, second.references);
    let lease = registry.lease(&second).unwrap();
    let barrier = Barrier::new(2);
    let (pinned, recorded) = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            barrier.wait();
            registry.pin(&first)
        });
        barrier.wait();
        let recorded = lease.record_receipt();
        (writer.join().unwrap(), recorded)
    });
    drop(lease);
    let (winner, loser) = match (pinned, recorded) {
        (Ok(()), Err(error)) => (pin, error),
        (Err(error), Ok(())) => (receipt, error),
        result => panic!("unexpected registration results: {result:?}"),
    };
    assert_eq!(loser.kind(), io::ErrorKind::InvalidData);
    let object = winner.install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let plan = Registry::open(&store)
        .unwrap()
        .plan(&inventory(&entries), 1, 0)
        .unwrap();
    assert_eq!(plan.objects[0].reasons.len(), 1);
    for entry in fs::read_dir(store.join(".mise-pkg-roots-v1")).unwrap() {
        let entry = entry.unwrap();
        assert!(
            !entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".pending-")
        );
        assert_eq!(entry.metadata().unwrap().nlink(), 1);
    }
}

#[test]
fn a_duplicated_descriptor_does_not_extend_store_activity() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let activity = private_dir(&store).unwrap();
    assert!(matches!(
        Registry::initialize(&store),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock
    ));
    drop(activity);
    let registry = Registry::initialize(&store).unwrap();
    let activity = private_dir(&store).unwrap();
    // Model a concurrent process spawn between fork and close-on-exec.
    let inherited = activity.file().try_clone().unwrap();
    let empty = inventory(&[]);
    assert_eq!(
        registry.plan(&empty, 1, 0).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(activity);
    registry.plan(&empty, 1, 0).unwrap();
    drop(inherited);

    // The registry write lock and the nonblocking idle-lease probe must
    // also let the next user in, even while a duplicate is open.
    for lock in [StoreLock::exclusive, StoreLock::try_exclusive] {
        let guard = lock(open_private(&store).unwrap()).unwrap();
        let inherited = guard.file().try_clone().unwrap();
        let next = open_private(&store).unwrap();
        assert!(matches!(
            next.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        next.try_lock_shared().unwrap();
        drop(inherited);
    }
}

#[test]
fn conflicting_durable_roots_cannot_poison_an_install_in_either_order() {
    let installed = fixture();
    let bytes = nar(&["(", "type", "regular", "contents", "edit", ")"]);
    let wrong = identity(&Cache::new(&bytes, &bytes));
    for install_first in [true, false] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        if install_first {
            installed.install(&store).unwrap();
        }
        let lease = registry.lease(&wrong).unwrap();
        assert!(registry.pin(&wrong).is_err());
        assert!(lease.record_receipt().is_err());
        drop(lease);

        let object = installed.install(&store).unwrap().remove(0).object;
        assert_ne!(object.nar_hash, wrong.nar_hash);
        let entries = [Entry {
            object: &object,
            unreferenced_since: None,
        }];
        let evidence = inventory(&entries);
        let reopened = Registry::open(&store).unwrap();
        assert!(reopened.plan(&evidence, 1, 0).unwrap().objects[0].is_candidate());
        reopened.pin(&object).unwrap();
        let plan = reopened.plan(&evidence, 1, 0).unwrap();
        assert_eq!(
            plan.objects[0].reasons,
            BTreeSet::from([reason(&object, RootKind::Pin)])
        );
    }
}

#[test]
fn conflicting_pin_racing_publication_cannot_claim_the_path() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let bytes = nar(&["(", "type", "regular", "contents", "edit", ")"]);
    let wrong = identity(&Cache::new(&bytes, &bytes));
    let barrier = Barrier::new(2);
    let object = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            barrier.wait();
            registry.pin(&wrong)
        });
        barrier.wait();
        let installed = cache.install(&store).unwrap().remove(0).object;
        assert!(writer.join().unwrap().is_err());
        installed
    });
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let plan = registry.plan(&inventory(&entries), 1, 0).unwrap();
    assert!(plan.objects[0].is_candidate());
}

const ALIAS: &str = "/nix/store/11111111111111111111111111111111-other";

#[test]
fn a_permanent_edge_requires_its_exact_installed_name() {
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let alias = Cache::signed(ALIAS, "", &bytes, &bytes);
    let changed = root
        .client
        .resolve(ROOT, |key| {
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                root.fetch(key)
            })
        })
        .unwrap()
        .remove(0);

    for (path, cache) in [(ALIAS, &alias), (DEP, &dep)] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        let original = fixture().install(&store).unwrap().remove(0).object;
        assert_eq!(original.nar_hash, changed.nar_hash);
        assert!(registry.pin(&changed).is_err());
        let installed = cache
            .client
            .install(path, &store, |key| Ok(cache.fetch(key)))
            .unwrap()
            .remove(0)
            .object;
        let lease = registry.lease(&changed).unwrap();
        let expected = if path == DEP {
            registry.pin(&changed).unwrap();
            lease.record_receipt().unwrap();
            &changed
        } else {
            assert!(registry.pin(&changed).is_err());
            assert!(lease.record_receipt().is_err());
            registry.pin(&original).unwrap();
            &original
        };
        drop(lease);
        let entries = [expected, &installed].map(|object| Entry {
            object,
            unreferenced_since: None,
        });
        let plan = Registry::open(&store)
            .unwrap()
            .plan(&inventory(&entries), 1, 0)
            .unwrap();
        assert!(!plan.objects[0].is_candidate());
        assert_eq!(plan.objects[1].is_candidate(), path == ALIAS);
    }
}

#[test]
fn racing_publishers_cannot_create_ambiguous_cache_keys() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let barrier = Barrier::new(2);
    let publish = |path: &str| {
        let cache = Cache::signed(path, "", &bytes, &bytes);
        cache.client.install(path, &store, |key| {
            if key.starts_with("nar/") {
                barrier.wait();
            }
            Ok(cache.fetch(key))
        })
    };
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(|| publish(ALIAS));
        (publish(DEP), other.join().unwrap())
    });
    assert_ne!(first.is_ok(), second.is_ok());
    let winner = first.or(second).unwrap().remove(0).object;
    let entries = [Entry {
        object: &winner,
        unreferenced_since: None,
    }];
    registry.pin(&winner).unwrap();
    assert!(!registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate());
}

#[test]
fn warm_reuse_checks_the_exact_registered_store_name() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let install = |store: &Path, path: &str| {
        let signed = Cache::signed(path, "", &bytes, &bytes);
        signed
            .client
            .install(path, store, |key| Ok(signed.fetch(key)))
    };
    let object = install(&store, DEP).unwrap().remove(0).object;
    let registry = Registry::initialize(&store).unwrap();
    let alternate = DEP.replace("library", "Library");
    // On a case-insensitive volume the signed alternate spelling passes
    // the initial metadata lookup and enters the warm path.
    assert!(install(&store, &alternate).is_err());
    assert_eq!(install(&store, DEP).unwrap()[0].object, object);
    registry.pin(&object).unwrap();

    // Ambiguous unregistered stores remain usable and untouched on
    // failed opt-in. Do not partially activate the new name requirement.
    let other = temp.path().join("other");
    install(&other, DEP).unwrap();
    install(&other, ALIAS).unwrap();
    assert!(Registry::initialize(&other).is_err());
    assert!(!other.join(".mise-pkg-roots-v1").exists());
    install(&other, DEP).unwrap();
    install(&other, ALIAS).unwrap();
}

#[test]
fn warm_install_checks_every_name_in_a_closure() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let install = || {
        root.client.install(ROOT, &store, |key| {
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                root.fetch(key)
            })
        })
    };
    let installed = install().unwrap();
    Registry::initialize(&store).unwrap();
    assert_eq!(install().unwrap(), installed);

    // Simulate an unrelated conflicting entry appearing after activation.
    // Even a warm closure with an unambiguous root must check the dependency.
    fs::copy(&installed[1].path, store.join(&ALIAS[PREFIX.len()..])).unwrap();
    assert!(install().is_err());
}

#[test]
fn opt_in_tolerates_a_reserved_stage_but_planning_waits_for_recovery() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    create_private(&store).unwrap();
    let stage = store.join(format!("{STAGE_PREFIX}{}", "a".repeat(32)));
    fs::create_dir(&stage).unwrap();
    let registry = Registry::initialize(&store).unwrap();
    assert!(stage.is_dir());
    assert!(registry.plan(&inventory(&[]), 1, 0).is_err());
    let object = fixture().install(&store).unwrap().remove(0).object;
    assert!(!stage.exists());
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    assert!(registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate());
}

#[test]
fn bootstrap_retry_preserves_committed_records_and_rejects_redirection() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let object = fixture().install(&store).unwrap().remove(0).object;
    let directory = store.join(".mise-pkg-roots-v1");
    // Simulate an interrupted bootstrap between mkdir and directory sync.
    create_private(&directory).unwrap();
    Registry::initialize(&store).unwrap().pin(&object).unwrap();
    let reopened = Registry::initialize(&store).unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    assert_eq!(
        reopened.plan(&inventory(&entries), 1, 0).unwrap().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Pin)])
    );
    let outside = temp.path().join("outside");
    fs::rename(&directory, &outside).unwrap();
    symlink(outside, directory).unwrap();
    assert!(Registry::initialize(&store).is_err());
}

#[test]
fn conflicting_dependency_names_stop_before_any_archive_is_published() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let object = dep
        .client
        .install(DEP, &store, |key| Ok(dep.fetch(key)))
        .unwrap()
        .remove(0)
        .object;
    let alternate = DEP.replace("library", "Library");
    let other = Cache::signed(&alternate, "", &bytes, &bytes);
    let root = Cache::signed(ROOT, &alternate, &bytes, &bytes);
    let mut archives = 0;
    let result = root.client.install(ROOT, &store, |key| {
        if key.starts_with("nar/") {
            archives += 1;
        }
        Ok(if key.starts_with('1') {
            other.fetch(key)
        } else {
            root.fetch(key)
        })
    });
    assert!(result.is_err());
    assert!(!store.join(NAME).exists());
    assert_eq!(archives, 0);
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    assert!(registry.plan(&inventory(&entries), 1, 0).is_ok());
}

#[test]
fn bootstrap_requires_an_existing_parent_and_creates_only_the_store() {
    let temp = crate::temp::tempdir().unwrap();
    let parent = temp.path().join("missing");
    let store = parent.join("store");
    assert!(matches!(
        Registry::initialize(&store),
        Err(e) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(!parent.exists());
    fs::create_dir(&parent).unwrap();
    Registry::initialize(&store).unwrap();
    Registry::open(&store)
        .unwrap()
        .plan(&inventory(&[]), 0, 0)
        .unwrap();
}

#[test]
fn registry_tracks_pins_and_reclaims_symlink_root_objects() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let root_bytes = nar(&[
        "(",
        "type",
        "symlink",
        "target",
        &format!("{DEP}/file"),
        ")",
    ]);
    let root = Cache::signed(ROOT, DEP, &root_bytes, &root_bytes);
    let installed = registry
        .install(&root.client, ROOT, |key| {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        })
        .unwrap();
    let root_obj = installed.objects()[0].object.clone();
    let dep_obj = installed.objects()[1].object.clone();
    // Re-initializing over an existing symlink-root object succeeds.
    drop(installed);
    let registry = Registry::initialize(&store).unwrap();
    let lease = registry.lease(&root_obj).unwrap();
    let entries = [
        Entry {
            object: &root_obj,
            unreferenced_since: None,
        },
        Entry {
            object: &dep_obj,
            unreferenced_since: None,
        },
    ];
    assert!(
        registry
            .plan(&inventory(&entries), 1, 0)
            .unwrap()
            .objects
            .iter()
            .all(|d| !d.is_candidate())
    );
    drop(lease);
    let report = registry
        .reclaim(&root.client, 2, 0, 10, || Ok(Vec::new()))
        .unwrap();
    assert_eq!(report.objects, 2);
    assert!(!store.join(NAME).exists() && !store.join(&DEP[PREFIX.len()..]).exists());
}

mod owner;
