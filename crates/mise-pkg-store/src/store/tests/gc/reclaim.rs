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
fn committed_prefix_preserves_unrelated_ages_and_rechecks_consumers() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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

#[test]
fn a_local_output_keeps_what_it_names_only_in_an_entry_name() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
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
    let tmp = tempfile::tempdir()?;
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
    Ok(())
}
