use super::*;

#[test]
fn locked_order_rechecks_live_roots_and_grace_after_each_preview() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    // Put the dependent last in path order, so path order would be unsafe.
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dependent = Cache::signed(DEP, ROOT, &bytes, &bytes);
    let library = fixture();
    let client = &dependent.client;
    let install = registry
        .install(client, DEP, |key| {
            Ok(if key.starts_with('0') {
                library.fetch(key)
            } else {
                dependent.fetch(key)
            })
        })
        .unwrap();
    let root = install.root().clone();
    let preview = |now| {
        registry.with_candidates(
            client,
            now,
            10,
            || Ok(vec![]),
            |plan, order| {
                assert_eq!(plan.objects.len(), 2);
                assert!(order.deferred.is_empty());
                Ok(order
                    .ordered
                    .iter()
                    .map(|o| o.store_path.clone())
                    .collect::<Vec<_>>())
            },
        )
    };
    assert!(preview(1)?.is_empty());
    drop(install);
    assert!(preview(2)?.is_empty());
    assert_eq!(preview(12)?, [DEP, ROOT]);

    let writer = Registry::open(&store)?;
    let lease = writer.lease(&root)?;
    assert!(preview(13)?.is_empty());
    assert!(preview(23)?.is_empty());
    let app = writer.start_application(&root).unwrap();
    drop(lease);
    assert!(preview(24)?.is_empty());
    assert!(preview(34)?.is_empty());
    app.finish()?;
    assert!(preview(35)?.is_empty());
    // Even use that begins and ends between observations interrupts grace.
    drop(writer.lease(&root)?);
    assert!(preview(45)?.is_empty());
    assert_eq!(preview(55)?, [DEP, ROOT]);
    let pin = Root {
        kind: RootKind::Pin,
        store_path: DEP,
        nar_hash: &root.nar_hash,
    };
    registry.with_candidates(
        client,
        56,
        10,
        || Ok(vec![pin]),
        |plan, order| {
            assert!(order.ordered.is_empty());
            assert!(
                plan.objects
                    .iter()
                    .all(|d| d.reasons.contains(&Reason::Root(pin)))
            );
            Ok(())
        },
    )?;
    assert!(preview(57)?.is_empty());
    assert_eq!(preview(67)?, [DEP, ROOT]);
    assert_eq!(fs::read(store.join(NAME))?, b"data");
    Ok(())
}

#[test]
fn locked_observation_excludes_writers_until_inspection_returns() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = fixture();
    let probe = || -> io::Result<()> {
        // Independent descriptor, same shared lock as a registering writer.
        let file = File::open(&store)?;
        assert!(matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        Ok(())
    };
    drop(
        registry
            .install(&cache.client, ROOT, |key| {
                let error = registry
                    .with_candidates(
                        &cache.client,
                        1,
                        0,
                        || panic!("must not consult external roots during install"),
                        |_, _| -> io::Result<()> { unreachable!() },
                    )
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                Ok(cache.fetch(key))
            })
            .unwrap(),
    );
    let error = registry
        .with_candidates(
            &cache.client,
            2,
            0,
            || {
                probe()?;
                Ok(vec![])
            },
            |_, order| {
                assert_eq!(order.ordered.len(), 1);
                probe()?;
                Err::<(), _>(io::Error::other("inspection stopped"))
            },
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "inspection stopped");
    assert_eq!(registry.objects(&cache.client)?.len(), 1);
    Ok(())
}

#[test]
fn locked_observation_refuses_incomplete_or_changed_evidence() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = fixture();
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );
    let metadata = store.join(".mise-pkg-roots-v1");
    let checkpoint = metadata.join("grace-v1/checkpoint");
    registry.with_candidates(
        &cache.client,
        1,
        0,
        || Ok(vec![]),
        |_, order| {
            assert_eq!(order.ordered.len(), 1);
            Ok(())
        },
    )?;
    let before = fs::read(&checkpoint)?;
    let check = |roots: io::Result<Vec<Root<'_>>>| {
        registry
            .with_candidates(
                &cache.client,
                2,
                0,
                || roots,
                |_, _| -> io::Result<()> { panic!("must not expose candidates") },
            )
            .unwrap_err()
    };
    check(Err(io::Error::other("unknown external owners")));
    check(Ok(vec![Root {
        kind: RootKind::Receipt,
        store_path: ROOT,
        nar_hash: "wrong",
    }]));
    let proof = metadata.join("narinfo-v1/00000000000000000000000000000000.narinfo");
    let signed = fs::read_to_string(&proof)?;
    fs::write(&proof, signed.replace("Sig: test:", "Sig: bad:"))?;
    check(Ok(vec![]));
    fs::write(&proof, signed)?;
    let object = store.join(NAME);
    fs::set_permissions(&object, fs::Permissions::from_mode(0o600))?;
    fs::write(&object, b"fake")?;
    fs::set_permissions(&object, fs::Permissions::from_mode(0o444))?;
    check(Ok(vec![]));
    assert_eq!(fs::read(checkpoint)?, before);
    Ok(())
}
