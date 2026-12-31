use super::*;

fn entries(objects: &[Object]) -> Vec<Entry<'_>> {
    objects
        .iter()
        .map(|object| Entry {
            object,
            unreferenced_since: None,
        })
        .collect()
}

#[test]
fn transient_root_restarts_grace_for_its_closure_only() {
    const OTHER: &str = "/nix/store/22222222222222222222222222222222-other";
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let other = Cache::signed(OTHER, "", &bytes, &bytes);
    let fetch = |key: &str| {
        Ok(if key.starts_with('1') {
            dep.fetch(key)
        } else {
            root.fetch(key)
        })
    };
    let mut installed = root.client.install(ROOT, &store, fetch).unwrap();
    installed.extend(
        other
            .client
            .install(OTHER, &store, |key| Ok(other.fetch(key)))
            .unwrap(),
    );
    let objects: Vec<_> = installed.into_iter().map(|entry| entry.object).collect();
    let records = entries(&objects);
    let observe = |now| {
        Registry::open(&store)
            .unwrap()
            .observe(&inventory(&records), now, 10)
            .unwrap()
    };
    assert!(observe(0).objects.iter().all(|d| !d.is_candidate()));
    assert!(observe(10).objects.iter().all(|d| d.is_candidate()));
    drop(registry.install(&root.client, ROOT, fetch).unwrap());
    let after = observe(30);
    assert_eq!(after.objects.len(), 3);
    for decision in after.objects {
        if decision.object.store_path == OTHER {
            assert!(decision.is_candidate());
            assert_eq!(decision.unreferenced_since, Some(0));
        } else {
            assert_eq!(decision.reasons, BTreeSet::from([Reason::Grace]));
            assert_eq!(decision.unreferenced_since, Some(30));
        }
    }
    assert!(observe(40).objects.iter().all(|d| d.is_candidate()));
    // OTHER was installed directly and has no retained proof. A transient
    // identity with other signed edges is absent from this graph.
    let variant = Cache::signed(OTHER, OTHER, &bytes, &bytes);
    let changed = variant
        .client
        .resolve(OTHER, |key| Ok(variant.fetch(key)))
        .unwrap()
        .remove(0);
    drop(registry.lease(&changed).unwrap());
    assert!(
        observe(50)
            .objects
            .iter()
            .all(|d| d.unreferenced_since == Some(50))
    );
    // Same NAR, different signed references. The old graph is no longer
    // available, even though the number of objects has stayed the same.
    let mut changed_objects = objects.clone();
    *changed_objects
        .iter_mut()
        .find(|o| o.store_path == OTHER)
        .unwrap() = changed;
    let changed_records = entries(&changed_objects);
    let replaced = registry
        .observe(&inventory(&changed_records), 70, 10)
        .unwrap();
    assert!(
        replaced
            .objects
            .iter()
            .all(|d| d.unreferenced_since == Some(70))
    );
}

#[test]
fn short_lived_claims_and_concurrent_leases_interrupt_grace() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let records = entries(std::slice::from_ref(&object));
    let evidence = inventory(&records);
    let since = |now| registry.observe(&evidence, now, 10).unwrap().objects[0].unreferenced_since;
    assert_eq!(since(1), Some(1));
    let id = registry.record_installation(&object).unwrap();
    registry.retire_installation(&object, &id).unwrap();
    assert_eq!(since(20), Some(20));
    registry
        .start_application(&object)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(since(40), Some(40));
    let gate = Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                gate.wait();
                drop(registry.lease(&object).unwrap());
            });
        }
    });
    assert_eq!(since(60), Some(60));
    let holder = registry.lease(&object).unwrap();
    assert_eq!(since(70), None);
    drop(holder);
    assert_eq!(since(90), Some(90));
    assert_eq!(since(80), Some(80));
    assert_eq!(since(85), Some(80));
    registry.pin(&object).unwrap();
    assert_eq!(since(100), None);
}

#[test]
fn interrupted_history_lease() {
    if std::env::var_os("MISE_PKG_TEST_GRACE_CHILD").is_none() {
        return;
    }
    let owner = Registry::open(Path::new("store")).unwrap();
    let object = identity(&fixture());
    let _lease = owner.lease(&object).unwrap();
    std::process::exit(17);
}

#[test]
fn crash_and_invalid_observation_cannot_consume_a_touch() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let records = entries(std::slice::from_ref(&object));
    let evidence = inventory(&records);
    registry.observe(&evidence, 1, 10).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::gc::history::interrupted_history_lease",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("MISE_PKG_TEST_GRACE_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(17));
    let history = store.join(".mise-pkg-roots-v1/grace-v1");
    let checkpoint = history.join("checkpoint");
    let before = fs::read(&checkpoint).unwrap();
    let mut bad = inventory(&records);
    bad.roots = &[Root {
        kind: RootKind::Pin,
        store_path: DEP,
        nar_hash: "bad",
    }];
    assert!(registry.observe(&bad, 50, 10).is_err());
    let stale = [Entry {
        object: &object,
        unreferenced_since: Some(0),
    }];
    assert!(registry.observe(&inventory(&stale), 50, 10).is_err());
    // Ordinary dry runs still leave the checkpoint alone.
    registry.plan(&evidence, 50, 10).unwrap();
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    let mut damaged = before.clone();
    damaged[8] ^= 1;
    fs::write(&checkpoint, damaged).unwrap();
    assert!(registry.observe(&evidence, 60, 10).is_err());
    fs::write(&checkpoint, before).unwrap();
    let observed = Registry::open(&store)
        .unwrap()
        .observe(&evidence, 80, 10)
        .unwrap();
    assert_eq!(observed.objects[0].unreferenced_since, Some(80));
    assert!(!observed.objects[0].is_candidate());
    assert!(registry.observe(&evidence, 90, 10).unwrap().objects[0].is_candidate());
    let backup = history.join("previous");
    fs::rename(&checkpoint, &backup).unwrap();
    symlink(&backup, &checkpoint).unwrap();
    assert!(registry.observe(&evidence, 91, 10).is_err());
    assert_eq!(fs::read(store.join(NAME)).unwrap(), b"data");
}

#[test]
fn unavailable_history_blocks_new_owners_until_reset_without_losing_roots() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let records = entries(std::slice::from_ref(&object));
    let evidence = inventory(&records);
    registry.observe(&evidence, 1, 10).unwrap();
    let history = store.join(".mise-pkg-roots-v1/grace-v1");
    fs::write(history.join("checkpoint"), b"damaged").unwrap();
    assert!(registry.observe(&evidence, 20, 10).is_err());
    // Writers only need to record use, never to decode the checkpoint.
    let id = registry.record_installation(&object).unwrap();
    fs::rename(&history, temp.path().join("old-history")).unwrap();
    fs::write(&history, b"unexpected").unwrap();
    assert!(registry.lease(&object).is_err());
    assert!(registry.start_application(&object).is_err());
    assert!(registry.record_installation(&object).is_err());
    // With all activity stopped, set aside only the broken history.
    fs::rename(&history, temp.path().join("broken")).unwrap();
    let reopened = Registry::open(&store).unwrap();
    let plan = reopened.observe(&evidence, 30, 10).unwrap();
    assert_eq!(
        plan.objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Receipt)])
    );
    reopened.retire_installation(&object, &id).unwrap();
    let next = reopened.observe(&evidence, 40, 10).unwrap();
    assert_eq!(next.objects[0].unreferenced_since, Some(40));
    assert!(!next.objects[0].is_candidate());
}
