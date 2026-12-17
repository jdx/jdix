use super::*;

#[test]
fn simultaneous_installs_keep_a_shared_root_live_through_publication() {
    let temp = tempfile::tempdir().unwrap();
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
    let temp = tempfile::tempdir().unwrap();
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
    let temp = tempfile::tempdir().unwrap();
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
    let temp = tempfile::tempdir().unwrap();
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
