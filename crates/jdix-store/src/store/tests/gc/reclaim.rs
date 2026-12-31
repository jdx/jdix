use super::*;
use crate::gc::{INTERRUPT, Reclaimed};

mod recovery;

const TRASH: &str = ".mise-pkg-reclaim-v1";
const RECORD: &str = ".mise-pkg-roots-v1/reclaim-v1/record";

fn package() -> Cache {
    let bytes = tree("bin", "bin");
    Cache::new(&bytes, &bytes)
}

fn install(registry: &Registry, cache: &Cache) -> Object {
    registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .unwrap()
        .root()
        .clone()
}

#[test]
fn an_object_of_a_cache_without_file_fields_is_kept_and_reclaimed() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package().without_file_fields();
    let object = install(&registry, &cache);
    // What the store kept of the narinfo can be read again.
    let lease = registry.lease(&object)?;
    let reclaim = |now| registry.reclaim(&cache.client, now, 0, 1, || Ok(vec![]));
    assert_eq!(reclaim(1)?.objects, 0);
    drop(lease);
    assert_eq!(registry.objects(&cache.client)?, [object]);
    assert_eq!(reclaim(2)?.objects, 1);
    assert!(!store.join(NAME).try_exists()?);
    Ok(())
}

#[test]
fn committed_prefix_preserves_unrelated_ages_and_rechecks_consumers() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dependent = Cache::signed(DEP, ROOT, &bytes, &bytes);
    let guard = registry
        .install(&dependent.client, DEP, |key| {
            Ok(if key.starts_with('0') {
                library.fetch(key)
            } else {
                dependent.fetch(key)
            })
        })
        .unwrap();
    let output = guard.root().clone();
    let dependency = guard.objects()[1].object.clone();
    let run = |now, limit| registry.reclaim(&dependent.client, now, 10, limit, || Ok(vec![]));
    assert_eq!(run(1, 2)?.objects, 0);
    drop(guard);
    assert_eq!(run(2, 2)?.objects, 0);
    assert_eq!(
        run(12, 1)?,
        Reclaimed {
            objects: 1,
            nar_bytes: output.nar_size,
            foreign: vec![],
            unverifiable: vec![],
        }
    );
    assert_eq!(
        registry.objects(&library.client)?,
        std::slice::from_ref(&dependency)
    );
    assert_eq!(run(13, 1)?.objects, 1);
    assert!(registry.objects(&library.client)?.is_empty());
    assert!(registry.lease(&output).is_err());
    let reinstalled = install(&registry, &library);
    assert_eq!(reinstalled, dependency);
    assert_eq!(run(14, 1)?.objects, 0);
    let lease = registry.lease(&dependency)?;
    assert_eq!(run(24, 1)?.objects, 0);
    let app = registry.start_application(&dependency).unwrap();
    drop(lease);
    assert_eq!(run(35, 1)?.objects, 0);
    let id = registry.record_installation(&dependency).unwrap();
    app.finish()?;
    assert_eq!(run(46, 1)?.objects, 0);
    registry.retire_installation(&dependency, &id)?;
    assert_eq!(run(47, 1)?.objects, 0);
    let pin = Root {
        kind: RootKind::Pin,
        store_path: ROOT,
        nar_hash: &dependency.nar_hash,
    };
    assert_eq!(
        registry
            .reclaim(&library.client, 57, 10, 1, || Ok(vec![pin]))?
            .objects,
        0
    );
    assert_eq!(run(58, 1)?.objects, 0);
    registry.pin(&dependency)?;
    assert_eq!(run(68, 1)?.objects, 0);
    assert_eq!(fs::read(store.join(NAME))?, b"data");
    Ok(())
}

#[test]
fn competing_reader_cannot_get_a_lease_on_a_reclaimed_tree() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    std::thread::scope(|scope| -> io::Result<()> {
        let (entered, wait) = std::sync::mpsc::sync_channel(0);
        let (resume, proceed) = std::sync::mpsc::sync_channel(0);
        let registry = &registry;
        let cache = &cache;
        let gc = scope.spawn(move || {
            registry.reclaim(&cache.client, 1, 0, 1, || {
                entered.send(()).unwrap();
                proceed.recv().unwrap();
                Ok(vec![])
            })
        });
        wait.recv().unwrap();
        let locked = File::open(&store)?.try_lock_shared();
        resume.send(()).unwrap();
        assert!(matches!(locked, Err(fs::TryLockError::WouldBlock)));
        assert_eq!(
            registry.lease(&object).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(gc.join().unwrap()?.objects, 1);
        Ok(())
    })?;
    assert!(!store.join(NAME).try_exists()?);
    assert!(!store.join(TRASH).try_exists()?);
    assert!(!store.join(RECORD).parent().unwrap().try_exists()?);
    Ok(())
}

#[test]
fn bad_inputs_and_an_active_publisher_veto_the_entire_batch() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = fixture();
    let object = install(&registry, &cache);
    let run = || registry.reclaim(&cache.client, 1, 0, 2, || Ok(vec![]));
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    drop(
        registry
            .install(&dep.client, DEP, |key| {
                assert_eq!(run().unwrap_err().kind(), io::ErrorKind::WouldBlock);
                Ok(dep.fetch(key))
            })
            .unwrap(),
    );
    assert!(
        registry
            .reclaim(&cache.client, 1, 0, 2, || Err(io::Error::other(
                "missing usage"
            )))
            .is_err()
    );
    assert!(
        registry
            .reclaim(&cache.client, 1, 0, 2, || Ok(vec![Root {
                kind: RootKind::Receipt,
                store_path: ROOT,
                nar_hash: "wrong"
            }]))
            .is_err()
    );
    let unknown = store.join(TRASH);
    fs::write(&unknown, b"foreign")?;
    assert!(run().is_err());
    assert_eq!(fs::read(&unknown)?, b"foreign");
    fs::remove_file(unknown)?;
    let proof =
        store.join(".mise-pkg-roots-v1/narinfo-v1/11111111111111111111111111111111.narinfo");
    let signed = fs::read_to_string(&proof)?;
    fs::write(&proof, signed.replace("Sig: test:", "Sig: bad:"))?;
    assert!(run().is_err());
    fs::write(proof, signed)?;
    let data = store.join(DEP.strip_prefix(PREFIX).unwrap());
    fs::set_permissions(&data, fs::Permissions::from_mode(0o600))?;
    fs::write(&data, b"bad!")?;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o444))?;
    assert!(run().is_err());
    assert_eq!(fs::read(&data)?, b"bad!");
    assert_eq!(fs::read(store.join(NAME))?, b"data");
    assert!(registry.lease(&object).is_ok());
    assert!(!store.join(RECORD).try_exists()?);
    Ok(())
}

// References come from signed proofs, so a retained object's bytes cannot
// make removing an unrelated object unsafe. Only selected objects are hashed.
#[test]
fn damage_inside_a_retained_object_never_blocks_unrelated_reclamation() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let kept = package();
    let object = install(&registry, &kept);
    registry.pin(&object)?;
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    drop(
        registry
            .install(&dep.client, DEP, |key| Ok(dep.fetch(key)))
            .unwrap(),
    );
    // Edit a file below the pinned root, keeping every checked root field.
    let root = store.join(NAME);
    let inner = root.join("bin");
    let link = inner.symlink_metadata()?.is_symlink();
    let target = if link {
        root.join("edited")
    } else {
        inner.clone()
    };
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    if link {
        fs::write(&target, b"foreign")?;
    } else {
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        fs::write(&target, b"foreign")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o555))?;
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555))?;
    let restamp = File::open(&root)?;
    restamp.set_times(
        fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
    )?;
    drop(restamp);

    let candidates = registry.with_candidates(
        &kept.client,
        1,
        0,
        || Ok(vec![]),
        |plan, order| {
            assert!(
                !plan
                    .objects
                    .iter()
                    .find(|d| d.object == &object)
                    .unwrap()
                    .is_candidate()
            );
            Ok(order
                .ordered
                .iter()
                .map(|o| o.store_path.clone())
                .collect::<Vec<_>>())
        },
    )?;
    assert_eq!(candidates, [DEP]);
    let reclaimed = registry.reclaim(&kept.client, 1, 0, 8, || Ok(vec![]))?;
    assert_eq!(reclaimed.objects, 1);
    assert!(!store.join(DEP.strip_prefix(PREFIX).unwrap()).try_exists()?);
    assert_eq!(fs::read(&target)?, b"foreign");
    // A new durable root still hashes the damaged tree and fails closed.
    assert!(registry.pin(&object).is_err());
    Ok(())
}

// The batch is hashed before the journal or any rename, so a damaged
// selection leaves every object in place, including undamaged candidates.
#[test]
fn a_damaged_selection_stops_reclamation_before_any_removal() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let first = package();
    install(&registry, &first);
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    drop(
        registry
            .install(&dep.client, DEP, |key| Ok(dep.fetch(key)))
            .unwrap(),
    );
    let data = store.join(DEP.strip_prefix(PREFIX).unwrap());
    fs::set_permissions(&data, fs::Permissions::from_mode(0o600))?;
    fs::write(&data, b"bad!")?;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o444))?;
    let restamp = File::open(&data)?;
    restamp.set_times(
        fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
    )?;
    drop(restamp);
    assert!(
        registry
            .reclaim(&first.client, 2, 0, 8, || Ok(vec![]))
            .is_err()
    );
    assert_eq!(fs::read(&data)?, b"bad!");
    assert!(store.join(NAME).try_exists()?);
    assert!(!store.join(RECORD).parent().unwrap().try_exists()?);
    assert!(!store.join(TRASH).try_exists()?);
    // The dry run hashes every candidate and refuses too.
    assert!(
        registry
            .with_candidates(&first.client, 3, 0, || Ok(vec![]), |_, _| Ok(()))
            .is_err()
    );
    // A refused observation never advances grace history.
    let checkpoint = store.join(".mise-pkg-roots-v1/grace-v1/checkpoint");
    assert!(!checkpoint.try_exists()?);
    Ok(())
}

#[test]
fn a_local_output_keeps_what_it_names_and_never_stops_reclaim() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let object = install(&registry, &library);
    // An output built here, with no signed proof, that names the library.
    let local = store.join("11111111111111111111111111111111-local");
    fs::DirBuilder::new().mode(0o755).create(&local)?;
    fs::write(local.join("run"), format!("#!/bin/sh\nexec {ROOT}/bin\n"))?;
    let run = |now| registry.reclaim(&library.client, now, 0, 10, || Ok(vec![]));
    assert_eq!(run(1)?.objects, 0);
    assert_eq!(run(2)?.objects, 0);
    assert_eq!(
        registry.objects(&library.client)?,
        std::slice::from_ref(&object)
    );
    // Once it names nothing, the library is garbage. The local output
    // stays.
    fs::write(local.join("run"), "#!/bin/sh\n")?;
    let mut reclaimed = run(3)?.objects;
    reclaimed += run(4)?.objects;
    assert_eq!(reclaimed, 1);
    assert!(registry.objects(&library.client)?.is_empty());
    assert!(!store.join(NAME).exists());
    assert!(local.join("run").is_file());
    Ok(())
}

const LOCAL_DEP: &str = "/nix/store/22222222222222222222222222222222-local-dep";
const LOCAL_TOP: &str = "/nix/store/33333333333333333333333333333333-local-top";
const LOCAL_UNUSED: &str = "/nix/store/44444444444444444444444444444444-local-unused";
const LOCAL_CHAIN: &str = "/nix/store/55555555555555555555555555555555-local-chain";

/// Import a local output, a file holding `contents`, as
/// [crate::system::SystemStore::import_nar] does. Returns its NAR hash.
fn import_local(store: &Path, path: &str, contents: &str) -> io::Result<String> {
    import_local_with(store, path, contents, &[])
}

/// [import_local], with the references a build reported.
fn import_local_with(
    store: &Path,
    path: &str,
    contents: &str,
    references: &[String],
) -> io::Result<String> {
    let archive = nar(&["(", "type", "regular", "contents", contents, ")"]);
    let mut hash = String::from("sha256:");
    let digest: [u8; 32] = sha2::Sha256::digest(&archive).into();
    crate::identity::append_nix32(&mut hash, &digest);
    let expected = (archive.len() as u64, hash.as_str());
    crate::store::import_verbatim(store, || Ok(()), path, expected, references, &archive[..])?;
    Ok(hash)
}

fn name_of(path: &str) -> &str {
    path.strip_prefix(PREFIX).unwrap()
}

/// Reclaim until nothing more goes. Returns how many objects went.
fn reclaim_all<'a>(
    registry: &Registry,
    client: &crate::Client,
    now: &mut u64,
    roots: &[Root<'a>],
) -> io::Result<usize> {
    let mut total = 0;
    let mut idle = 0;
    while idle < 3 {
        *now += 1;
        let reclaimed = registry.reclaim(client, *now, 0, 10, || Ok(roots.to_vec()))?;
        total += reclaimed.objects;
        idle = if reclaimed.objects == 0 { idle + 1 } else { 0 };
    }
    Ok(total)
}

#[test]
fn an_unused_local_output_is_removed_and_a_rooted_one_kept_with_what_it_names() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let object = install(&registry, &library);
    // Two local outputs, the top one naming the other, which names the
    // signed library, and one more that nothing uses.
    import_local(&store, LOCAL_DEP, &format!("exec {ROOT}/bin"))?;
    let top = import_local(&store, LOCAL_TOP, &format!("exec {LOCAL_DEP}"))?;
    import_local(&store, LOCAL_UNUSED, &format!("exec {ROOT}/bin"))?;
    let objects = registry.objects(&library.client)?;
    let paths: Vec<_> = objects.iter().map(|o| o.store_path.as_str()).collect();
    assert_eq!(paths, [ROOT, LOCAL_DEP, LOCAL_TOP, LOCAL_UNUSED]);
    assert_eq!(objects[1].references, [ROOT]);
    assert_eq!(objects[2].references, [LOCAL_DEP]);
    let root = Root {
        kind: RootKind::Receipt,
        store_path: LOCAL_TOP,
        nar_hash: &top,
    };
    let mut now = 0;
    assert_eq!(
        reclaim_all(&registry, &library.client, &mut now, &[root])?,
        1
    );
    assert!(!store.join(name_of(LOCAL_UNUSED)).exists());
    for path in [ROOT, LOCAL_DEP, LOCAL_TOP] {
        assert!(store.join(name_of(path)).exists(), "{path}");
    }
    // Once nothing roots the top one, all of it goes.
    assert_eq!(reclaim_all(&registry, &library.client, &mut now, &[])?, 3);
    assert!(registry.objects(&library.client)?.is_empty());
    // Reimported, it is recorded again.
    import_local(&store, LOCAL_UNUSED, "unused")?;
    assert_eq!(registry.objects(&library.client)?.len(), 1);
    assert_eq!(reclaim_all(&registry, &library.client, &mut now, &[])?, 1);
    assert_eq!(object.store_path, ROOT);
    Ok(())
}

#[test]
fn a_local_output_without_a_sound_record_is_kept_and_never_stops_reclaim() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    install(&registry, &library);
    // An unrecorded entry, as from before records, and a recorded output
    // naming it, which names the library too.
    fs::write(store.join(name_of(LOCAL_DEP)), "unrecorded")?;
    import_local(&store, LOCAL_TOP, &format!("{LOCAL_DEP} {ROOT}"))?;
    // Recorded, naming only a recorded output, but that one is not sound.
    import_local(&store, LOCAL_CHAIN, LOCAL_TOP)?;
    // A recorded output whose entry was replaced since.
    import_local(&store, LOCAL_UNUSED, "unused")?;
    let replaced = store.join(name_of(LOCAL_UNUSED));
    fs::copy(&replaced, tmp.path().join("copy"))?;
    // The same bytes and times, at a new inode.
    File::open(tmp.path().join("copy"))?
        .set_modified(fs::symlink_metadata(&replaced)?.modified()?)?;
    fs::remove_file(&replaced)?;
    fs::rename(tmp.path().join("copy"), &replaced)?;
    assert_eq!(
        registry.objects(&library.client)?,
        [identity(&library)],
        "only the signed library is sound"
    );
    let mut now = 0;
    assert_eq!(reclaim_all(&registry, &library.client, &mut now, &[])?, 0);
    for path in [ROOT, LOCAL_DEP, LOCAL_TOP, LOCAL_UNUSED, LOCAL_CHAIN] {
        assert!(store.join(name_of(path)).exists(), "{path}");
    }
    // Reimporting records the replaced entry, which then goes.
    import_local(&store, LOCAL_UNUSED, "unused")?;
    assert_eq!(reclaim_all(&registry, &library.client, &mut now, &[])?, 1);
    assert!(!replaced.exists());
    Ok(())
}

#[test]
fn a_rooted_local_output_without_a_sound_record_never_stops_reclaim() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    import_local(&store, LOCAL_UNUSED, "unused")?;
    import_local(&store, LOCAL_DEP, "dep")?;
    let leased = registry.local(LOCAL_UNUSED)?.unwrap();
    let lease = registry.lease(&leased)?;
    // The leased entry is replaced, the same bytes at a new inode, so its
    // record no longer describes it.
    let replaced = store.join(name_of(LOCAL_UNUSED));
    fs::copy(&replaced, tmp.path().join("copy"))?;
    fs::remove_file(&replaced)?;
    fs::rename(tmp.path().join("copy"), &replaced)?;
    // The leased one is kept, and reclaim still removes the unused one,
    // with the caller rooting it too, as a built output's report does.
    let caller = Root {
        kind: RootKind::Receipt,
        store_path: LOCAL_UNUSED,
        nar_hash: &leased.nar_hash,
    };
    let mut now = 0;
    assert_eq!(
        reclaim_all(&registry, &library.client, &mut now, &[caller])?,
        1
    );
    assert!(replaced.exists());
    assert!(!store.join(name_of(LOCAL_DEP)).exists());
    drop(lease);
    Ok(())
}

#[test]
fn a_caller_inventory_without_a_recorded_local_output_keeps_what_it_names() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let object = install(&registry, &library);
    // A recorded output naming the library, which a caller's signed
    // inventory leaves out.
    import_local(&store, LOCAL_TOP, &format!("exec {ROOT}/bin"))?;
    let entries = [Entry {
        object: &object,
        unreferenced_since: Some(0),
    }];
    let plan = registry.plan(&inventory(&entries), 1, 0)?;
    assert_eq!(plan.objects.len(), 1);
    assert!(!plan.objects[0].is_candidate(), "{plan:?}");
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let observed = registry.observe(&inventory(&entries), 1, 0)?;
    assert!(!observed.objects[0].is_candidate(), "{observed:?}");
    Ok(())
}

#[test]
fn an_output_imported_before_what_it_references_keeps_it() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    // The top one is imported first, as a closure is, root first. Nothing
    // in its bytes names the other, which only its build saw.
    let top = import_local_with(&store, LOCAL_TOP, "top", &[LOCAL_DEP.to_owned()])?;
    let root = Root {
        kind: RootKind::Receipt,
        store_path: LOCAL_TOP,
        nar_hash: &top,
    };
    let mut now = 0;
    assert_eq!(
        reclaim_all(&registry, &library.client, &mut now, &[root])?,
        0
    );
    import_local(&store, LOCAL_DEP, "dep")?;
    // Only the top one is rooted, and what it references stays.
    assert_eq!(
        reclaim_all(&registry, &library.client, &mut now, &[root])?,
        0
    );
    assert!(store.join(name_of(LOCAL_DEP)).exists());
    let objects = registry.objects(&library.client)?;
    let top_object = objects.iter().find(|o| o.store_path == LOCAL_TOP).unwrap();
    assert_eq!(top_object.references, [LOCAL_DEP]);
    // An import that declares a reference the record lacks, as after a
    // first import that declared none, adds it.
    import_local(&store, LOCAL_UNUSED, "unused")?;
    import_local_with(&store, LOCAL_UNUSED, "unused", &[LOCAL_DEP.to_owned()])?;
    let objects = registry.objects(&library.client)?;
    let unused = objects
        .iter()
        .find(|o| o.store_path == LOCAL_UNUSED)
        .unwrap();
    assert_eq!(unused.references, [LOCAL_DEP]);
    let objects = registry.objects(&library.client)?;
    let top_object = objects.iter().find(|o| o.store_path == LOCAL_TOP).unwrap();
    // A warm import never rewrites the record roots were taken against.
    let lease = registry.lease(top_object)?;
    import_local_with(&store, LOCAL_TOP, "top", &[])?;
    assert_eq!(
        reclaim_all(&registry, &library.client, &mut now, &[root])?,
        1,
        "only the unrooted one goes"
    );
    drop(lease);
    assert_eq!(reclaim_all(&registry, &library.client, &mut now, &[])?, 2);
    Ok(())
}

#[test]
fn an_interrupted_removal_recovers_after_a_signed_install_at_its_name() -> io::Result<()> {
    for phase in ["prepared", "renamed", "unlinked", "purged"] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let registry = Registry::initialize(&store)?;
        let library = fixture();
        // A local output at the library's name, with its bytes, removal of
        // which stops. A signed install then takes the name, warm when the
        // entry is still there.
        import_local(&store, ROOT, "data")?;
        thread_local!(static PHASE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") });
        PHASE.set(phase);
        INTERRUPT.set(|now| {
            if PHASE.get() == now {
                return Err(io::Error::other("interrupted"));
            }
            Ok(())
        });
        let interrupted = registry.reclaim(&library.client, 1, 0, 10, || Ok(vec![]));
        INTERRUPT.set(|_| Ok(()));
        assert!(interrupted.is_err(), "{phase}");
        // The signed library takes the name before recovery, and is
        // rooted, so only recovery can drop the stale record.
        let signed = install(&registry, &library);
        let root = Root {
            kind: RootKind::Receipt,
            store_path: ROOT,
            nar_hash: &signed.nar_hash,
        };
        let mut now = 1;
        assert_eq!(
            reclaim_all(&registry, &library.client, &mut now, &[root])?,
            0,
            "{phase}"
        );
        assert!(store.join(name_of(ROOT)).exists(), "{phase}");
        assert!(!store.join(TRASH).try_exists()?, "{phase}");
        let records = store.join(".mise-pkg-roots-v1/local-v1");
        assert_eq!(fs::read_dir(&records)?.count(), 0, "{phase}");
    }
    Ok(())
}

#[test]
fn an_interrupted_removal_keeps_the_record_of_an_identical_reimport() -> io::Result<()> {
    for phase in ["renamed", "unlinked", "purged"] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let registry = Registry::initialize(&store)?;
        let library = fixture();
        // The top one names the other only in what its build reported.
        let dep = [LOCAL_DEP.to_owned()];
        import_local(&store, LOCAL_DEP, "dep")?;
        let top = import_local_with(&store, LOCAL_TOP, "top", &dep)?;
        thread_local!(static PHASE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") });
        PHASE.set(phase);
        INTERRUPT.set(|now| {
            if PHASE.get() == now {
                return Err(io::Error::other("interrupted"));
            }
            Ok(())
        });
        // The top one goes first, as the other is referenced.
        let interrupted = registry.reclaim(&library.client, 1, 0, 10, || Ok(vec![]));
        INTERRUPT.set(|_| Ok(()));
        assert!(interrupted.is_err(), "{phase}");
        assert!(!store.join(name_of(LOCAL_TOP)).exists(), "{phase}");
        // The same bytes and references are imported again, and rooted.
        assert_eq!(import_local_with(&store, LOCAL_TOP, "top", &dep)?, top);
        let root = Root {
            kind: RootKind::Receipt,
            store_path: LOCAL_TOP,
            nar_hash: &top,
        };
        let mut now = 1;
        assert_eq!(
            reclaim_all(&registry, &library.client, &mut now, &[root])?,
            0,
            "{phase}"
        );
        assert!(!store.join(TRASH).try_exists()?, "{phase}");
        assert!(store.join(name_of(LOCAL_DEP)).exists(), "{phase}");
        let objects = registry.objects(&library.client)?;
        let top_object = objects.iter().find(|o| o.store_path == LOCAL_TOP).unwrap();
        assert_eq!(top_object.references, dep, "{phase}");
    }
    Ok(())
}

#[test]
fn a_detach_that_stopped_before_its_rename_is_resealed() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    INTERRUPT.set(|now| match now {
        "prepared" => Err(io::Error::other("interrupted")),
        _ => Ok(()),
    });
    let interrupted = registry.reclaim(&cache.client, 1, 0, 10, || Ok(vec![]));
    INTERRUPT.set(|_| Ok(()));
    assert!(interrupted.is_err());
    // As left on macOS 15 when the process dies with the entry opened up.
    let path = store.join(name_of(&object.store_path));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    registry.reclaim(&cache.client, 1, 0, 0, || Ok(vec![]))?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o555);
    assert_eq!(registry.objects(&cache.client)?.len(), 1);
    Ok(())
}

#[test]
fn recovery_leaves_the_same_inode_with_other_contents_as_it_is() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    INTERRUPT.set(|now| match now {
        "prepared" => Err(io::Error::other("interrupted")),
        _ => Ok(()),
    });
    let interrupted = registry.reclaim(&cache.client, 1, 0, 10, || Ok(vec![]));
    INTERRUPT.set(|_| Ok(()));
    assert!(interrupted.is_err());
    // Stands in for a later directory that was given the freed inode.
    let path = store.join(name_of(&object.store_path));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    fs::write(path.join("new"), "being built")?;
    // What the live snapshot makes of it is not under test.
    let _ = registry.reclaim(&cache.client, 1, 0, 0, || Ok(vec![]));
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o755);
    // Recovery got as far as retiring the journal.
    assert!(!store.join(".mise-pkg-roots-v1/reclaim-v1").exists());
    Ok(())
}

#[test]
fn recovery_leaves_a_later_directory_at_the_name_as_it_is() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    INTERRUPT.set(|now| match now {
        "purged" => Err(io::Error::other("interrupted")),
        _ => Ok(()),
    });
    let interrupted = registry.reclaim(&cache.client, 1, 0, 10, || Ok(vec![]));
    INTERRUPT.set(|_| Ok(()));
    assert!(interrupted.is_err());
    // A build that claimed the vacated name is writing there.
    let path = store.join(name_of(&object.store_path));
    fs::create_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    // What the live snapshot makes of it is not under test.
    let _ = registry.reclaim(&cache.client, 1, 0, 0, || Ok(vec![]));
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o755);
    // Recovery got as far as retiring the journal.
    assert!(!store.join(".mise-pkg-roots-v1/reclaim-v1").exists());
    Ok(())
}

#[test]
fn a_record_the_reader_would_refuse_is_never_written() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    Registry::initialize(&store)?;
    // Enough valid references to pass the 16 MiB a record may hold.
    let references: Vec<String> = (0..80_000)
        .map(|i| format!("/nix/store/{}-{i:0>180}", "1".repeat(32)))
        .collect();
    let error = import_local_with(&store, LOCAL_UNUSED, "unused", &references).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    let records = store.join(".mise-pkg-roots-v1/local-v1");
    assert_eq!(fs::read_dir(&records).map_or(0, |d| d.count()), 0);
    Ok(())
}

#[test]
fn an_interrupted_local_removal_recovers_after_a_reimport() -> io::Result<()> {
    for phase in ["staged", "prepared", "renamed", "unlinked", "purged"] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let registry = Registry::initialize(&store)?;
        let library = fixture();
        import_local(&store, LOCAL_UNUSED, "unused")?;
        INTERRUPT.set(|_| Ok(()));
        thread_local!(static PHASE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") });
        PHASE.set(phase);
        INTERRUPT.set(|now| {
            if PHASE.get() == now {
                return Err(io::Error::other("interrupted"));
            }
            Ok(())
        });
        let interrupted = registry.reclaim(&library.client, 1, 0, 10, || Ok(vec![]));
        INTERRUPT.set(|_| Ok(()));
        assert!(interrupted.is_err(), "{phase}");
        // Once the entry is gone, it is imported again, other bytes at the
        // same path, and its record is replaced before recovery.
        let path = store.join(name_of(LOCAL_UNUSED));
        if !path.exists() {
            import_local(&store, LOCAL_UNUSED, "other bytes")?;
        }
        let mut now = 1;
        reclaim_all(&registry, &library.client, &mut now, &[])?;
        assert!(!store.join(TRASH).try_exists()?, "{phase}");
        assert!(!path.exists(), "{phase}");
        assert!(registry.objects(&library.client)?.is_empty(), "{phase}");
        let records = store.join(".mise-pkg-roots-v1/local-v1");
        assert_eq!(fs::read_dir(&records)?.count(), 0, "{phase}");
    }
    Ok(())
}

#[test]
fn an_import_drops_the_record_of_an_entry_that_is_gone() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    Registry::initialize(&store)?;
    import_local(&store, LOCAL_UNUSED, "unused")?;
    let records = store.join(".mise-pkg-roots-v1/local-v1");
    assert_eq!(fs::read_dir(&records)?.count(), 1);
    // The entry goes without its record. An import of other bytes there
    // publishes them, then fails before it records them, as a crash would.
    // The old record must not remain, where a reused inode could make it
    // look current.
    fs::remove_file(store.join(name_of(LOCAL_UNUSED)))?;
    let bogus = ["not a store path".to_owned()];
    import_local_with(&store, LOCAL_UNUSED, "other", &bogus).unwrap_err();
    assert!(store.join(name_of(LOCAL_UNUSED)).exists());
    assert_eq!(fs::read_dir(&records)?.count(), 0);
    Ok(())
}

#[test]
fn a_local_output_keeps_what_it_names_only_in_an_entry_name() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let object = install(&registry, &library);
    // Named only by an empty file's name, which is in the NAR too.
    let local = store.join("11111111111111111111111111111111-local");
    fs::DirBuilder::new().mode(0o755).create(&local)?;
    fs::write(local.join(NAME), "")?;
    let run = |now| registry.reclaim(&library.client, now, 0, 10, || Ok(vec![]));
    for now in 1..4 {
        assert_eq!(run(now)?.objects, 0);
    }
    assert_eq!(
        registry.objects(&library.client)?,
        std::slice::from_ref(&object)
    );
    Ok(())
}

#[test]
fn an_unlisted_store_entry_of_another_type_fails_closed() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let library = fixture();
    let object = install(&registry, &library);
    symlink(NAME, store.join("11111111111111111111111111111111-link"))?;
    let entries = [Entry {
        object: &object,
        unreferenced_since: None,
    }];
    let error = registry.plan(&inventory(&entries), 1, 0).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(registry.observe(&inventory(&entries), 1, 0).is_err());

    // A local build output whose root is an absolute `/nix/store/<dep>` link
    // is kept and retains the dependency it targets.
    fs::remove_file(store.join("11111111111111111111111111111111-link"))?;
    symlink(
        format!("{ROOT}/bin"),
        store.join("11111111111111111111111111111111-link"),
    )?;
    assert_eq!(
        registry
            .reclaim(&library.client, 1, 0, 10, || Ok(vec![]))?
            .objects,
        0
    );
    assert!(store.join(NAME).exists());
    Ok(())
}
