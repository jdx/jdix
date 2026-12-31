//! Prefixes that hard-link store files. A recorded object with extra links
//! is retained, an unrecorded one still fails closed, and a file edited
//! through a prefix is detected and can be repaired.
use super::*;
use crate::gc::INTERRUPT;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// A directory object with an executable file and a symlink.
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

fn reclaim(registry: &Registry, cache: &Cache, now: u64) -> io::Result<usize> {
    Ok(registry
        .reclaim(&cache.client, now, 0, 10, || Ok(vec![]))?
        .objects)
}

// A managed prefix that links the object's only regular file.
fn link(store: &Path, prefix: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(prefix)?;
    let linked = prefix.join("bin");
    fs::hard_link(store.join(NAME).join("bin"), &linked)?;
    Ok(linked)
}

fn reasons(registry: &Registry, cache: &Cache, object: &Object, now: u64) -> Vec<RootKind> {
    registry
        .with_candidates(
            &cache.client,
            now,
            0,
            || Ok(vec![]),
            |plan, _| {
                let decision = plan.objects.iter().find(|d| d.object == object).unwrap();
                Ok(decision
                    .reasons
                    .iter()
                    .filter_map(|reason| match reason {
                        Reason::Root(root) => Some(root.kind),
                        _ => None,
                    })
                    .collect())
            },
        )
        .unwrap()
}

// Two installs share a package: one checks it, while the other records that
// its files may be linked and links one.
#[test]
fn links_that_appear_during_a_check_need_a_record() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Meanwhile {
        Linked,
        Unrecorded,
        Edited,
        LooseMode,
    }
    use Meanwhile::*;
    let cache = package();
    for replay in [false, true] {
        for meanwhile in [Linked, Unrecorded, Edited, LooseMode] {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().canonicalize().unwrap().join("store");
            let registry = Registry::initialize(&store).unwrap();
            registry.enable_links().unwrap();
            let object = install(&registry, &cache);
            let prefix = temp.path().join("prefix");
            let (other, linking) = (Registry::open(&store).unwrap(), object.clone());
            let shared = store.clone();
            let action = move || {
                if meanwhile != Unrecorded {
                    assert_eq!(other.record_links(&[&linking]).unwrap(), [true]);
                }
                let file = link(&shared, &prefix).unwrap();
                let mode = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode));
                match meanwhile {
                    Edited => {
                        mode(0o755).unwrap();
                        fs::write(&file, "BIN").unwrap();
                        mode(0o555).unwrap();
                        // Only the hash can tell now.
                        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
                        let times = fs::FileTimes::new().set_modified(time);
                        File::open(&file).unwrap().set_times(times).unwrap();
                    }
                    LooseMode => mode(0o755).unwrap(),
                    _ => {}
                }
            };
            crate::store::tests::DURING_CHECK.set(Some(Box::new(action)));
            let checked = if replay {
                let infos = [(format!("{}.narinfo", &NAME[..32]), cache.info.clone())];
                let roots = [ROOT];
                let group = cache.client.replay_group(&roots, &store, infos.into());
                group.map(drop).map_err(|e| format!("{e:?}"))
            } else {
                let fetch = |key: &str| Ok(cache.fetch(key));
                let guard = registry.install(&cache.client, ROOT, fetch);
                guard.map(drop).map_err(|e| format!("{e:?}"))
            };
            assert!(crate::store::tests::DURING_CHECK.take().is_none());
            match meanwhile {
                Linked => checked.unwrap(),
                Unrecorded => {
                    let error = checked.unwrap_err();
                    assert!(error.contains("link count or permissions"), "{error}");
                }
                // The second check is a full one, and names the repair.
                Edited | LooseMode => {
                    let error = checked.unwrap_err();
                    assert!(error.contains("Registry::repair"), "{meanwhile:?}: {error}");
                }
            }
        }
    }
}

// A link record for other contents of a name refuses an install, whether it is
// there from the start or appears during the download.
#[test]
fn a_link_record_for_other_contents_stops_an_install() {
    let cache = package();
    for late in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap().join("store");
        let registry = Registry::initialize(&store).unwrap();
        registry.enable_links().unwrap();
        let record = store.join(".mise-pkg-roots-v1/links-v1").join(NAME);
        let conflict = || {
            fs::write(&record, format!("{}\n", "a".repeat(64))).unwrap();
            fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
        };
        if !late {
            conflict();
        }
        let mut downloaded = false;
        let installed = cache.client.install(ROOT, &store, |key| {
            if key.contains("nar/") {
                downloaded = true;
                conflict();
            }
            Ok(cache.fetch(key))
        });
        let error = format!("{:?}", installed.map(drop).unwrap_err());
        assert!(error.contains("conflicting link record"), "{error}");
        assert_eq!(downloaded, late);
        assert!(!store.join(NAME).exists());
    }
}

/// systemd's relative link to `/etc/environment` leads to another file from a
/// private store, which collecting the package neither reads nor changes.
#[test]
fn collection_never_follows_a_climbing_link() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("a/b/store");
    fs::create_dir_all(store.parent().unwrap())?;
    let decoy = tmp.path().join("a/etc/environment");
    fs::create_dir(decoy.parent().unwrap())?;
    fs::write(&decoy, "decoy")?;
    #[cfg(target_os = "linux")]
    let watch = Watch::new(&decoy);
    let bytes = tree("bin", "../../../etc/environment");
    let cache = Cache::new(&bytes, &bytes);
    let registry = Registry::initialize(&store)?;
    install(&registry, &cache);
    let link = store.join(NAME).join("link");
    assert_eq!(link.canonicalize()?, decoy.canonicalize()?);
    assert_eq!(reclaim(&registry, &cache, 1)?, 1);
    assert!(!store.join(NAME).exists());
    #[cfg(target_os = "linux")]
    assert!(!watch.touched());
    assert_eq!(fs::read(&decoy)?, b"decoy");
    Ok(())
}

/// Apple's SDK links to a folder link `.` in ncurses. Cleanup reads the link
/// again before it removes the object that has it, and only then the folder.
#[test]
fn an_object_that_links_to_a_folder_link_is_collected_before_its_dependency() -> io::Result<()> {
    for target in [format!("{DEP}/link"), format!("{DEP}/link/file")] {
        for limit in [1, 10] {
            let tmp = crate::temp::tempdir()?;
            let store = tmp.path().join("store");
            let registry = Registry::initialize(&store)?;
            let (root, dep) = (tree("bin", &target), tree("file", "."));
            let root = Cache::signed(ROOT, DEP, &root, &root);
            let dep = Cache::signed(DEP, "", &dep, &dep);
            let fetch = |key: &str| {
                let is_dep = key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n"));
                Ok(if is_dep { &dep } else { &root }.fetch(key))
            };
            let used = registry.install(&root.client, ROOT, fetch).unwrap();
            let paths = [store.join(NAME), store.join(&DEP[PREFIX.len()..])];
            let there = || [paths[0].exists(), paths[1].exists()];
            let collect = |now| {
                let reclaimed = registry.reclaim(&root.client, now, 0, limit, || Ok(vec![]))?;
                Ok::<_, io::Error>(reclaimed.objects)
            };
            // Nothing goes while it is in use.
            assert_eq!(collect(1)?, 0);
            assert_eq!(there(), [true, true]);
            drop(used);
            if limit == 1 {
                assert_eq!(collect(2)?, 1, "{target}");
                assert_eq!(there(), [false, true]);
                assert_eq!(collect(3)?, 1, "{target}");
            } else {
                assert_eq!(collect(2)?, 2, "{target}");
            }
            assert_eq!(there(), [false, false]);
        }
    }
    Ok(())
}

#[test]
fn a_recorded_linked_object_is_retained_until_its_prefix_is_removed() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    // Opting in is explicit, and a record requires it.
    assert!(!registry.links_enabled()?);
    assert!(registry.record_links(&[&object]).is_err());
    registry.enable_links()?;
    registry.enable_links()?;
    assert!(registry.links_enabled()?);
    registry.record_links(&[&object])?;
    registry.record_links(&[&object])?;
    let prefix = tmp.path().join("prefix");
    let linked = link(&store, &prefix)?;

    assert_eq!(reasons(&registry, &cache, &object, 1), [RootKind::Linked]);
    assert_eq!(reclaim(&registry, &cache, 2)?, 0);
    // Warm reuse still hashes the linked contents.
    install(&registry, &cache);
    assert_eq!(reasons(&registry, &cache, &object, 3), [RootKind::Linked]);

    // Removing the prefix removes its links, and the object is collected.
    fs::remove_file(&linked)?;
    assert!(reasons(&registry, &cache, &object, 4).is_empty());
    assert_eq!(reclaim(&registry, &cache, 5)?, 1);
    assert!(!store.join(NAME).try_exists()?);
    // The record outlives the object and still matches a reinstall.
    install(&registry, &cache);
    registry.record_links(&[&object])?;
    link(&store, &prefix)?;
    assert_eq!(reclaim(&registry, &cache, 6)?, 0);
    Ok(())
}

#[test]
fn an_unrecorded_extra_link_still_fails_closed() -> io::Result<()> {
    for enabled in [false, true] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let registry = Registry::initialize(&store)?;
        if enabled {
            registry.enable_links()?;
        }
        let cache = package();
        let object = install(&registry, &cache);
        link(&store, &tmp.path().join("prefix"))?;
        assert!(reclaim(&registry, &cache, 1).is_err());
        assert!(
            registry
                .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
                .is_err()
        );
        assert!(registry.pin(&object).is_err());
        assert!(store.join(NAME).join("bin").try_exists()?);
    }
    Ok(())
}

#[test]
fn a_conflicting_link_record_is_not_replaced() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    let record = store.join(".mise-pkg-roots-v1/links-v1").join(NAME);
    fs::write(&record, format!("{}\n", "0".repeat(64)))?;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;
    assert_eq!(registry.record_links(&[&object])?, [false]);
    link(&store, &tmp.path().join("prefix"))?;
    assert!(reclaim(&registry, &cache, 1).is_err());
    assert!(store.join(NAME).try_exists()?);
    Ok(())
}

#[test]
fn an_edit_through_a_linked_prefix_is_detected_and_repaired() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    registry.record_links(&[&object])?;
    let linked = link(&store, &tmp.path().join("prefix"))?;
    // An intact object needs no repair.
    assert!(!registry.repair(&object)?);

    // Making the prefix file writable already changes the shared inode.
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o755))?;
    let warm = || registry.install(&cache.client, ROOT, |key| Ok(cache.fetch(key)));
    let error = warm().err().unwrap().to_string();
    assert!(error.contains("Registry::repair"), "{error}");
    // Even with its mode and timestamp restored, edited bytes are found.
    fs::write(&linked, b"edit")?;
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o555))?;
    File::open(&linked)?.set_times(
        fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
    )?;
    let error = warm().err().unwrap().to_string();
    assert!(error.contains("Registry::repair"), "{error}");
    assert!(registry.pin(&object).is_err());
    assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"edit");

    // Repair moves the damaged tree aside, and a reinstall fetches it again.
    assert!(registry.repair(&object)?);
    assert!(!store.join(NAME).try_exists()?);
    let quarantine = store.join(".mise-pkg-roots-v1/quarantine-v1");
    assert_eq!(fs::read_dir(&quarantine)?.count(), 1);
    install(&registry, &cache);
    assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
    assert!(!registry.repair(&object)?);
    // The old prefix keeps the damaged inode until it is republished.
    assert_eq!(fs::read(&linked)?, b"edit");
    fs::remove_file(&linked)?;
    let relinked = link(&store, &tmp.path().join("prefix"))?;
    assert_eq!(fs::read(&relinked)?, b"data");
    assert_eq!(reclaim(&registry, &cache, 1)?, 0);
    // The quarantine is never read as a store object or root.
    assert_eq!(fs::read_dir(&quarantine)?.count(), 1);
    Ok(())
}

#[test]
fn repair_leaves_an_intact_tree_on_a_record_or_metadata_error() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    let quarantine = store.join(".mise-pkg-roots-v1/quarantine-v1");
    let kept = || -> io::Result<()> {
        assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
        assert_eq!(fs::read_dir(&quarantine)?.count(), 0);
        Ok(())
    };
    // Malformed metadata is an error, not a panic, before any path is used.
    for (path, references) in [
        ("/nix", vec![]),
        // Splits the store prefix inside a character.
        ("/nix/store\u{e9}", vec![]),
        (object.store_path.as_str(), vec!["/nix".to_owned()]),
    ] {
        let malformed = Object {
            store_path: path.to_owned(),
            references,
            ..object.clone()
        };
        assert!(registry.repair(&malformed).is_err());
    }
    kept()?;
    assert!(!registry.repair(&object)?);
    // A record with an unsafe mode, or for another identity, is reported
    // without moving the tree, even one that is also damaged.
    let record = store.join(".mise-pkg-roots-v1/links-v1").join(NAME);
    registry.record_links(&[&object])?;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644))?;
    assert!(registry.repair(&object).is_err());
    kept()?;
    fs::remove_file(&record)?;
    fs::write(&record, format!("{}\n", "0".repeat(64)))?;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;
    let root = store.join(NAME);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    assert!(registry.repair(&object).is_err());
    assert!(root.join("bin").try_exists()?);
    assert_eq!(fs::read_dir(&quarantine)?.count(), 0);
    Ok(())
}

#[test]
fn repair_moves_a_root_left_unreadable_or_unsealed() -> io::Result<()> {
    // Mode 000 cannot be opened for reading. Mode 0700 is what a crash
    // between unsealing a damaged root and moving it leaves behind.
    for mode in [0o000, 0o700] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let registry = Registry::initialize(&store)?;
        registry.enable_links()?;
        let cache = package();
        let object = install(&registry, &cache);
        let root = store.join(NAME);
        fs::set_permissions(&root, fs::Permissions::from_mode(mode))?;
        assert!(
            registry
                .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
                .is_err()
        );
        // A root this user cannot search may hide another owner's files,
        // so GC keeps and reports it. Root can search it and sees damage.
        let result = registry.reclaim(&cache.client, 1, 0, 10, || Ok(vec![]));
        if mode == 0 && !rustix::process::geteuid().is_root() {
            let result = result?;
            assert_eq!(
                (result.objects, result.unverifiable),
                (0, vec![ROOT.to_owned()])
            );
        } else {
            assert!(result.is_err());
        }
        assert!(registry.repair(&object)?);
        assert!(!root.try_exists()?);
        install(&registry, &cache);
        assert_eq!(fs::read(root.join("bin"))?, b"data");
        assert!(!registry.repair(&object)?);
    }
    Ok(())
}

#[test]
fn repair_keeps_a_damaged_file_object_in_quarantine() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = fixture();
    let object = install(&registry, &cache);
    let root = store.join(NAME);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o644))?;
    fs::write(&root, b"edit")?;
    assert!(registry.repair(&object)?);
    let quarantine = store.join(".mise-pkg-roots-v1/quarantine-v1");
    let kept: Vec<_> = fs::read_dir(&quarantine)?.collect::<io::Result<_>>()?;
    assert_eq!(kept.len(), 1);
    assert_eq!(fs::read(kept[0].path())?, b"edit");
    // The entry is named by hash part, within any name limit.
    assert!(kept[0].file_name().len() <= 32 + 1 + 16);
    install(&registry, &cache);
    assert_eq!(fs::read(&root)?, b"data");
    Ok(())
}

#[test]
fn repair_waits_for_active_installs_and_requires_the_object() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = identity(&cache);
    assert_eq!(
        registry.repair(&object).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    install(&registry, &cache);
    // Hold the store's shared activity lock, as a publishing installer does.
    let held = File::open(&store)?;
    held.lock_shared()?;
    assert_eq!(
        registry.repair(&object).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(held);
    assert!(!registry.repair(&object)?);
    Ok(())
}

#[test]
fn a_record_without_links_retains_nothing() -> io::Result<()> {
    // An installer that crashed after recording but before linking.
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    registry.record_links(&[&object])?;
    assert_eq!(reclaim(&registry, &cache, 1)?, 1);
    install(&registry, &cache);
    Ok(())
}

#[test]
fn interrupted_linked_reclamation_child() -> io::Result<()> {
    if std::env::var_os("TEST_STORE_LINKED_PHASE").is_none() {
        return Ok(());
    }
    let tmp = crate::temp::tempdir_in(".")?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    registry.record_links(&[&object])?;
    // One prefix still links the object, which is kept. A removed one did.
    let prefix = tmp.path().join("prefix");
    fs::remove_file(link(&store, &prefix)?)?;
    INTERRUPT.set(|phase| {
        if std::env::var("TEST_STORE_LINKED_PHASE").unwrap() == phase {
            std::process::exit(42);
        }
        Ok(())
    });
    reclaim(&registry, &cache, 1)?;
    panic!("missed requested interruption point")
}

#[test]
fn interrupted_reclamation_of_a_recorded_object_recovers() -> io::Result<()> {
    let cache = package();
    for phase in ["staged", "prepared", "renamed", "unlinked", "purged"] {
        let tmp = crate::temp::tempdir()?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "store::tests::gc::links::interrupted_linked_reclamation_child",
            ])
            .current_dir(tmp.path())
            .env_clear()
            .env("TEST_STORE_LINKED_PHASE", phase)
            .stdout(Stdio::null())
            .stdin(Stdio::null())
            .status()?;
        assert_eq!(status.code(), Some(42), "{phase}");
        let paths: Vec<_> = fs::read_dir(tmp.path())?.collect::<io::Result<_>>()?;
        let root = paths[0].path();
        let store = root.join("store");
        let registry = Registry::open(&store)?;
        assert!(registry.links_enabled()?);
        // Recovery finishes or rolls back, and later passes agree.
        reclaim(&registry, &cache, 2)?;
        assert_eq!(reclaim(&registry, &cache, 3)?, 0);
        assert!(!store.join(".mise-pkg-reclaim-v1").try_exists()?);
        // Reinstall and relink. The record still matches.
        let object = install(&registry, &cache);
        registry.record_links(&[&object])?;
        link(&store, &root.join("prefix"))?;
        assert_eq!(reclaim(&registry, &cache, 4)?, 0);
        assert_eq!(fs::read(root.join("prefix/bin"))?, b"data");
    }
    Ok(())
}

#[test]
fn concurrent_linking_installs_and_collection_never_remove_a_linked_object() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let done = AtomicBool::new(false);
    let failed = AtomicBool::new(false);
    let passes = AtomicUsize::new(0);
    let prefixes = tmp.path().join("prefixes");
    fs::create_dir(&prefixes)?;
    // Stops the collector however this scope ends, so a panic in the
    // installer fails the test instead of leaving the collector running.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let (req_tx, req_rx) = std::sync::mpsc::channel::<()>();
    let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| -> io::Result<()> {
        let stop = Stop(&done);
        let (store, cache, done, failed, passes, prefixes) =
            (&store, &cache, &done, &failed, &passes, &prefixes);
        let installer = scope.spawn(move || -> io::Result<()> {
            let registry = Registry::open(store)?;
            for round in 0..40 {
                // As nix::install: lease, record, link, publish, release.
                let guard = match registry.install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
                {
                    Ok(guard) => guard,
                    Err(e) => return Err(io::Error::other(e.to_string())),
                };
                registry.record_links(&[guard.root()])?;
                let prefix = prefixes.join(round.to_string());
                link(store, &prefix)?;
                drop(guard);
                // Request a full collection pass only after releasing the
                // lease, so only the prefix's links retain the object.
                req_tx
                    .send(())
                    .map_err(|_| io::Error::other("collector stopped"))?;
                ack_rx
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .map_err(|e| {
                        if failed.load(Ordering::SeqCst) {
                            io::Error::other("collector failed")
                        } else {
                            io::Error::other(format!("no collection pass: {e}"))
                        }
                    })?;
                assert!(store.join(NAME).try_exists()?);
                // Every other prefix is removed again, freeing its links.
                if round % 2 == 0 {
                    fs::remove_dir_all(&prefix)?;
                }
            }
            done.store(true, Ordering::SeqCst);
            Ok(())
        });
        let collector = scope.spawn(move || -> io::Result<()> {
            let registry = Registry::open(store)?;
            let mut now = 1;
            while req_rx.recv().is_ok() {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                loop {
                    now += 1;
                    match reclaim(&registry, cache, now) {
                        Ok(_) => {
                            passes.fetch_add(1, Ordering::SeqCst);
                            let _ = ack_tx.send(());
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::yield_now();
                        }
                        Err(e) => {
                            failed.store(true, Ordering::SeqCst);
                            return Err(e);
                        }
                    }
                }
            }
            Ok(())
        });
        let installed = installer.join();
        drop(stop);
        collector.join().unwrap()?;
        installed.unwrap()?;
        // Collection ran after every round, not only before or after them.
        assert!(passes.load(Ordering::SeqCst) >= 40);
        Ok(())
    })?;
    // The linked prefixes still read the store's bytes through its inode.
    for round in (1..40).step_by(2) {
        let linked = prefixes.join(round.to_string()).join("bin");
        assert_eq!(fs::read(&linked)?, b"data");
        assert_eq!(
            linked.metadata()?.ino(),
            store.join(NAME).join("bin").metadata()?.ino()
        );
    }
    assert_eq!(reclaim(&registry, &cache, 1000)?, 0);
    fs::remove_dir_all(&prefixes)?;
    assert_eq!(reclaim(&registry, &cache, 1001)?, 1);
    Ok(())
}

// The same path and bytes, signed with other references by another cache.
fn resigned(object: &Object) -> Object {
    Object {
        references: vec!["/nix/store/22222222222222222222222222222222-other".to_owned()],
        ..object.clone()
    }
}

#[test]
fn link_records_follow_the_signed_identity_the_store_already_has() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    // A disagreeing member is skipped, and so copied, not recorded.
    let other = resigned(&object);
    assert_eq!(registry.record_links(&[&other, &object])?, [false, true]);
    install(&registry, &cache);
    assert!(registry.pin(&object).is_ok());
    assert_eq!(reclaim(&registry, &cache, 1)?, 0);

    // Recorded first, the other identity is the commitment a proof must match.
    let store = tmp.path().join("other");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    assert_eq!(registry.record_links(&[&other])?, [true]);
    let error = registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("conflicting link record"),
        "{error}"
    );
    assert!(!store.join(NAME).try_exists()?);
    Ok(())
}

// A root with a link into a dependency, installed with proofs for both.
fn closure(registry: &Registry) -> (Cache, Vec<Object>) {
    let file = tree("file", ".");
    let dep = Cache::signed(DEP, "", &file, &file);
    let bytes = tree("bin", &format!("{DEP}/file"));
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let installed = registry
        .install(&root.client, ROOT, |key| {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        })
        .unwrap();
    let objects = installed
        .objects()
        .iter()
        .map(|i| i.object.clone())
        .collect();
    (root, objects)
}

#[test]
fn repair_waits_for_any_live_lease() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let (_, objects) = closure(&registry);
    let (root, dep) = (&objects[0], &objects[1]);
    let damaged = store.join(NAME);
    // A mode repair would otherwise restore while it walks.
    fs::set_permissions(&damaged, fs::Permissions::from_mode(0o000))?;
    // The object's own lease, and one on its dependency, whose closure
    // never reaches it.
    for leased in [root, dep] {
        let lease = registry.lease(leased)?;
        let error = registry.repair(root).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        // Nothing changed while the lease was live, not even the mode.
        assert_eq!(damaged.symlink_metadata()?.mode() & 0o7777, 0);
        drop(lease);
    }
    assert!(registry.repair(root)?);
    assert!(!damaged.try_exists()?);
    Ok(())
}

#[test]
fn repair_changes_nothing_without_links() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = package();
    let object = install(&registry, &cache);
    let root = store.join(NAME);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let error = registry.repair(&object).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    // The same answer while an installer holds the store lock.
    let held = File::open(&store)?;
    held.lock_shared()?;
    let error = registry.repair(&object).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    drop(held);
    assert!(root.join("bin").try_exists()?);
    let registry_dir = store.join(".mise-pkg-roots-v1");
    assert!(!registry_dir.join("quarantine-v1").try_exists()?);
    assert!(!registry_dir.join("links-v1").try_exists()?);
    Ok(())
}

#[test]
fn a_link_retargeted_to_a_missing_file_is_repaired() -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let (_, objects) = closure(&registry);
    let root = store.join(NAME);
    let link = root.join("link");
    // Keep every mode and timestamp canonical, so only the target differs.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    fs::remove_file(&link)?;
    symlink(format!("../{}/missing", &DEP[PREFIX.len()..]), &link)?;
    let one = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: one,
        last_modification: one,
    };
    utimensat(CWD, &link, &times, AtFlags::SYMLINK_NOFOLLOW)?;
    utimensat(CWD, &root, &times, AtFlags::empty())?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555))?;
    let error = crate::store::verify_inventory_object(&store, &objects[0]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert!(registry.repair(&objects[0])?);
    assert!(!root.try_exists()?);
    // A missing object, by contrast, is still an error.
    assert_eq!(
        registry.repair(&objects[0]).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    Ok(())
}

// A reinstall after repair is a new tree with its own grace, even through
// a direct Client install that registers no root.
#[test]
fn a_repaired_object_does_not_keep_its_old_grace() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = package();
    let object = install(&registry, &cache);
    let grace = 100;
    let since = |now| {
        registry
            .with_candidates(
                &cache.client,
                now,
                grace,
                || Ok(vec![]),
                |plan, _| Ok(plan.objects[0].unreferenced_since),
            )
            .unwrap()
    };
    // The collector starts the object's grace at 1.
    assert_eq!(since(1), Some(1));
    fs::set_permissions(store.join(NAME), fs::Permissions::from_mode(0o755))?;
    assert!(registry.repair(&object)?);
    cache
        .client
        .install(ROOT, &store, |key| Ok(cache.fetch(key)))
        .unwrap();
    // Without the reset, the replacement would be past grace at 150.
    assert_eq!(since(150), Some(150));
    assert_eq!(
        registry
            .reclaim(&cache.client, 150, grace, 10, || Ok(vec![]))?
            .objects,
        0
    );
    Ok(())
}
