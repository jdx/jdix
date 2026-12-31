use super::*;

#[test]
fn simultaneous_installs_keep_a_shared_root_live_through_publication() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let object = identity(&cache);
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let snapshot = || registry.plan(&inventory(&entries), 1, 0).unwrap();
    let barrier = Barrier::new(2);
    let install = || {
        registry
            .install(&cache.client, ROOT, |key| {
                if key.starts_with("nar/") {
                    assert_eq!(
                        registry.plan(&inventory(&[]), 1, 0).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    barrier.wait();
                }
                Ok(cache.fetch(key))
            })
            .unwrap()
    };
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(install);
        (install(), other.join().unwrap())
    });
    assert_eq!(first.objects(), second.objects());
    drop(first); // One caller abandons relocation.
    assert_eq!(
        snapshot().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Lease)])
    );
    second
        .publish(|| {
            assert_eq!(
                snapshot().objects[0].reasons,
                BTreeSet::from([
                    reason(&object, RootKind::Lease),
                    reason(&object, RootKind::Receipt)
                ])
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(
        snapshot().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Receipt)])
    );
}

#[test]
fn failures_on_either_side_of_receipt_commit_are_conservative() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let install = || {
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap()
    };
    let object = identity(&cache);
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let snapshot = || {
        Registry::open(&store)
            .unwrap()
            .plan(&inventory(&entries), 1, 0)
            .unwrap()
    };

    let pending = install();
    // An interrupted or conflicting receipt cannot publish the prefix.
    let directory = store.join(".mise-pkg-roots-v1");
    let displaced = temp.path().join("displaced");
    fs::rename(&directory, &displaced).unwrap();
    assert!(
        pending
            .publish::<()>(|| panic!("published without a receipt"))
            .is_err()
    );
    fs::rename(displaced, directory).unwrap();
    assert!(snapshot().objects[0].is_candidate());

    let result = install().publish::<()>(|| Err(io::Error::other("prefix rename failed")));
    assert!(result.is_err());
    assert_eq!(
        snapshot().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Receipt)])
    );
}

#[test]
fn interrupted_publish_process() {
    if std::env::var_os("MISE_PKG_TEST_PUBLISH_CHILD").is_none() {
        return;
    }
    let registry = Registry::open(Path::new("store")).unwrap();
    let cache = fixture();
    let install = registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .unwrap();
    install.publish::<()>(|| std::process::exit(17)).unwrap();
}

#[test]
fn exit_during_publication_leaves_a_receipt_without_a_live_lease() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    Registry::initialize(&store).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::gc::install::interrupted_publish_process",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("MISE_PKG_TEST_PUBLISH_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(17));
    let object = identity(&fixture());
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let snapshot = Registry::open(&store)
        .unwrap()
        .plan(&inventory(&entries), 1, 0)
        .unwrap();
    assert_eq!(
        snapshot.objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Receipt)])
    );
}

#[test]
fn handoff_protects_the_dependency_closure_until_the_next_owner_exits() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dependency = Cache::signed(DEP, "", &bytes, &bytes);
    let install = registry
        .install(&root.client, ROOT, |key| {
            Ok(if key.starts_with('1') {
                dependency.fetch(key)
            } else {
                root.fetch(key)
            })
        })
        .unwrap();
    assert_eq!(install.root().store_path, ROOT);
    let selected = install.root().clone();
    let dep = install.objects()[1].object.clone();
    let entries = [&selected, &dep].map(|object| Entry {
        object,
        unreferenced_since: None,
    });
    let snapshot = || registry.plan(&inventory(&entries), 1, 0).unwrap();
    let next = registry.lease(&selected).unwrap();
    drop(install);
    for object in snapshot().objects {
        assert_eq!(
            object.reasons,
            BTreeSet::from([reason(&selected, RootKind::Lease)])
        );
    }
    drop(next);
    assert!(snapshot().objects.iter().all(|d| d.is_candidate()));
}

#[test]
fn offline_objects_survive_last_owner_and_exclude_concurrent_installs() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let client = &root.client;
    assert!(registry.objects(client).unwrap().is_empty());
    let guard = registry
        .install(client, ROOT, |key| {
            assert_eq!(
                registry.objects(client).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                root.fetch(key)
            })
        })
        .unwrap();
    let objects = registry.objects(client).unwrap();
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0], *guard.root());
    assert_eq!(objects[1], guard.objects()[1].object);
    let id = registry.record_installation(guard.root()).unwrap();
    drop(guard);
    let entries = objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: None,
        })
        .collect::<Vec<_>>();
    let scan = |now| registry.observe(&inventory(&entries), now, 10).unwrap();
    assert!(
        scan(10)
            .objects
            .iter()
            .all(|d| d.unreferenced_since.is_none())
    );
    registry.retire_installation(&objects[0], &id).unwrap();
    assert_eq!(
        Registry::open(&store).unwrap().objects(client).unwrap(),
        objects
    );
    assert!(scan(20).objects.iter().all(|d| !d.is_candidate()));
    assert!(scan(30).objects.iter().all(|d| d.is_candidate()));
}

#[test]
fn interrupted_evidence_requires_authenticated_warm_reuse() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let expected = cache.install(&store).unwrap().remove(0).object;
    let client = &cache.client;
    // Without its proof the object counts as a local output, which GC
    // keeps, until warm reuse records the proof.
    assert!(registry.objects(client).unwrap().is_empty());
    let warm = || {
        registry.install(client, ROOT, |key| {
            assert!(key.ends_with(".narinfo"));
            Ok(cache.fetch(key))
        })
    };
    drop(warm().unwrap());
    assert_eq!(registry.objects(client).unwrap(), vec![expected]);
    assert!(registry.objects(&Client::default()).is_err());
    let proof =
        store.join(".mise-pkg-roots-v1/narinfo-v1/00000000000000000000000000000000.narinfo");
    let original = fs::read_to_string(&proof).unwrap();
    fs::write(&proof, original.replace("Sig: test:", "Sig: bad:")).unwrap();
    assert!(registry.objects(client).is_err());
    assert!(warm().is_err());
    fs::write(&proof, "x".repeat(66 * 1024)).unwrap();
    assert!(registry.objects(client).is_err());
    let outside = temp.path().join("private");
    fs::rename(&proof, &outside).unwrap();
    fs::write(&outside, &original).unwrap();
    symlink(&outside, &proof).unwrap();
    assert!(registry.objects(client).is_err());
    assert!(warm().is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), original);
}

#[test]
fn signed_inventory_and_durable_owners_reject_conflicting_edges_in_both_orders() {
    for pin_first in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        let cache = fixture();
        let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
        let changed = Cache::signed(ROOT, ROOT, &bytes, &bytes);
        let other = identity(&changed);
        let install = || registry.install(&cache.client, ROOT, |key| Ok(cache.fetch(key)));
        if pin_first {
            cache.install(&store).unwrap();
            registry.pin(&other).unwrap();
            assert!(install().is_err());
            drop(
                registry
                    .install(&changed.client, ROOT, |key| Ok(changed.fetch(key)))
                    .unwrap(),
            );
        } else {
            drop(install().unwrap());
            assert!(registry.lease(&other).is_err());
            let conflicting = [Entry {
                object: &other,
                unreferenced_since: None,
            }];
            assert!(registry.plan(&inventory(&conflicting), 1, 0).is_err());
            assert!(registry.observe(&inventory(&conflicting), 1, 0).is_err());
            assert!(registry.pin(&other).is_err());
            assert!(registry.record_installation(&other).is_err());
            assert!(
                registry
                    .install(&changed.client, ROOT, |key| Ok(changed.fetch(key)))
                    .is_err()
            );
        }
        let objects = registry.objects(&cache.client).unwrap();
        let entries = [Entry {
            object: &objects[0],
            unreferenced_since: None,
        }];
        assert_eq!(
            registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate(),
            !pin_first
        );
    }
}

#[test]
fn partial_archive_failure_keeps_evidence_only_for_verified_dependencies() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let mut archives = 0;
    let install = registry.install(&root.client, ROOT, |key| {
        if key.starts_with("nar/") {
            archives += 1;
            if archives == 2 {
                return Err(io::Error::other("interrupted"));
            }
        }
        Ok(if key.starts_with('1') {
            dep.fetch(key)
        } else {
            root.fetch(key)
        })
    });
    assert!(install.is_err());
    assert!(store.join(DEP.strip_prefix(PREFIX).unwrap()).exists());
    assert_eq!(
        registry
            .objects(&root.client)
            .unwrap()
            .iter()
            .map(|o| o.store_path.as_str())
            .collect::<Vec<_>>(),
        [DEP]
    );
    assert!(registry.observe(&inventory(&[]), 1, 0).is_err());
    let mut downloads = 0;
    drop(
        registry
            .install(&root.client, ROOT, |key| {
                downloads += usize::from(key.starts_with("nar/"));
                Ok(if key.starts_with('1') {
                    dep.fetch(key)
                } else {
                    root.fetch(key)
                })
            })
            .unwrap(),
    );
    assert_eq!(downloads, 1);
    assert_eq!(registry.objects(&root.client).unwrap().len(), 2);
}

#[test]
fn conflicting_inventory_cannot_block_an_existing_lease_handoff() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let first = fixture();
    let object = first.install(&store).unwrap().remove(0).object;
    let lease = registry.lease(&object).unwrap();
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let attempt = || {
        registry.install(&root.client, ROOT, |key| {
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                root.fetch(key)
            })
        })
    };
    let directory = store.join(".mise-pkg-roots-v1/narinfo-v1");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let broken = directory.join("11111111111111111111111111111111.narinfo");
    fs::write(&broken, b"broken").unwrap();
    assert!(attempt().is_err());
    fs::rename(&broken, temp.path().join("outside")).unwrap();
    // Even without a later failure the current lease has priority.
    assert!(attempt().is_err());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    lease.record_receipt().unwrap();
    drop(lease);
    assert!(attempt().is_err());
    drop(
        registry
            .install(&first.client, ROOT, |key| Ok(first.fetch(key)))
            .unwrap(),
    );
    drop(
        registry
            .install(&dep.client, DEP, |key| Ok(dep.fetch(key)))
            .unwrap(),
    );
    assert_eq!(registry.objects(&first.client).unwrap()[0], object);
}

#[test]
fn known_conflict_never_publishes_an_unrecorded_dependency() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let original = fixture();
    drop(
        registry
            .install(&original.client, ROOT, |key| Ok(original.fetch(key)))
            .unwrap(),
    );
    let before = registry.objects(&original.client).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let changed = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let result = registry.install(&changed.client, ROOT, |key| {
        assert!(key.ends_with(".narinfo"), "unexpected archive fetch");
        Ok(if key.starts_with('1') {
            dep.fetch(key)
        } else {
            changed.fetch(key)
        })
    });
    assert!(result.is_err());
    assert!(!store.join(DEP.strip_prefix(PREFIX).unwrap()).exists());
    assert_eq!(registry.objects(&original.client).unwrap(), before);
}

#[test]
fn concurrent_conflict_preserves_the_winner_and_the_losers_verified_dependency() {
    for (same_bytes, pin) in [(true, false), (true, true), (false, true)] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        let original = fixture();
        let bytes = nar(&[
            "(",
            "type",
            "regular",
            "contents",
            if same_bytes { "data" } else { "other" },
            ")",
        ]);
        let changed = Cache::signed(ROOT, DEP, &bytes, &bytes);
        let dep = Cache::signed(DEP, "", &bytes, &bytes);
        let mut admitted = false;
        let result = registry.install(&changed.client, ROOT, |key| {
            if key.starts_with("nar/") {
                // Deterministically finish another install after admission
                // but before the losing writer publishes its dependency.
                assert!(!admitted);
                admitted = true;
                let winner = registry
                    .install(&original.client, ROOT, |key| Ok(original.fetch(key)))
                    .unwrap();
                if pin {
                    registry.pin(winner.root()).unwrap();
                }
            }
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                changed.fetch(key)
            })
        });
        assert!(admitted && result.is_err());
        let objects = registry.objects(&original.client).unwrap();
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0], identity(&original));
        assert_eq!(objects[1].store_path, DEP);
        let entries = objects
            .iter()
            .map(|object| Entry {
                object,
                unreferenced_since: None,
            })
            .collect::<Vec<_>>();
        let plan = registry.observe(&inventory(&entries), 1, 0).unwrap();
        assert_eq!(plan.objects[0].is_candidate(), !pin);
        assert!(plan.objects[1].is_candidate());
    }
}

#[test]
fn conflicting_lease_during_fetch_prevents_publication_without_proof() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let other = identity(&Cache::signed(ROOT, ROOT, &bytes, &bytes));
    let mut lease = None;
    let result = registry.install(&cache.client, ROOT, |key| {
        if key.starts_with("nar/") {
            lease = Some(registry.lease(&other).unwrap());
        }
        Ok(cache.fetch(key))
    });
    assert!(lease.is_some() && result.is_err());
    assert!(!store.join(ROOT.strip_prefix(PREFIX).unwrap()).exists());
    assert!(registry.objects(&cache.client).unwrap().is_empty());
    drop(lease);
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );
    assert_eq!(registry.objects(&cache.client).unwrap(), [identity(&cache)]);
}

#[test]
fn dependency_has_its_proof_before_the_next_transport_call() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let alternate = Cache::signed(DEP, DEP, &bytes, &bytes);
    let other = alternate
        .client
        .resolve(DEP, |key| Ok(alternate.fetch(key)))
        .unwrap()
        .remove(0);
    let mut archives = 0;
    let install = registry
        .install(&root.client, ROOT, |key| {
            if key.starts_with("nar/") {
                archives += 1;
                if archives == 2 {
                    assert!(registry.pin(&other).is_err());
                    assert!(registry.lease(&other).is_err());
                }
            }
            Ok(if key.starts_with('1') {
                dep.fetch(key)
            } else {
                root.fetch(key)
            })
        })
        .unwrap();
    assert_eq!(archives, 2);
    drop(install);
    assert_eq!(registry.objects(&root.client).unwrap().len(), 2);
}

#[test]
fn system_store_registry_installs_and_reclaims_verbatim_objects() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    // A NAR containing an absolute /nix/store symlink that only the verbatim
    // layout allows (a regular private store rejects it).
    let link_nar = nar(&[
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "bin",
        "node",
        "(",
        "type",
        "symlink",
        "target",
        "/nix/store/00000000000000000000000000000000-external/bin",
        ")",
        ")",
        ")",
    ]);
    let cache = Cache::new(&link_nar, &link_nar);

    // Fail-closed: a regular non-system store still refuses the absolute link.
    let regular_tmp = crate::temp::tempdir().unwrap();
    let regular_store = regular_tmp.path().join("store");
    let regular_registry = Registry::initialize(&regular_store).unwrap();
    assert_eq!(regular_registry.store(), regular_store.as_path());
    assert!(
        regular_registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .is_err()
    );
    assert!(
        regular_registry
            .install_concurrent(&cache.client, ROOT, 4, |key| Ok(cache.fetch(key)))
            .is_err()
    );

    // On the system store, both sequential and concurrent Registry installs
    // use the verbatim layout, record signed proofs, and allow GC reclamation.
    for concurrent in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        let store = std::path::absolute(&store).unwrap();
        let _reset = Reset;
        crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = Some(store.clone()));

        let registry = Registry::initialize(&store).unwrap();
        assert_eq!(registry.store(), store.as_path());
        let installed = if concurrent {
            registry
                .install_concurrent(&cache.client, ROOT, 4, |key| Ok(cache.fetch(key)))
                .unwrap()
        } else {
            registry
                .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
                .unwrap()
        };
        assert_eq!(installed.objects().len(), 1);
        drop(installed);

        let objects = registry.objects(&cache.client).unwrap();
        assert_eq!(objects, [identity(&cache)]);

        // Reclaim verifies the verbatim object and removes it once past grace.
        let first = registry
            .reclaim(&cache.client, 100, 10, 10, || Ok(vec![]))
            .unwrap();
        assert_eq!(first.objects, 0);
        let second = registry
            .reclaim(&cache.client, 111, 10, 10, || Ok(vec![]))
            .unwrap();
        assert_eq!(second.objects, 1);
        assert!(registry.objects(&cache.client).unwrap().is_empty());
    }
}

#[test]
fn system_store_registry_rejects_signed_proof_omitting_local_references() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep_cache = Cache::signed(DEP, "", &bytes, &bytes);
    let dep_object = dep_cache
        .client
        .resolve(DEP, |key| Ok(dep_cache.fetch(key)))
        .unwrap()
        .remove(0);

    // Same bytes at ROOT: signed cache omits DEP, while matching cache keeps DEP.
    let omitting_cache = Cache::signed(ROOT, "", &bytes, &bytes);
    let matching_cache = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let root_nar_hash = omitting_cache
        .client
        .resolve(ROOT, |key| Ok(omitting_cache.fetch(key)))
        .unwrap()
        .remove(0)
        .nar_hash;

    for concurrent in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        let store = std::path::absolute(&store).unwrap();
        let _reset = Reset;
        crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = Some(store.clone()));

        let registry = Registry::initialize(&store).unwrap();

        // Install DEP via the registry so it is a signed object in the store.
        drop(
            registry
                .install(&dep_cache.client, DEP, |key| Ok(dep_cache.fetch(key)))
                .unwrap(),
        );

        // Import ROOT as a local build output with local reference R_local = {DEP}.
        crate::store::import_verbatim(
            &store,
            || Ok(()),
            ROOT,
            (bytes.len() as u64, &root_nar_hash),
            &[DEP.to_owned()],
            &bytes[..],
        )
        .unwrap();

        // Installing ROOT with a signed proof whose references omit DEP must fail
        // closed rather than replacing the local record's retention edges.
        let result = if concurrent {
            registry.install_concurrent(&omitting_cache.client, ROOT, 4, |key| {
                Ok(omitting_cache.fetch(key))
            })
        } else {
            registry.install(&omitting_cache.client, ROOT, |key| {
                Ok(omitting_cache.fetch(key))
            })
        };
        let err = result.err().expect("conflicting signed proof must fail");
        assert!(
            err.to_string()
                .contains("conflicting local inventory metadata"),
            "{err}"
        );

        // With ROOT rooted by the build owner, GC must keep DEP as well.
        let root_ref = Root {
            kind: RootKind::Receipt,
            store_path: ROOT,
            nar_hash: &root_nar_hash,
        };
        for now in [100, 200] {
            let reclaimed = registry
                .reclaim(&dep_cache.client, now, 10, 10, || Ok(vec![root_ref]))
                .unwrap();
            assert_eq!(reclaimed.objects, 0);
        }
        assert!(store.join(DEP.strip_prefix(PREFIX).unwrap()).exists());
        assert_eq!(registry.objects(&dep_cache.client).unwrap().len(), 2);

        // A signed proof with the exact same references (including DEP) succeeds,
        // and GC still retains DEP when ROOT is rooted.
        let fetch_matching = |key: &str| {
            Ok(if key.starts_with('1') {
                dep_cache.fetch(key)
            } else {
                matching_cache.fetch(key)
            })
        };
        let installed = if concurrent {
            registry
                .install_concurrent(&matching_cache.client, ROOT, 4, fetch_matching)
                .unwrap()
        } else {
            registry
                .install(&matching_cache.client, ROOT, fetch_matching)
                .unwrap()
        };
        drop(installed);
        assert_eq!(dep_object.store_path, DEP);
        for now in [300, 400] {
            let reclaimed = registry
                .reclaim(&matching_cache.client, now, 10, 10, || Ok(vec![root_ref]))
                .unwrap();
            assert_eq!(reclaimed.objects, 0);
        }
        assert!(store.join(DEP.strip_prefix(PREFIX).unwrap()).exists());
    }
}

#[test]
fn system_store_import_nar_rejects_extra_references_omitted_by_existing_signed_proof() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep_cache = Cache::signed(DEP, "", &bytes, &bytes);
    let root_no_refs = Cache::signed(ROOT, "", &bytes, &bytes);
    let root_nar_hash = root_no_refs
        .client
        .resolve(ROOT, |key| Ok(root_no_refs.fetch(key)))
        .unwrap()
        .remove(0)
        .nar_hash;

    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let store = std::path::absolute(&store).unwrap();
    let _reset = Reset;
    crate::system::TEST_SYSTEM_STORE.with(|slot| *slot.borrow_mut() = Some(store.clone()));

    let registry = Registry::initialize(&store).unwrap();

    // Install DEP and ROOT first via the registry, where ROOT's signed proof
    // has no references (R_signed = {}).
    drop(
        registry
            .install(&dep_cache.client, DEP, |key| Ok(dep_cache.fetch(key)))
            .unwrap(),
    );
    drop(
        registry
            .install(
                &root_no_refs.client,
                ROOT,
                |key| Ok(root_no_refs.fetch(key)),
            )
            .unwrap(),
    );

    // Importing the same path + matching NAR size/hash with an extra reference
    // DEP not covered by the existing signed proof must fail closed rather than
    // silently dropping DEP from GC retention.
    let err = crate::store::import_verbatim(
        &store,
        || Ok(()),
        ROOT,
        (bytes.len() as u64, &root_nar_hash),
        &[DEP.to_owned()],
        &bytes[..],
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(
        err.to_string()
            .contains("conflicting signed inventory metadata"),
        "{err}"
    );

    // Importing with references already covered by the signed proof (here none)
    // succeeds cleanly.
    crate::store::import_verbatim(
        &store,
        || Ok(()),
        ROOT,
        (bytes.len() as u64, &root_nar_hash),
        &[],
        &bytes[..],
    )
    .unwrap();

    // Finding 1 (atomic pre-publication check): after ROOT is reclaimed, its
    // signed proof survives while the name is vacant. Importing matching bytes
    // with extra reference DEP must fail BEFORE publishing the tree.
    assert_eq!(
        registry
            .reclaim(&root_no_refs.client, 100, 0, 10, || Ok(vec![]))
            .unwrap()
            .objects,
        2
    );
    let root_entry = store.join(ROOT.strip_prefix(PREFIX).unwrap());
    assert!(!root_entry.exists());
    let err = crate::store::import_verbatim(
        &store,
        || Ok(()),
        ROOT,
        (bytes.len() as u64, &root_nar_hash),
        &[DEP.to_owned()],
        &bytes[..],
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(
        !root_entry.exists(),
        "rejected import must not publish tree before checking references"
    );

    // Finding 2 (interrupted reclaim journal): with an active reclaim-v1
    // journal, importing DIFFERENT bytes at the vacant name with declared
    // references must fail closed (WouldBlock) before publishing rather than
    // silently dropping the replacement's local references.
    let journal = store.join(".mise-pkg-roots-v1").join("reclaim-v1");
    fs::DirBuilder::new().mode(0o700).create(&journal).unwrap();
    let other_bytes = nar(&["(", "type", "regular", "contents", "different", ")"]);
    let other_hash = nix_hash(&Sha256::digest(&other_bytes).into());
    let err = crate::store::import_verbatim(
        &store,
        || Ok(()),
        ROOT,
        (other_bytes.len() as u64, &other_hash),
        &[DEP.to_owned()],
        &other_bytes[..],
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert!(
        !root_entry.exists(),
        "blocked import during active reclaim journal must not publish tree"
    );
}
