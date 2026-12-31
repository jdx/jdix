use super::*;

#[test]
fn overlapping_applications_retain_only_their_reachable_closure() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let dependency = Cache::signed(DEP, "", &bytes, &bytes);
    let installed = root
        .client
        .install(ROOT, &store, |key| {
            Ok(if key.starts_with('1') {
                dependency.fetch(key)
            } else {
                root.fetch(key)
            })
        })
        .unwrap();
    let object = installed[0].object.clone();
    let dep = installed[1].object.clone();
    const OTHER: &str = "/nix/store/22222222222222222222222222222222-unrelated";
    let unrelated = Cache::signed(OTHER, "", &bytes, &bytes);
    let other = unrelated
        .client
        .install(OTHER, &store, |key| Ok(unrelated.fetch(key)))
        .unwrap()
        .remove(0)
        .object;
    let entries = [&object, &dep, &other].map(|object| Entry {
        object,
        unreferenced_since: None,
    });
    let snapshot = || {
        Registry::open(&store)
            .unwrap()
            .plan(&inventory(&entries), 1, 0)
            .unwrap()
    };
    let first = registry.start_application(&object).unwrap();
    let second = registry.start_application(&object).unwrap();
    first.finish().unwrap();
    let snapshot_while_running = snapshot();
    let decision = |path: &str| {
        snapshot_while_running
            .objects
            .iter()
            .find(|d| d.object.store_path == path)
            .unwrap()
    };
    for path in [ROOT, DEP] {
        assert_eq!(
            decision(path).reasons,
            BTreeSet::from([reason(&object, RootKind::Lease)])
        );
    }
    assert!(decision(OTHER).is_candidate());
    second.finish().unwrap();
    assert!(snapshot().objects.iter().all(|d| d.is_candidate()));
    assert_eq!(fs::read(store.join(NAME)).unwrap(), b"data");
}

#[test]
fn application_launcher_process() {
    if std::env::var_os("MISE_PKG_TEST_APP_CHILD").is_none() {
        return;
    }
    let registry = Registry::open(Path::new("store")).unwrap();
    let object = identity(&fixture());
    let _app = registry.start_application(&object).unwrap();
    // Simulate launcher death between spawn and wait.
    std::process::exit(0);
}

#[test]
fn lost_supervisor_cannot_release_a_surviving_application() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::gc::owner::application_launcher_process",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("MISE_PKG_TEST_APP_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    // An unrelated successful invocation must not clear the abandoned one.
    registry
        .start_application(&object)
        .unwrap()
        .finish()
        .unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: Some(0),
    }];
    let plan = Registry::open(&store)
        .unwrap()
        .plan(&inventory(&entries), u64::MAX, 0)
        .unwrap();
    assert_eq!(
        plan.objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Lease)])
    );
    assert_eq!(plan.objects[0].unreferenced_since, None);
}

#[test]
fn application_claims_are_checked_against_durable_roots_in_both_orders() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let original = fixture().install(&store).unwrap().remove(0).object;
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let changed = identity(&Cache::signed(ROOT, ROOT, &bytes, &bytes));
    let app = registry.start_application(&original).unwrap();
    assert!(registry.start_application(&changed).is_err());
    assert!(registry.pin(&changed).is_err());
    app.finish().unwrap();
    registry.pin(&changed).unwrap();
    assert!(registry.start_application(&original).is_err());
}

// A synthetic consumer with no registry handles and no inherited environment.
// Wait for the supervisor to finish its concurrency checks before reading again.
#[test]
fn application_consumer_process() {
    if std::env::var_os("MISE_PKG_TEST_APP_CONSUMER").is_none() {
        return;
    }
    let path = Path::new("store").join(NAME);
    assert_eq!(fs::read(&path).unwrap(), b"data");
    println!("\nconsumer ready");
    io::stdout().flush().unwrap();
    let mut request = String::new();
    io::stdin().read_line(&mut request).unwrap();
    assert_eq!(request.trim(), "finish");
    assert_eq!(fs::read(path).unwrap(), b"data");
}

#[test]
fn running_application_survives_warm_installs_and_repeated_plans() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let cache = fixture();
    let install = || cache.install(&store).unwrap();
    let object = install().remove(0).object;
    let app = registry.start_application(&object).unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let evidence = inventory(&entries);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::gc::owner::application_consumer_process",
            "--nocapture",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("MISE_PKG_TEST_APP_CONSUMER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let ready = (&mut output)
        .lines()
        .any(|line| line.unwrap() == "consumer ready");
    for now in 1..=3 {
        drop(install());
        let plan = Registry::open(&store)
            .unwrap()
            .plan(&evidence, now, 0)
            .unwrap();
        assert_eq!(
            plan.objects[0].reasons,
            BTreeSet::from([reason(&object, RootKind::Lease)])
        );
        assert!(child.try_wait().unwrap().is_none());
    }
    writeln!(child.stdin.take().unwrap(), "finish").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(ready);
    app.finish().unwrap();
    let after = registry.plan(&evidence, 4, 2).unwrap();
    assert_eq!(after.objects[0].unreferenced_since, Some(4));
    assert_eq!(after.objects[0].reasons, BTreeSet::from([Reason::Grace]));
}

#[test]
fn damaged_application_cannot_be_mistaken_for_an_idle_lease() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let app = registry.start_application(&object).unwrap();
    let directory = store.join(".mise-pkg-roots-v1");
    let active = fs::read_dir(&directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = fs::read_to_string(&active).unwrap();
    let root = text.splitn(3, '\n').nth(2).unwrap();
    let idle = directory.join(format!(
        "lease-{}",
        crate::identity::hex(&Sha256::digest(root.as_bytes()))
    ));
    fs::rename(&active, &idle).unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    assert!(registry.plan(&inventory(&entries), 1, 0).is_err());
    assert!(app.finish().is_err());

    // Recover the marker, retry the same handle, then replay that retirement.
    fs::rename(idle, active).unwrap();
    let reopened = Registry::open(&store).unwrap();
    let snapshot = || reopened.plan(&inventory(&entries), 1, 0).unwrap();
    assert!(!snapshot().objects[0].is_candidate());
    app.finish().unwrap();
    assert!(snapshot().objects[0].is_candidate());
    let next = registry.start_application(&object).unwrap();
    app.finish().unwrap();
    assert!(!snapshot().objects[0].is_candidate());
    next.finish().unwrap();
    assert!(snapshot().objects[0].is_candidate());
}

#[test]
fn retiring_one_prefix_cannot_clear_another_or_a_new_installation() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let snapshot = || {
        Registry::open(&store)
            .unwrap()
            .plan(&inventory(&entries), 20, 0)
            .unwrap()
    };
    let barrier = Barrier::new(2);
    let install = || {
        barrier.wait();
        registry.record_installation(&object).unwrap()
    };
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(install);
        (install(), other.join().unwrap())
    });
    assert_ne!(first, second);
    let reopened = Registry::open(&store).unwrap();
    reopened.retire_installation(&object, &first).unwrap();
    assert_eq!(
        snapshot().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Receipt)])
    );
    let app = reopened.start_application(&object).unwrap();
    reopened.retire_installation(&object, &second).unwrap();
    assert_eq!(
        snapshot().objects[0].reasons,
        BTreeSet::from([reason(&object, RootKind::Lease)])
    );
    app.finish().unwrap();
    assert!(snapshot().objects[0].is_candidate());

    let next = registry.record_installation(&object).unwrap();
    reopened.retire_installation(&object, &first).unwrap();
    assert!(!snapshot().objects[0].is_candidate());
    registry.retire_installation(&object, &next).unwrap();
    assert!(snapshot().objects[0].is_candidate());
    assert_eq!(fs::read(store.join(NAME)).unwrap(), b"data");
}

#[test]
fn invalid_retirements_and_retired_owners_cannot_affect_permanent_roots() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let id = registry.record_installation(&object).unwrap();
    let mut changed = object.clone();
    changed.references.push(ROOT.to_owned());
    assert!(registry.retire_installation(&changed, &id).is_err());
    for invalid in ["", "..", "abcdefghijklmn/.", "0123456789abcdefg"] {
        assert!(registry.retire_installation(&object, invalid).is_err());
    }
    assert!(registry.pin(&changed).is_err());
    registry.lease(&object).unwrap().record_receipt().unwrap();
    registry.pin(&object).unwrap();
    registry.retire_installation(&object, &id).unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let plan = registry.plan(&inventory(&entries), 2, 0).unwrap();
    assert_eq!(
        plan.objects[0].reasons,
        BTreeSet::from([
            reason(&object, RootKind::Receipt),
            reason(&object, RootKind::Pin)
        ])
    );
}

#[test]
fn failed_claim_sync_can_be_cancelled_without_releasing_a_retry() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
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
    for kind in [RootKind::Receipt, RootKind::Lease] {
        let failure = registry.fail_claim_sync(&object, kind);
        assert_eq!(
            snapshot().objects[0].reasons,
            BTreeSet::from([reason(&object, kind)])
        );
        let retry = registry.record_installation(&object).unwrap();
        failure.cancel().unwrap();
        failure.cancel().unwrap();
        assert_eq!(
            snapshot().objects[0].reasons,
            BTreeSet::from([reason(&object, RootKind::Receipt)])
        );
        registry.retire_installation(&object, &retry).unwrap();
        assert!(snapshot().objects[0].is_candidate());
    }
}

#[test]
fn retirement_history_is_only_read_for_the_requested_generation() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let snapshot = || registry.plan(&inventory(&entries), 1, 0);
    let first = registry.start_application(&object).unwrap();
    first.finish().unwrap();
    let directory = store.join(".mise-pkg-roots-v1");
    let history = directory.join("retired");
    let marker = fs::read_dir(&history).unwrap().next().unwrap().unwrap();
    let bytes = fs::read(marker.path()).unwrap();
    fs::write(marker.path(), b"changed").unwrap();
    assert!(first.finish().is_err());
    let second = registry.start_application(&object).unwrap();
    assert!(!snapshot().unwrap().objects[0].is_candidate());
    second.finish().unwrap();
    assert!(snapshot().unwrap().objects[0].is_candidate());
    fs::write(marker.path(), bytes).unwrap();
    fs::rename(marker.path(), directory.join(marker.file_name())).unwrap();
    first.finish().unwrap();
    assert!(snapshot().unwrap().objects[0].is_candidate());
    fs::rename(&history, temp.path().join("elsewhere")).unwrap();
    symlink(temp.path().join("elsewhere"), history).unwrap();
    assert!(snapshot().is_err());
    assert!(registry.start_application(&object).is_err());
    assert!(second.finish().is_err());
}

#[test]
fn interrupted_journal_process() {
    let Some(when) = std::env::var_os("MISE_PKG_TEST_JOURNAL_CHILD") else {
        return;
    };
    let registry = Registry::open(Path::new("store")).unwrap();
    let object = identity(&fixture());
    let _lease = registry.lease(&object).unwrap();
    registry
        .record_installation_with(&object, |id| {
            if when == "before" {
                std::process::exit(19);
            }
            let mut file = File::create_new("receipt")?;
            file.write_all(id.as_bytes())?;
            file.sync_all()?;
            File::open(".")?.sync_all()?;
            if when == "during" {
                std::process::exit(19);
            }
            Ok(())
        })
        .unwrap();
    std::process::exit(19);
}

#[test]
fn interrupted_journal_never_creates_an_unidentifiable_owner() {
    for when in ["before", "during", "after"] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        Registry::initialize(&store).unwrap();
        let object = fixture().install(&store).unwrap().remove(0).object;
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::gc::owner::interrupted_journal_process",
            ])
            .current_dir(temp.path())
            .env_clear()
            .env("MISE_PKG_TEST_JOURNAL_CHILD", when)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(19));
        let registry = Registry::open(&store).unwrap();
        let entries = [Entry {
            object: &object,
            unreferenced_since: None,
        }];
        let eligible =
            || registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate();
        assert_eq!(eligible(), when != "after");
        if when != "before" {
            let id = fs::read_to_string(temp.path().join("receipt")).unwrap();
            registry.retire_installation(&object, &id).unwrap();
            assert!(eligible());
            let next = registry.record_installation(&object).unwrap();
            assert_ne!(id, next);
            registry.retire_installation(&object, &id).unwrap();
            assert!(!eligible());
        }
    }
}

#[test]
fn failed_journal_write_leaves_only_an_inactive_generation() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let mut saved = String::new();
    let error = registry
        .record_installation_with(&object, |id| {
            saved = id.to_owned();
            assert_eq!(
                registry.plan(&inventory(&[]), 1, 0).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Err(io::Error::other("failed to sync receipt"))
        })
        .unwrap_err();
    error.cancel().unwrap();
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    assert!(registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate());
    registry.retire_installation(&object, &saved).unwrap();
}

#[test]
fn checking_a_generation_never_retires_it_and_allows_cleanup_retries() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    let object = fixture().install(&store).unwrap().remove(0).object;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let eligible = || registry.plan(&inventory(&entries), 1, 0).unwrap().objects[0].is_candidate();
    let id = registry.record_installation(&object).unwrap();
    let mut other = object.clone();
    other.references.push(ROOT.into());
    registry.check_installation(&object, &id).unwrap();
    assert!(registry.check_installation(&object, "").is_err());
    assert!(
        registry
            .check_installation(&object, "validbutnotfound")
            .is_err()
    );
    assert!(registry.check_installation(&other, &id).is_err());
    assert!(!eligible());
    registry.retire_installation(&object, &id).unwrap();
    registry.check_installation(&object, &id).unwrap();
    assert!(registry.check_installation(&other, &id).is_err());
    assert!(eligible());
}
