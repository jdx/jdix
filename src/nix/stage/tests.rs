use super::*;

thread_local! {
    /// Act as a file system that can't swap two directories.
    pub(in crate::nix) static NO_EXCHANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// End this process at `point` without any cleanup, as if it was killed, if the test that
/// started it says so.
pub(super) fn stop_at(point: &str) {
    if std::env::var_os("JDIX_TEST_STOP_AT").is_some_and(|at| at == point) {
        std::process::exit(STOPPED);
    }
}

pub(in crate::nix) const STOPPED: i32 = 42;

fn interrupt(mut stage: Stage) -> PathBuf {
    // Model process exit: release the lock without running cleanup.
    stage.lock.take();
    stage.tree.clone()
}

#[test]
fn recovery_requires_the_original_nonce_and_tolerates_a_committed_move() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = prefix.with_file_name("store");
    private_dir(&prefix)?;
    let marker = recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    assert_eq!(stage.tree.file_name().unwrap(), "@");
    let tree = interrupt(stage);
    fs::write(tree.join("keep"), b"data")?;
    // Simulate reuse of the exact device, inode and name by another tree.
    rustix::fs::fsetxattr(
        File::open(&tree)?,
        STAGE_TAG,
        &[0; 16],
        rustix::fs::XattrFlags::REPLACE,
    )?;
    let other = File::open(&tree)?;
    other.try_lock()?;
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!marker.exists());
    assert_eq!(fs::read(tree.join("keep"))?, b"data");
    drop(other);
    fs::rename(tree, prefix.with_file_name("other"))?;

    // A stop immediately after publication leaves no short sibling.
    let published = prefix.with_file_name("published");
    let stage = Stage::create(&prefix, marker.clone())?;
    fs::write(stage.tree.join("keep"), b"data")?;
    fs::rename(interrupt(stage), &published)?;
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!marker.exists());
    assert_eq!(fs::read(published.join("keep"))?, b"data");
    Ok(())
}

#[test]
fn recovery_only_removes_empty_masked_directories() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = prefix.with_file_name("store");
    private_dir(&prefix)?;
    let marker = recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    for path in [&marker, &marker.join("empty")] {
        private_dir(&marker)?;
        if path != &marker {
            private_dir(path)?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!marker.exists());
    }
    let stage = Stage::create(&prefix, marker.clone())?;
    let nested = stage.tree.join("object/lib");
    fs::create_dir_all(&nested)?;
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o000))?;
    fs::write(parent.path().join("sentinel"), b"keep")?;
    symlink(parent.path(), stage.tree.join("object/link"))?;
    let tree = interrupt(stage);
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!tree.exists());
    assert_eq!(fs::read(parent.path().join("sentinel"))?, b"keep");

    private_dir(&marker)?;
    fs::write(marker.join("keep"), b"data")?;
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o000))?;
    assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o700))?;
    assert_eq!(fs::read(marker.join("keep"))?, b"data");
    Ok(())
}

#[test]
fn retry_never_follows_a_reused_short_name_after_cleanup() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = prefix.with_file_name("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let active = File::open(&prefix)?;
    let marker = recover_stage(&active, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    let slot = interrupt(stage);
    drop(active);
    // Stop after moving the empty directory back, before unlinking the
    // record. Model an exact identity match for another install.
    move_exclusive(&slot, &marker.join("empty"))?;
    fs::DirBuilder::new().mode(0o700).create(&slot)?;
    fs::write(slot.join("keep"), b"other")?;
    let record = marker.join("record");
    fs::remove_file(&record)?;
    symlink(
        format!(
            "{}/{}",
            stage_identity(&slot.metadata()?, [0; 16]),
            slot.file_name().unwrap().display()
        ),
        &record,
    )?;
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!marker.exists());
    assert_eq!(fs::read(slot.join("keep"))?, b"other");

    // Forced stop before the recovery record or short name exists.
    for path in [&marker, &marker.join("empty")] {
        fs::DirBuilder::new().mode(0o700).create(path)?;
    }
    fs::write(&record, b"foreign")?;
    assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
    assert_eq!(fs::read(&record)?, b"foreign");
    fs::remove_file(&record)?;
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn failed_cleanup_preserves_the_recovery_record() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = prefix.with_file_name("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let active = File::open(&prefix)?;
    let marker = recover_stage(&active, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    let tree = stage.tree.clone();
    fs::write(tree.join("partial"), b"partial")?;
    // Force the reverse rename to fail, even when testing as root.
    let blocker = marker.join("empty");
    fs::write(&blocker, b"blocker")?;
    drop(stage);
    drop(active);
    assert!(marker.join("record").is_symlink());
    assert!(tree.is_dir());
    fs::remove_file(blocker)?;
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!tree.exists());
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn retry_reclaims_only_an_inactive_stage_for_the_same_reservation() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = parent.path().canonicalize()?.join("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let active = File::open(&prefix)?;
    let marker = recover_stage(&active, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    assert_eq!(stage.tree.as_os_str().len(), prefix.as_os_str().len());
    fs::write(stage.tree.join("partial"), b"interrupted")?;
    let retry = File::open(&prefix)?;
    assert_eq!(
        recover_stage(&retry, &prefix, &store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(stage.tree.join("partial").exists());

    // Even a caller holding the prefix lock cannot discard a live stage.
    drop(active);
    assert_eq!(
        recover_stage(&File::open(&prefix)?, &prefix, &store)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(stage.tree.join("partial").exists());
    let stale = interrupt(stage);
    let unrelated = parent.path().join(".mise-pkg-install-0-0");
    fs::write(&unrelated, b"other")?;
    assert_eq!(recover_stage(&retry, &prefix, &store)?, marker);
    assert!(!stale.exists());
    assert!(!marker.exists());
    assert_eq!(fs::read(unrelated)?, b"other");
    Ok(())
}

#[test]
fn retry_refuses_replaced_staging_directories_and_store_aliases() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = parent.path().canonicalize()?.join("store");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    let active = File::open(&prefix)?;
    let marker = recover_stage(&active, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    let stale = interrupt(stage);
    drop(active);
    assert!(recover_stage(&File::open(&prefix)?, &prefix, &stale).is_err());
    assert!(stale.is_dir());
    fs::rename(&stale, parent.path().join("moved"))?;
    fs::DirBuilder::new().mode(0o700).create(&stale)?;
    fs::write(stale.join("keep"), b"unrelated")?;
    assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
    assert_eq!(fs::read(stale.join("keep"))?, b"unrelated");
    fs::rename(&stale, parent.path().join("other"))?;
    std::os::unix::fs::symlink(&prefix, &stale)?;
    assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
    assert_eq!(fs::read_link(stale)?, prefix);
    Ok(())
}

// Relocation publishes read-only object trees. A failure after relocation
// and an interrupted install must both still remove the stage.
#[test]
fn cleanup_and_recovery_remove_read_only_trees() -> io::Result<()> {
    let parent = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let prefix = parent.path().canonicalize()?.join("p");
    let store = prefix.with_file_name("store");
    private_dir(&prefix)?;
    let outside = parent.path().join("outside");
    fs::create_dir(&outside)?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555))?;
    let sealed = |tree: &Path| -> io::Result<()> {
        let object = tree.join("object");
        fs::create_dir_all(object.join("lib/python3/__pycache__"))?;
        fs::write(object.join("lib/file"), b"data")?;
        symlink(&outside, object.join("lib/link"))?;
        for path in [
            object.join("lib/file"),
            object.join("lib/python3/__pycache__"),
            object.join("lib/python3"),
            object.join("lib"),
            object.clone(),
        ] {
            let mode = if path.is_dir() { 0o555 } else { 0o444 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    };
    let marker = recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    let stage = Stage::create(&prefix, marker.clone())?;
    let tree = stage.tree.clone();
    sealed(&tree)?;
    drop(stage);
    assert!(!tree.exists() && !marker.exists());

    let stage = Stage::create(&prefix, marker.clone())?;
    sealed(&stage.tree)?;
    let tree = interrupt(stage);
    recover_stage(&File::open(&prefix)?, &prefix, &store)?;
    assert!(!tree.exists() && !marker.exists());
    assert_eq!(outside.metadata()?.permissions().mode() & 0o777, 0o555);
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
