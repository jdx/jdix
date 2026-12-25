use super::{input, jq, private, relocate};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn completed_trees_match_the_ordered_report_before_publication() {
    let objects = jq();
    let source = private();
    let output = private();
    for (i, object) in objects.iter().enumerate() {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        for j in 0..3 {
            fs::write(root.join(j.to_string()), format!("{i}-{j}")).unwrap();
        }
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    report.verify_at(prefix).unwrap();
    assert_eq!(report.objects.len(), objects.len());
    for (i, relocated) in report.objects.iter().enumerate() {
        assert_eq!(relocated.source, objects[i]);
        for j in 0..3 {
            let file = relocated.path.join(j.to_string());
            assert_eq!(fs::read_to_string(file).unwrap(), format!("{i}-{j}"));
        }
    }
    let last = report.objects.last().unwrap().path.join("2");
    fs::set_permissions(&last, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(last, "bad").unwrap();
    assert!(report.verify_at(prefix).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn scratch_never_reuses_an_existing_tree() {
    use crate::{relocate_scratch, relocate_trees};

    let object = jq().remove(0);
    let source = private();
    let file = source.path().join("tool");
    fs::write(&file, format!("{}/bin/tool", object.store_path)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let trees = [(object, source.path().to_path_buf())];
    let output = private();
    let prefix = output.path();

    let installed = relocate_trees(&trees, prefix, prefix).unwrap();
    let dir = &installed.objects[0].path;
    let tool = dir.join("tool");
    let expected = fs::read(&tool).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    assert_eq!(
        tool.metadata().unwrap().permissions().mode() & 0o7777,
        0o555
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&tool, "edited").unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    assert_eq!(fs::read(&tool).unwrap(), b"edited");

    crate::remove_tree(dir).unwrap();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(relocate_scratch(&trees, prefix).unwrap(), installed.objects);
    assert_eq!(fs::read(&tool).unwrap(), expected);
    installed.verify_at(prefix).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn durable_relocation_flushes_the_device_cache_once() {
    use crate::relocate_scratch;
    use crate::tree::DEVICE_FLUSHES;

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        for j in 0..3 {
            fs::write(root.join(j.to_string()), j.to_string()).unwrap();
        }
    }
    let output = private();
    let prefix = output.path();
    DEVICE_FLUSHES.with(|n| n.set(0));
    crate::tree::SEALED_UNFLUSHED.with(|n| n.set(0));
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    // Not one per file: each file is only handed to the device.
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
    // The output is sealed, and the flush came after sealing, so it covers
    // the sealed modes and cleared ACLs too.
    let root = prefix.join(report.objects[0].path.file_name().unwrap());
    assert_eq!(
        root.symlink_metadata().unwrap().permissions().mode() & 0o7777,
        0o555
    );
    assert_eq!(crate::tree::SEALED_UNFLUSHED.with(|n| n.get()), 0);

    // Scratch is discarded after use and never asks for a flush.
    let trees: Vec<_> = objects
        .iter()
        .map(|object| (object.clone(), input(source.path(), object)))
        .collect();
    let scratch = private();
    relocate_scratch(&trees, scratch.path()).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
}

/// A durable copy of only directories and symbolic links, which are never
/// synced, still ends with the one device cache flush, after sealing.
#[cfg(target_os = "macos")]
#[test]
fn durable_relocation_of_directories_and_links_flushes_the_device_cache() {
    use crate::relocate_scratch;
    use crate::tree::{DEVICE_FLUSHES, SEALED_UNFLUSHED};

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir_all(root.join("share/empty")).unwrap();
        std::os::unix::fs::symlink("share", root.join("link")).unwrap();
    }
    let output = private();
    let prefix = output.path();
    DEVICE_FLUSHES.with(|n| n.set(0));
    SEALED_UNFLUSHED.with(|n| n.set(0));
    relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
    assert_eq!(SEALED_UNFLUSHED.with(|n| n.get()), 0);

    // Scratch still never asks for one.
    let trees: Vec<_> = objects
        .iter()
        .map(|object| (object.clone(), input(source.path(), object)))
        .collect();
    let scratch = private();
    relocate_scratch(&trees, scratch.path()).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
}

/// A durable Linux copy of only directories and symbolic links, which are
/// never synced, still ends with one syncfs on both the batched and the
/// fallback path.
#[cfg(target_os = "linux")]
#[test]
fn durable_relocation_of_directories_and_links_syncs() {
    use crate::tree::sync::{FORCE_BATCHED, SYNCS};

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir_all(root.join("share/empty")).unwrap();
        std::os::unix::fs::symlink("share", root.join("link")).unwrap();
    }
    for batched in [true, false] {
        let output = private();
        let prefix = output.path();
        SYNCS.with(|n| n.set(0));
        FORCE_BATCHED.with(|b| b.set(Some(batched)));
        let result = relocate(source.path(), prefix, prefix, &objects);
        FORCE_BATCHED.with(|b| b.set(None));
        result.unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 1, "batched={batched}");
    }
}

/// Relocation on a filesystem where each file is synced on its own.
#[cfg(target_os = "linux")]
mod threads {
    use super::*;
    use crate::tests::store::store_dir;
    use crate::tree::sync::threads::{HOOK, Hook, LIMIT};
    use crate::tree::sync::{FORCE_BATCHED, SYNCS};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn with<T>(limit: usize, hook: Option<Hook>, run: impl FnOnce() -> T) -> T {
        FORCE_BATCHED.set(Some(false));
        LIMIT.set(Some(limit));
        HOOK.set(hook);
        SYNCS.set(0);
        let result = run();
        FORCE_BATCHED.set(None);
        LIMIT.set(None);
        HOOK.set(None);
        result
    }

    /// Two objects of 200 files, with links and empty directories.
    fn trees() -> (crate::tests::Temp, Vec<crate::StoreObject>) {
        let objects = jq()[..2].to_vec();
        let source = private();
        for object in &objects {
            let root = input(source.path(), object);
            fs::create_dir_all(root.join("empty/below")).unwrap();
            std::os::unix::fs::symlink("0", root.join("link")).unwrap();
            for i in 0..200 {
                let text = format!("{}/{i}", object.store_path);
                fs::write(root.join(i.to_string()), text).unwrap();
            }
        }
        (source, objects)
    }

    #[test]
    fn every_file_is_synced_before_the_final_sync_and_the_result() {
        let (source, objects) = trees();
        let mut expected = None;
        for limit in [1, 2, 8] {
            let synced = Arc::new(AtomicUsize::new(0));
            let hook = {
                let synced = synced.clone();
                Arc::new(move |_: usize, file: &fs::File| {
                    // Complete, and not sealed before it is synced.
                    let meta = file.metadata()?;
                    assert!(meta.len() > 0);
                    assert_eq!(meta.mode() & 0o7777, 0o644);
                    std::thread::sleep(Duration::from_micros(200));
                    file.sync_all()?;
                    synced.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            };
            let output = private();
            let prefix = output.path();
            let report = with(limit, Some(hook), || {
                relocate(source.path(), prefix, prefix, &objects)
            })
            .unwrap();
            assert_eq!(synced.load(Ordering::SeqCst), 400);
            assert_eq!(SYNCS.get(), 1);
            report.verify_at(prefix).unwrap();
            // The bytes hold the prefix, so compare what does not.
            let counts = (report.text_files_changed, report.links_changed);
            assert_eq!(*expected.get_or_insert(counts), counts);
        }
    }

    #[test]
    fn a_file_that_cannot_be_synced_fails_the_copy() {
        let (source, objects) = trees();
        // In the first and second object, and the very last file.
        for (bad, object) in [(3, 0), (250, 1), (399, 1)] {
            for limit in [1, 8] {
                let hook = Arc::new(move |at: usize, _: &fs::File| {
                    if at == bad {
                        // Later ones fail first.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    match at < bad {
                        true => Ok(()),
                        false => Err(io::Error::other(format!("lost {at}"))),
                    }
                });
                let output = private();
                let prefix = output.path();
                let error = with(limit, Some(hook), || {
                    relocate(source.path(), prefix, prefix, &objects)
                })
                .unwrap_err();
                let root = input(source.path(), &objects[object]);
                let root = root.canonicalize().unwrap();
                let expected = format!("{}: lost {bad}", root.display());
                assert_eq!(error.to_string(), expected, "limit {limit}");
                // Neither sealed nor synced as a whole.
                assert_eq!(SYNCS.get(), 0);
            }
        }
    }

    /// The walk meets its own error while an earlier file is still syncing.
    #[test]
    fn a_lost_write_precedes_a_later_error_of_the_walk() {
        let objects = jq()[..1].to_vec();
        let source = private();
        let root = input(source.path(), &objects[0]);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "a").unwrap();
        std::os::unix::fs::symlink("/outside", root.join("b")).unwrap();
        let run = |fails: bool| {
            let hook = Arc::new(move |_: usize, _: &fs::File| {
                std::thread::sleep(Duration::from_millis(20));
                match fails {
                    true => Err(io::Error::other("lost")),
                    false => Ok(()),
                }
            });
            let output = private();
            with(8, Some(hook), || {
                relocate(source.path(), output.path(), output.path(), &objects)
            })
            .unwrap_err()
            .to_string()
        };
        assert!(run(true).ends_with(": lost"));
        assert!(run(false).contains("/outside"), "{}", run(false));
    }

    #[test]
    fn a_panic_while_syncing_fails_the_copy() {
        let (source, objects) = trees();
        let hook = Arc::new(|at: usize, _: &fs::File| match at {
            20 => panic!("expected by this test"),
            _ => Ok(()),
        });
        let output = private();
        let prefix = output.path();
        let result = with(4, Some(hook), || {
            relocate(source.path(), prefix, prefix, &objects)
        });
        assert!(result.unwrap_err().to_string().contains("stopped"));
        assert_eq!(SYNCS.get(), 0);
    }

    #[test]
    fn an_object_that_is_one_file_is_synced() {
        let objects = jq()[..1].to_vec();
        let source = private();
        fs::write(input(source.path(), &objects[0]), "one").unwrap();
        for fails in [false, true] {
            let hook = Arc::new(move |_: usize, file: &fs::File| match fails {
                true => Err(io::Error::other("lost")),
                false => file.sync_all(),
            });
            let output = private();
            let prefix = output.path();
            let result = with(8, Some(hook), || {
                relocate(source.path(), prefix, prefix, &objects)
            });
            assert_eq!(result.is_err(), fails);
        }
    }

    #[test]
    fn two_copies_at_once_keep_their_errors_apart() {
        let (source, objects) = trees();
        let run = |fails: bool| {
            let hook = Arc::new(move |at: usize, file: &fs::File| match fails && at == 100 {
                true => Err(io::Error::other("lost")),
                false => file.sync_all(),
            });
            let output = private();
            let prefix = output.path();
            with(8, Some(hook), || {
                relocate(source.path(), prefix, prefix, &objects)?.verify_at(prefix)
            })
        };
        std::thread::scope(|scope| {
            let good = scope.spawn(|| run(false));
            let bad = scope.spawn(|| run(true));
            good.join().unwrap().unwrap();
            assert!(
                bad.join()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .ends_with("lost")
            );
        });
    }

    #[test]
    fn a_restored_tree_reports_a_lost_write() {
        let source = private();
        let tree = source.path().join("tree");
        fs::create_dir(&tree).unwrap();
        for i in 0..20 {
            fs::write(tree.join(i.to_string()), "x").unwrap();
        }
        let store = store_dir();
        let run = |bad: usize| {
            let hook = Arc::new(move |at: usize, file: &fs::File| match at == bad {
                true => Err(io::Error::other("lost")),
                false => file.sync_all(),
            });
            let output = private();
            with(8, Some(hook), || {
                crate::restore_store(&tree, &output.path().join("tree"), store.path(), &[])
            })
        };
        run(usize::MAX).unwrap();
        assert_eq!(run(7).unwrap_err().to_string(), "lost");
    }
}
