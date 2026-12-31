use super::*;

#[test]
fn interrupted_reclamation_child() -> io::Result<()> {
    if std::env::var_os("TEST_STORE_RECLAIM_PHASE").is_none() {
        return Ok(());
    }
    // Always create a new private fixture, even if the environment was inherited.
    let tmp = crate::temp::tempdir_in(".")?;
    let registry = Registry::initialize(&tmp.path().join("store"))?;
    let cache = package();
    install(&registry, &cache);
    INTERRUPT.set(|phase| {
        if std::env::var("TEST_STORE_RECLAIM_PHASE").unwrap() == phase {
            std::process::exit(42);
        }
        Ok(())
    });
    registry.reclaim(&cache.client, 1, 0, 1, || Ok(vec![]))?;
    panic!("missed requested interruption point")
}

fn interrupted(tmp: &Path, phase: &str) -> io::Result<PathBuf> {
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "store::tests::gc::reclaim::recovery::interrupted_reclamation_child",
        ])
        .current_dir(tmp)
        .env_clear()
        .env("TEST_STORE_RECLAIM_PHASE", phase)
        .stdout(Stdio::null())
        .stdin(Stdio::null())
        .status()?;
    assert_eq!(status.code(), Some(42));
    let paths: Vec<_> = fs::read_dir(tmp)?.collect::<io::Result<_>>()?;
    assert_eq!(paths.len(), 1);
    Ok(paths[0].path().join("store"))
}

#[test]
fn recover_each_commit_boundary_without_replaying_a_selection() -> io::Result<()> {
    let cache = package();
    for phase in ["staged", "prepared", "renamed", "unlinked", "purged"] {
        let tmp = crate::temp::tempdir()?;
        let store = interrupted(tmp.path(), phase)?;
        let registry = Registry::open(&store)?;
        let directory = store.join(RECORD).parent().unwrap().to_owned();
        assert_eq!(fs::read_dir(&directory)?.count(), 1);
        assert_eq!(store.join(RECORD).try_exists()?, phase != "staged");
        let live = matches!(phase, "staged" | "prepared");
        assert_eq!(store.join(NAME).try_exists()?, live);
        let recovery = || registry.reclaim(&cache.client, 2, 0, 0, || Ok(vec![]));
        assert_eq!(recovery()?.objects, 0);
        assert_eq!(recovery()?.objects, 0);
        assert_eq!(store.join(NAME).try_exists()?, live);
        assert!(!directory.try_exists()?);
        assert!(!store.join(TRASH).try_exists()?);
        install(&registry, &cache);
        assert_eq!(fs::read(store.join(NAME).join("link"))?, b"data");
    }
    Ok(())
}

#[test]
fn unsafe_staging_files_block_cleanup_without_unlinking() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "staged")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    let directory = store.join(RECORD).parent().unwrap().to_owned();
    let stage = fs::read_dir(&directory)?.next().unwrap()?.path();
    let recover = || registry.reclaim(&cache.client, 2, 0, 0, || Ok(vec![]));
    let other = tmp.path().join("other");
    fs::hard_link(&stage, &other)?;
    assert!(recover().is_err());
    assert!(stage.try_exists()?);
    fs::remove_file(&stage)?;
    symlink(&other, &stage)?;
    assert!(recover().is_err());
    assert!(stage.is_symlink());
    fs::remove_file(&stage)?;
    fs::rename(&other, &stage)?;
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o644))?;
    assert!(recover().is_err());
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o600))?;
    fs::write(&stage, "partial")?;
    assert_eq!(recover()?.objects, 0);
    assert!(!directory.try_exists()?);
    assert!(store.join(NAME).try_exists()?);
    Ok(())
}

#[test]
fn committed_cleanup_survives_an_incomplete_live_inventory() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "renamed")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    // An entry GC cannot account for: neither an object nor a local
    // output.
    let live = store.join(DEP.strip_prefix(PREFIX).unwrap());
    symlink("unrecorded", &live)?;
    // Observation still fails closed. Only the prior commit can complete.
    assert!(
        registry
            .reclaim(&cache.client, 2, 0, 0, || Ok(vec![]))
            .is_err()
    );
    assert!(!store.join(RECORD).parent().unwrap().try_exists()?);
    assert!(!store.join(TRASH).try_exists()?);
    assert_eq!(fs::read_link(live)?, Path::new("unrecorded"));
    Ok(())
}

#[test]
fn unavailable_owners_block_new_removals_but_not_committed_cleanup() -> io::Result<()> {
    let cache = package();
    for limit in [0, 1] {
        let tmp = crate::temp::tempdir()?;
        let store = interrupted(tmp.path(), "renamed")?;
        let registry = Registry::open(&store)?;
        let new = install(&registry, &cache);
        let error = registry
            .reclaim(&cache.client, 2, 0, limit, || {
                assert!(!store.join(TRASH).try_exists()?);
                assert!(!store.join(RECORD).try_exists()?);
                Err(io::Error::other("unknown owners"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "unknown owners");
        assert_eq!(registry.objects(&cache.client)?, [new]);
        assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
    }
    Ok(())
}

#[test]
fn owner_callback_cannot_switch_the_locked_store_or_registry() -> io::Result<()> {
    let cache = package();
    for replace_registry in [false, true] {
        let tmp = crate::temp::tempdir()?;
        let store = tmp.path().join("store");
        let replacement = tmp.path().join("replacement");
        let registry = Registry::initialize(&store)?;
        install(&registry, &cache);
        install(&Registry::initialize(&replacement)?, &cache);
        let moved = tmp.path().join("moved");
        let error = registry
            .reclaim(&cache.client, 1, 0, 1, || {
                let target = |path: &Path| {
                    if replace_registry {
                        path.join(".mise-pkg-roots-v1")
                    } else {
                        path.to_owned()
                    }
                };
                fs::rename(target(&store), &moved)?;
                fs::rename(target(&replacement), target(&store))?;
                Ok(vec![])
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "store replaced during reclamation");
        assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
        let other = if replace_registry { replacement } else { moved };
        assert_eq!(fs::read(other.join(NAME).join("bin"))?, b"data");
    }
    Ok(())
}

#[test]
fn new_generation_is_independent_of_interrupted_cleanup() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "renamed")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    let new = registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .unwrap();
    let run = || registry.reclaim(&cache.client, 2, 0, 1, || Ok(vec![]));
    assert_eq!(run()?.objects, 0);
    assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
    assert!(!store.join(TRASH).try_exists()?);
    drop(new);
    assert_eq!(run()?.objects, 1);
    Ok(())
}

#[test]
fn damaged_detached_tree_or_proof_cannot_authorize_cleanup() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "renamed")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    let run = || registry.reclaim(&cache.client, 2, 0, 0, || Ok(vec![]));
    let pending = store.join(TRASH);
    let outside = tmp.path().join("outside");
    fs::write(&outside, b"keep")?;
    let record = store.join(RECORD);
    let contents = fs::read(&record)?;
    fs::write(&record, b"bad")?;
    assert!(run().is_err());
    fs::write(&record, contents)?;
    assert!(
        registry
            .reclaim(&Client::default(), 2, 0, 0, || Ok(vec![]))
            .is_err()
    );
    let file = pending.join("bin");
    let alias = tmp.path().join("alias");
    fs::hard_link(&file, &alias)?;
    assert!(run().is_err());
    fs::remove_file(alias)?;
    for bytes in [b"fake", b"data"] {
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        fs::write(&file, bytes)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o555))?;
        if bytes == b"fake" {
            assert!(run().is_err());
            assert!(pending.join("link").is_symlink());
        }
    }
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700))?;
    symlink(&outside, pending.join("foreign"))?;
    assert!(run().is_err());
    assert_eq!(fs::read(pending.join("bin"))?, b"data");
    fs::remove_file(pending.join("foreign"))?;
    fs::rename(&pending, tmp.path().join("original"))?;
    symlink(tmp.path().join("original"), &pending)?;
    assert!(run().is_err());
    assert_eq!(fs::read(&outside)?, b"keep");
    assert_eq!(fs::read(pending.join("bin"))?, b"data");
    Ok(())
}

#[test]
fn retry_after_detach_preserves_survivor_age_and_obeys_a_new_owner() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = fixture();
    install(&registry, &cache);
    let other = "/nix/store/22222222222222222222222222222222-other";
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    for path in [DEP, other] {
        let item = Cache::signed(path, "", &bytes, &bytes);
        drop(
            registry
                .install(&item.client, path, |key| Ok(item.fetch(key)))
                .unwrap(),
        );
    }
    let owner = registry.objects(&cache.client)?[1].clone();
    let run = |now, limit| registry.reclaim(&cache.client, now, 10, limit, || Ok(vec![]));
    assert_eq!(run(1, 3)?.objects, 0);
    INTERRUPT.set(|phase| {
        if phase == "renamed" {
            Err(io::Error::other("interrupted"))
        } else {
            Ok(())
        }
    });
    let err = run(11, 2).unwrap_err();
    INTERRUPT.set(|_| Ok(()));
    assert_eq!(err.to_string(), "interrupted");
    assert!(store.join(TRASH).try_exists()?);
    assert!(registry.objects(&cache.client).is_err());
    let lease = registry.lease(&owner)?;
    // The third object was outside the batch. It retains its original age.
    assert_eq!(run(12, 3)?.objects, 1);
    assert!(
        !store
            .join(other.strip_prefix(PREFIX).unwrap())
            .try_exists()?
    );
    assert_eq!(
        registry.objects(&cache.client)?,
        std::slice::from_ref(&owner)
    );
    drop(lease);
    assert_eq!(run(13, 2)?.objects, 0);
    assert_eq!(run(23, 2)?.objects, 1);
    Ok(())
}

#[test]
fn a_leftover_that_stays_does_not_block_a_recovery() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        // Root can remove it.
        return Ok(());
    }
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "purged")?;
    let registry = Registry::open(&store)?;
    let journal = store.join(RECORD);
    assert!(journal.try_exists()?);
    let left = store.join(".tmpAb12Cd");
    fs::write(&left, "")?;
    let cache = package();
    let recovery = || registry.reclaim(&cache.client, 2, 0, 0, || Ok(vec![]));
    fs::set_permissions(&store, fs::Permissions::from_mode(0o500))?;
    let result = recovery();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert!(left.try_exists()? && !journal.try_exists()?);
    recovery()?;
    assert!(!left.try_exists()?);
    Ok(())
}

#[test]
fn prepared_removal_does_not_outlive_a_new_pin() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "prepared")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    let object = registry.objects(&cache.client)?.remove(0);
    registry.pin(&object)?;
    assert_eq!(
        registry
            .reclaim(&cache.client, 10, 0, 1, || Ok(vec![]))?
            .objects,
        0
    );
    assert_eq!(fs::read(store.join(NAME).join("link"))?, b"data");
    assert!(!store.join(RECORD).try_exists()?);
    Ok(())
}

#[test]
fn changed_inode_requires_offline_preservation_before_retry() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = interrupted(tmp.path(), "renamed")?;
    let registry = Registry::open(&store)?;
    let cache = package();
    let live = install(&registry, &cache);
    let detached = store.join(TRASH);
    let file = detached.join("bin");
    // Force another inode with identical bytes and mode, keeping the
    // original allocated. Recovery must refuse to unlink either one.
    fs::set_permissions(&detached, fs::Permissions::from_mode(0o700))?;
    let original = tmp.path().join("original");
    fs::rename(&file, &original)?;
    fs::copy(&original, &file)?;
    fs::set_permissions(&detached, fs::Permissions::from_mode(0o555))?;
    let retry = || registry.reclaim(&cache.client, 2, 0, 0, || Ok(vec![]));
    assert_eq!(
        retry().unwrap_err().to_string(),
        "unexpected node in detached tree"
    );
    assert_eq!(fs::read(&file)?, b"data");
    assert!(store.join(RECORD).try_exists()?);
    assert!(registry.objects(&cache.client).is_err());

    // Exercise the documented offline procedure in this private fixture.
    let saved = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(tmp.path())?;
    {
        let lock = StoreLock::try_exclusive(open_private(&store)?)?;
        let dest = open_private(saved.path())?;
        // Linux checks write permission on a directory when changing
        // its parent. Only the operator knows this fixture is theirs.
        use rustix::fs::{Mode, OFlags, fchmod, openat};
        let dir = openat(
            lock.file(),
            TRASH,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        fchmod(&dir, Mode::from_raw_mode(0o755))?;
        let moved = rustix::fs::renameat_with(
            lock.file(),
            TRASH,
            &dest,
            "saved",
            rustix::fs::RenameFlags::NOREPLACE,
        );
        fchmod(&dir, Mode::from_raw_mode(0o555))?;
        moved?;
        dest.sync_all()?;
        lock.file().sync_all()?;
    }
    assert_eq!(retry()?.objects, 0);
    assert!(!store.join(RECORD).parent().unwrap().try_exists()?);
    assert_eq!(registry.objects(&cache.client)?, [live]);
    assert_eq!(fs::read(store.join(NAME).join("bin"))?, b"data");
    assert_eq!(fs::read(saved.path().join("saved/bin"))?, b"data");
    assert_eq!(fs::read(original)?, b"data");
    Ok(())
}
