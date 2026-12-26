use super::{
    BUSYBOX, BuildCache, Dirs, FakeCache, Node, OUT, PlanOptions, base, no_upstream, populate,
};
use jdix_store::source::Entry;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};

#[test]
fn directory_snapshot_keeps_logical_paths_and_rechecks_verbatim_bytes() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"#!/not/executed\n", &[BUSYBOX, OUT]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert!(plan.builds().is_empty() && plan.fetches().is_empty());
    let capture = || plan.execute_source_trusted(&mut BuildCache::default(), no_upstream);
    let snapshot = capture().unwrap();
    assert_eq!(plan.store_path(), OUT);
    let expected = format!("#!{BUSYBOX}/bin/sh\necho cached\n");
    assert_eq!(
        snapshot.index().unwrap().file("bin/hello").unwrap(),
        expected.as_bytes()
    );
    // Evaluation can also read the other objects of the runtime closure.
    let closure = snapshot.closure().unwrap();
    let object = closure.object(OUT).unwrap();
    assert_eq!(object.nar_hash, snapshot.index().unwrap().nix_nar_hash());
    assert_eq!(Some(&object.references), snapshot.references());
    let busybox = closure.object(BUSYBOX).unwrap();
    assert_eq!(busybox.path, dirs.store.join(base(BUSYBOX)));
    assert!(closure.object("/nix/store/unrelated").is_none());
    let file = dirs.store.join(base(OUT)).join("bin/hello");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file, b"changed").unwrap();
    assert!(capture().is_err());
    assert_eq!(
        snapshot.index().unwrap().file("bin/hello").unwrap(),
        expected.as_bytes()
    );
}

#[test]
fn a_captured_output_may_hold_more_link_text_than_an_input_and_is_still_checked() {
    // An input may hold 8 MiB. Nothing copies the targets of an output.
    const LINKS: usize = 2100;
    let target = |i: usize| format!("{i:04}{}", "/x".repeat(2000));
    // The fixture takes static names and targets.
    let link = |i: usize| -> (&'static str, Node) {
        (format!("{i:04}").leak(), Node::Link(target(i).leak()))
    };
    let mut cache = FakeCache::new();
    populate(&mut cache, b"#!/not/executed\n", &[BUSYBOX]);
    cache.add(OUT, Node::Dir((0..LINKS).map(link).collect()), &[]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    let capture = || plan.execute_source_trusted(&mut BuildCache::default(), no_upstream);
    let snapshot = capture().unwrap();
    let last = || {
        let source = snapshot.index().unwrap();
        let (_, entry) = source.resolve_metered("2099", false, |_| Ok(())).unwrap();
        assert_eq!(
            entry,
            Entry::Symlink {
                target: target(2099).as_bytes()
            }
        );
    };
    last();
    let out = dirs.store.join(base(OUT));
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
    let link = out.join("2099");
    fs::remove_file(&link).unwrap();
    // The same length, so only the digest can tell.
    symlink(target(2098), &link).unwrap();
    let error = capture().err().unwrap().to_string();
    assert!(error.contains("hash mismatch"), "{error}");
    last();
}

#[test]
fn directory_replay_rechecks_cached_bytes_and_exact_selection() {
    use jdix_nix_build::{LocalBuildReceipt, LocalFlake, RecordedPlan};

    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let producer = super::closure();
    let mut cache = FakeCache::new();
    populate(&mut cache, b"unused", &[BUSYBOX, OUT]);
    let client = cache.client();
    let dirs = Dirs::new();
    let mut answers = std::collections::HashMap::new();
    let plan = RecordedPlan::for_source(
        &root,
        &producer,
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| {
            let mut body = Vec::new();
            io::Read::read_to_end(&mut cache.fetch(key)?, &mut body)?;
            answers.insert(key.to_owned(), body.clone());
            Ok(io::Cursor::new(body))
        },
    )
    .unwrap();
    assert!(plan.plan().builds().is_empty() && plan.plan().fetches().is_empty());
    // Concurrent planning asks for the same things and reads the same source.
    let concurrent_dirs = Dirs::new();
    let concurrent = RecordedPlan::for_source_concurrent(
        &root,
        &producer,
        &client,
        concurrent_dirs.build_dirs(),
        PlanOptions::new(),
        |key| Ok(answers[key].as_slice()),
    )
    .unwrap();
    let (original, receipt) = plan.execute_source_trusted().unwrap();
    let (same, _) = concurrent.execute_source_trusted().unwrap();
    assert_eq!(same.nar_hash(), original.nar_hash());
    let path = dirs.builds.parent().unwrap().join("receipt");
    let pin = receipt.publish(&path).unwrap();
    assert!(LocalBuildReceipt::open(&path, [0; 32]).is_err());
    let saved = LocalBuildReceipt::open(&path, pin).unwrap();
    assert_eq!(saved.store_path(), OUT);
    assert!(matches!(
        saved.replay(
            &root,
            (&producer, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&dirs.prefix, &dirs.prefix),
        ),
        Err(jdix_nix_build::BuildError::Invalid(reason)) if reason.contains("selection mismatch")
    ));
    let replay = |root: &LocalFlake,
                  producer: &jdix_nix_eval::verified::FlakeClosure,
                  client: &super::Client| {
        saved.replay_source(
            root,
            producer,
            client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
    };
    let verified = replay(&root, &producer, &client).unwrap();
    assert_eq!(verified.nar(), original.nar());
    assert!(replay(&root, &producer, &super::Client::default()).is_err());

    let mut changed = producer.clone();
    changed.output_name = None;
    assert!(replay(&root, &changed, &client).is_err());
    changed.output_name = Some("other".into());
    changed
        .derivations
        .get_mut(&producer.drv_path)
        .unwrap()
        .outputs
        .insert("other".into(), OUT.into());
    assert!(replay(&root, &changed, &client).is_err());
    let mut changed = producer.clone();
    changed
        .derivations
        .get_mut(&producer.drv_path)
        .unwrap()
        .outputs
        .insert("out".into(), BUSYBOX.into());
    assert!(replay(&root, &changed, &client).is_err());
    fs::write(src.path().join("flake.nix"), "{ changed = true; }").unwrap();
    let other = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    assert!(replay(&other, &producer, &client).is_err());

    let file = dirs.store.join(base(OUT)).join("bin/hello");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file, b"changed").unwrap();
    assert!(replay(&root, &producer, &client).is_err());
    assert_eq!(
        verified.index().unwrap().file("bin/hello").unwrap(),
        format!("#!{BUSYBOX}/bin/sh\necho cached\n").as_bytes()
    );
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);
}

/// Restores that share what they checked look at a package once. A build looks itself.
#[test]
fn only_restores_reuse_what_an_earlier_one_checked() {
    use jdix_nix_build::{CheckedObjects, LocalFlake, RecordedPlan};

    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let producer = super::closure();
    let mut cache = FakeCache::new();
    let sh = Node::File(b"unused".to_vec(), true);
    let bin = Node::Dir(vec![("sh", sh)]);
    cache.add(BUSYBOX, Node::Dir(vec![("bin", bin)]), &[]);
    populate(&mut cache, b"unused", &[OUT]);
    let client = cache.client();
    let (dirs, signed) = (Dirs::new(), Dirs::new());
    let (checked, another) = (CheckedObjects::new(), CheckedObjects::new());
    let options = PlanOptions::new().with_signed_store(&signed.store);
    let plan = |options| {
        RecordedPlan::for_source(
            &root,
            &producer,
            &client,
            dirs.build_dirs(),
            options,
            |key| cache.fetch(key),
        )
    };
    let (_, receipt) = plan(options).unwrap().execute_source_trusted().unwrap();
    let restore = |options| {
        let dirs = dirs.build_dirs();
        receipt.replay_source(&root, &producer, &client, dirs, options)
    };
    let sharing = options.with_checked_objects(&checked);
    // Below the directory whose own times would show it.
    let object = signed.store.join(base(BUSYBOX));
    let file = object.join("bin/sh");
    let edit = || {
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&file, b"changed").unwrap();
    };
    // Unpack it again.
    let repair = || {
        jdix_relocate::remove_tree(&object).unwrap();
        plan(options).unwrap();
    };

    // What planning a build checks, it tells nobody.
    plan(sharing).unwrap();
    edit();
    assert!(restore(sharing).is_err());
    repair();

    // A build looks itself. So do others, and those that don't rely on a lock.
    let looks: [&dyn Fn() -> bool; 4] = [
        &|| plan(sharing).is_err(),
        &|| restore(sharing.with_present_sources()).is_err(),
        &|| restore(options.with_checked_objects(&another)).is_err(),
        &|| restore(options).is_err(),
    ];
    for (case, notices) in looks.iter().enumerate() {
        restore(sharing).unwrap();
        edit();
        restore(sharing).unwrap();
        assert!(notices(), "{case}");
        repair();
    }
    restore(sharing).unwrap();
    edit();
    assert!(plan(sharing).is_err());
    // What failed is not known afterwards, and a new object has to be checked.
    for _ in 0..2 {
        assert!(restore(sharing).is_err());
    }
    repair();
    restore(sharing).unwrap();
    repair();
    edit();
    assert!(restore(sharing).is_err());
    repair();

    // Also if only what comes after the plan fails, here reading the output.
    restore(sharing).unwrap();
    let output = signed.store.join(base(OUT)).join("bin/hello");
    let (good, mode) = (fs::read(&output).unwrap(), output.metadata().unwrap());
    fs::set_permissions(&output, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&output, b"changed").unwrap();
    edit();
    assert!(restore(sharing).is_err());
    fs::write(&output, good).unwrap();
    fs::set_permissions(&output, mode.permissions()).unwrap();
    assert!(restore(sharing).is_err());
}

#[test]
fn file_recording_requires_explicit_download_and_replays_offline() {
    use jdix_nix_build::{BuildError, LocalFlake, RecordedPlan};

    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(src.path(), |_| true).unwrap();
    let mut producer = super::closure();
    producer.drv_path = super::SRC_DRV.into();
    let cache = FakeCache::new();
    let dirs = Dirs::new();
    let plan = || {
        RecordedPlan::for_source(
            &root,
            &producer,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap()
    };
    assert!(matches!(
        plan().execute_source_trusted(),
        Err(BuildError::Unsupported(_))
    ));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    assert!(matches!(
        plan().execute_trusted_with_downloads(super::no_upstream, &dirs.prefix, &dirs.prefix),
        Err(BuildError::Invalid(reason)) if reason.contains("expected a package plan")
    ));
    let package = root
        .plan_recorded(
            &producer,
            "out",
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert!(matches!(
        package.execute_source_trusted_with_downloads(super::no_upstream),
        Err(BuildError::Invalid(reason)) if reason.contains("expected an evaluation source plan")
    ));
    let file = plan().execute_source_trusted_with_downloads(|url| {
        assert_eq!(url, super::SRC_URL);
        Ok(super::SRC_TEXT)
    });
    let (original, receipt) = file.unwrap();
    assert_eq!(original.index().unwrap().file("").unwrap(), super::SRC_TEXT);
    let replay = receipt
        .replay_source(
            &root,
            &producer,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new(),
        )
        .unwrap();
    assert_eq!(replay.nar(), original.nar());
    assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);
}
