//! [Registry::install_concurrent] keeps every guarantee of
//! [Registry::install] while objects arrive in any order and share one flush.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const PROOFS: &str = ".mise-pkg-roots-v1/narinfo-v1";

fn path(index: usize) -> String {
    format!("{PREFIX}{index:0>32}-pkg-{index}")
}

fn name(index: usize) -> String {
    path(index)[PREFIX.len()..].to_owned()
}

/// A chain of signed objects, the root first. Each links a file of the next
/// with an absolute store path, which the regular layout must rewrite.
struct Chain(Vec<Cache>);

impl Chain {
    fn new(len: usize) -> Self {
        let last = len - 1;
        Self::with(len, |index| {
            if index == last {
                "file".to_owned()
            } else {
                format!("{}/file", path(index + 1))
            }
        })
    }

    fn with(len: usize, target: impl Fn(usize) -> String) -> Self {
        let object = |index: usize| {
            // Distinct contents, so that every archive has its own URL.
            let link = target(index);
            let id = index.to_string();
            let bytes = nar(&[
                "(",
                "type",
                "directory",
                "entry",
                "(",
                "name",
                "file",
                "node",
                "(",
                "type",
                "regular",
                "contents",
                &id,
                ")",
                ")",
                "entry",
                "(",
                "name",
                "link",
                "node",
                "(",
                "type",
                "symlink",
                "target",
                &link,
                ")",
                ")",
                ")",
            ]);
            let reference = if index + 1 < len {
                path(index + 1)
            } else {
                String::new()
            };
            Cache::signed(&path(index), &reference, &bytes, &bytes)
        };
        Self((0..len).map(object).collect())
    }

    fn client(&self) -> &Client {
        &self.0[0].client
    }

    fn url(&self, index: usize) -> &str {
        let info = &self.0[index].info;
        info.lines().find_map(|l| l.strip_prefix("URL: ")).unwrap()
    }

    /// The object an archive request is for, or none for a narinfo.
    fn archive(&self, key: &str) -> Option<usize> {
        (0..self.0.len()).find(|&index| self.url(index) == key)
    }

    fn fetch(&self, key: &str) -> io::Result<&[u8]> {
        if let Some(index) = self.archive(key) {
            return Ok(&self.0[index].file);
        }
        let index: usize = key
            .strip_suffix(".narinfo")
            .and_then(|hash| hash.parse().ok())
            .unwrap_or_else(|| panic!("unexpected key {key}"));
        Ok(self.0[index].info.as_bytes())
    }

    fn install<'a>(&self, registry: &'a Registry) -> Result<gc::LeasedInstall<'a>, Error> {
        registry.install_concurrent(self.client(), &path(0), 8, |key| self.fetch(key))
    }

    fn installed(&self, store: &Path) -> Vec<usize> {
        (0..self.0.len())
            .filter(|&index| store.join(name(index)).symlink_metadata().is_ok())
            .collect()
    }
}

use crate::gc;

fn setup() -> (crate::temp::TempDir, PathBuf, Registry) {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let registry = Registry::initialize(&store).unwrap();
    (temp, store, registry)
}

fn proofs(store: &Path) -> Vec<(String, Vec<u8>)> {
    let mut proofs: Vec<_> = fs::read_dir(store.join(PROOFS))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect();
    proofs.sort();
    proofs
}

fn stages(store: &Path) -> usize {
    fs::read_dir(store)
        .unwrap()
        .filter(|entry| is_stage_name(&entry.as_ref().unwrap().file_name()))
        .count()
}

#[test]
fn it_matches_a_sequential_install_whatever_order_archives_arrive_in() {
    let chain = Chain::new(6);
    let (_first, expected, registry) = setup();
    let sequential = registry
        .install(chain.client(), &path(0), |key| chain.fetch(key))
        .unwrap();

    let (_second, store, registry) = setup();
    let arrived = AtomicUsize::new(0);
    let concurrent = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            // The root arrives first and its deepest dependency last, the
            // opposite of the order they are published in.
            if let Some(index) = chain.archive(key) {
                while arrived.load(Ordering::SeqCst) < index {
                    std::thread::sleep(Duration::from_millis(1));
                }
                arrived.fetch_add(1, Ordering::SeqCst);
            }
            chain.fetch(key)
        })
        .unwrap();
    assert_eq!(arrived.load(Ordering::SeqCst), 6);

    let objects = |install: &gc::LeasedInstall<'_>| -> Vec<_> {
        install.objects().iter().map(|o| o.object.clone()).collect()
    };
    assert_eq!(objects(&concurrent), objects(&sequential));
    assert_eq!(concurrent.root().store_path, path(0));
    for index in 0..6 {
        let link = |store: &Path| fs::read_link(store.join(name(index)).join("link")).unwrap();
        assert_eq!(link(&store), link(&expected));
        assert!(!link(&store).is_absolute());
        assert!(fs::read(store.join(name(index)).join("link")).is_ok());
    }
    assert_eq!(proofs(&store), proofs(&expected));
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 6);
    assert_eq!(stages(&store), 0);
}

/// Fixes the batch size of this thread's installs, which those of other tests
/// in the process would otherwise shrink.
#[cfg(target_os = "linux")]
struct FixedBatch;

#[cfg(target_os = "linux")]
impl FixedBatch {
    fn new(size: usize) -> Self {
        BATCH_SIZE.with(|batch| batch.set(Some(size)));
        Self
    }
}

#[cfg(target_os = "linux")]
impl Drop for FixedBatch {
    fn drop(&mut self) {
        BATCH_SIZE.with(|batch| batch.set(None));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_batch_shares_one_flush_and_reports_only_durable_objects() {
    for (len, batch) in [(3, 12), (12, 12), (12, 5)] {
        let _batch = FixedBatch::new(batch);
        let chain = Chain::new(len);
        let (_temp, store, registry) = setup();
        if !batched_sync(&File::open(&store).unwrap()).unwrap() {
            return;
        }
        DEVICE_FLUSHES.with(|n| n.set(0));
        SYNC_LOG.with(|log| log.borrow_mut().clear());
        drop(chain.install(&registry).unwrap());
        assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), len.div_ceil(batch));
        // The trees, then every rename, dependencies first, then one sync.
        let mut expected = Vec::new();
        for objects in (0..len).rev().collect::<Vec<_>>().chunks(batch) {
            expected.push("sync".to_owned());
            expected.extend(objects.iter().map(|&i| format!("rename {}", name(i))));
            expected.push("sync".to_owned());
        }
        assert_eq!(SYNC_LOG.with(|log| log.take()), expected);
    }
}

#[test]
fn a_link_to_a_missing_dependency_file_is_refused_before_its_object_is_published() {
    // Object 1 links a file object 2 does not have. Its own NAR is intact.
    let chain = Chain::with(4, |index| match index {
        3 => "file".to_owned(),
        1 => format!("{}/absent", path(2)),
        _ => format!("{}/file", path(index + 1)),
    });
    let (_first, sequential_store, registry) = setup();
    let sequential = registry
        .install(chain.client(), &path(0), |key| chain.fetch(key))
        .err()
        .unwrap();
    let (_second, store, registry) = setup();
    let concurrent = chain.install(&registry).err().unwrap();
    assert_eq!(concurrent.to_string(), sequential.to_string());
    assert!(concurrent.to_string().contains(&path(1)), "{concurrent}");
    assert_eq!(chain.installed(&store), [2, 3]);
    assert_eq!(proofs(&store), proofs(&sequential_store));
    assert_eq!(stages(&store), 0);
}

#[test]
fn a_link_outside_the_signed_references_is_refused() {
    // Object 0 references only object 1.
    let chain = Chain::with(3, |index| match index {
        0 => format!("{}/file", path(2)),
        1 => format!("{}/file", path(2)),
        _ => "file".to_owned(),
    });
    let (_temp, store, registry) = setup();
    let error = chain.install(&registry).err().unwrap();
    let Error::Store { path: at, source } = error else {
        panic!("unexpected {error}");
    };
    assert_eq!(at, path(0));
    assert_eq!(source.to_string(), "unverified symlink dependency");
    assert_eq!(chain.installed(&store), [1, 2]);
}

#[test]
fn a_failed_archive_keeps_what_precedes_it_and_a_retry_fetches_the_rest() {
    let chain = Chain::new(6);
    let (_temp, store, registry) = setup();
    let error = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            match chain.archive(key) {
                // Two failures: the one a sequential install meets first is
                // reported, though the other happens earlier.
                Some(2) => {
                    std::thread::sleep(Duration::from_millis(50));
                    Err(io::Error::other("connection reset"))
                }
                Some(0) => Err(io::Error::other("too late")),
                _ => chain.fetch(key),
            }
        })
        .err()
        .unwrap();
    let Error::Store { path: at, source } = error else {
        panic!("unexpected {error}");
    };
    assert_eq!(
        (at, source.to_string()),
        (path(2), "connection reset".into())
    );
    assert_eq!(chain.installed(&store), [3, 4, 5]);
    assert_eq!(stages(&store), 0);
    // Each has its proof, so nothing left behind blocks a collection.
    assert_eq!(proofs(&store).len(), 3);
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 3);

    let fetched = Mutex::new(BTreeSet::new());
    let install = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            if let Some(index) = chain.archive(key) {
                fetched.lock().unwrap().insert(index);
            }
            chain.fetch(key)
        })
        .unwrap();
    assert_eq!(*fetched.lock().unwrap(), BTreeSet::from([0, 1, 2]));
    assert_eq!(install.objects().len(), 6);
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 6);
}

#[test]
fn a_corrupt_archive_is_never_published() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    let wrong = Chain::with(4, |_| "elsewhere".to_owned());
    let error = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            match chain.archive(key) {
                Some(1) => Ok(wrong.0[1].file.as_slice()),
                _ => chain.fetch(key),
            }
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains(&path(1)), "{error}");
    assert_eq!(chain.installed(&store), [2, 3]);
    assert_eq!(stages(&store), 0);
}

// The identity of object `index` with the same path but other contents.
fn conflicting(index: usize) -> Object {
    let bytes = nar(&["(", "type", "regular", "contents", "edit", ")"]);
    let cache = Cache::signed(&path(index), "", &bytes, &bytes);
    cache.client.parse(&path(index), &cache.info).unwrap()
}

#[test]
fn a_conflicting_root_stops_the_install_before_any_archive() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    let wrong = conflicting(2);
    let lease = registry.lease(&wrong).unwrap();
    let attempt = |archives: &AtomicUsize| {
        registry
            .install_concurrent(chain.client(), &path(0), 8, |key| {
                archives.fetch_add(usize::from(chain.archive(key).is_some()), Ordering::SeqCst);
                chain.fetch(key)
            })
            .map(drop)
    };
    let archives = AtomicUsize::new(0);
    let error = attempt(&archives).unwrap_err();
    assert!(
        error.to_string().contains("registered root disagrees"),
        "{error}"
    );
    assert_eq!(archives.load(Ordering::SeqCst), 0);
    assert!(chain.installed(&store).is_empty());
    drop(lease);
    attempt(&archives).unwrap();
    assert_eq!(archives.load(Ordering::SeqCst), 4);
}

#[test]
fn a_root_claimed_during_the_downloads_stops_publication() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    let wrong = conflicting(1);
    let claimed = Mutex::new(None);
    let error = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            // The first to be published, so nothing is yet.
            if chain.archive(key) == Some(3) {
                *claimed.lock().unwrap() = Some(registry.lease(&wrong).unwrap());
            }
            chain.fetch(key)
        })
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("registered root disagrees"),
        "{error}"
    );
    // What precedes the conflict is installed with its proof.
    assert_eq!(chain.installed(&store), [2, 3]);
    assert_eq!(proofs(&store).len(), 2);
    assert_eq!(stages(&store), 0);
    drop(claimed.into_inner().unwrap());
    chain
        .install(&registry)
        .unwrap()
        .publish(|| Ok(()))
        .unwrap();
    // The other way round, the installed object keeps the claim out.
    assert!(registry.pin(&wrong).is_err());
    assert!(registry.lease(&wrong).is_err());
}

#[test]
fn a_proof_for_other_contents_is_never_replaced() {
    let chain = Chain::new(2);
    let (_temp, store, registry) = setup();
    let bytes = nar(&["(", "type", "regular", "contents", "edit", ")"]);
    let other = Cache::signed(&path(1), "", &bytes, &bytes);
    drop(
        registry
            .install_concurrent(&other.client, &path(1), 8, |key| Ok(other.fetch(key)))
            .unwrap(),
    );
    let before = proofs(&store);
    assert!(chain.install(&registry).is_err());
    // Not even once its tree is gone, as after a collection.
    fs::remove_file(store.join(name(1))).unwrap();
    assert!(chain.install(&registry).is_err());
    assert_eq!(proofs(&store), before);
    assert!(chain.installed(&store).is_empty());
}

#[test]
fn installs_of_one_closure_at_once_agree() {
    let chain = Chain::new(12);
    let (_temp, store, registry) = setup();
    let barrier = Barrier::new(3);
    std::thread::scope(|scope| {
        let installs: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    registry
                        .install_concurrent(chain.client(), &path(0), 4, |key| {
                            // Everyone has decided to download everything.
                            if key == chain.url(11) {
                                barrier.wait();
                            }
                            chain.fetch(key)
                        })
                        .unwrap()
                })
            })
            .collect();
        for install in installs {
            assert_eq!(install.join().unwrap().objects().len(), 12);
        }
    });
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 12);
    assert_eq!(proofs(&store).len(), 12);
    assert_eq!(stages(&store), 0);
}

#[test]
fn a_reused_object_waits_for_a_dependency_downloaded_again() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    drop(chain.install(&registry).unwrap());
    // Object 1 stays installed while the object it links into is replaced.
    let lost = store.join(name(2));
    fs::set_permissions(&lost, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&lost).unwrap();
    let install = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            assert!(matches!(chain.archive(key), None | Some(2)));
            chain.fetch(key)
        })
        .unwrap();
    assert_eq!(install.objects().len(), 4);
    assert_eq!(fs::read(store.join(name(1)).join("link")).unwrap(), b"2");
}

#[test]
fn reuse_verifies_contents_and_accepts_only_recorded_links() {
    let chain = Chain::new(3);
    let (temp, store, registry) = setup();
    registry.enable_links().unwrap();
    let install = chain.install(&registry).unwrap();
    let objects: Vec<_> = install.objects().iter().map(|o| &o.object).collect();
    let linked = temp.path().join("prefix");
    let file = store.join(name(1)).join("file");
    fs::hard_link(&file, &linked).unwrap();
    assert!(chain.install(&registry).is_err());
    fs::remove_file(&linked).unwrap();
    registry.record_links(&objects).unwrap();
    fs::hard_link(&file, &linked).unwrap();
    drop(chain.install(&registry).unwrap());
    // An edit through the prefix reaches the store and is caught.
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&linked, "x").unwrap();
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(chain.install(&registry).is_err());
}

#[test]
fn missing_proofs_are_recorded_on_reuse() {
    let chain = Chain::new(3);
    let (_temp, store, registry) = setup();
    // As an install leaves them that stops between the renames of its trees
    // and those of their proofs.
    chain
        .client()
        .install(&path(0), &store, |key| chain.fetch(key))
        .unwrap();
    assert!(registry.objects(chain.client()).unwrap().is_empty());
    let install = registry
        .install_concurrent(chain.client(), &path(0), 8, |key| {
            assert!(chain.archive(key).is_none());
            chain.fetch(key)
        })
        .unwrap();
    assert_eq!(install.objects().len(), 3);
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 3);
}

#[test]
fn interrupted_install_process() {
    if std::env::var_os("MISE_PKG_TEST_CONCURRENT_CHILD").is_none() {
        return;
    }
    let registry = Registry::open(Path::new("store")).unwrap();
    let chain = Chain::new(6);
    let _ = registry.install_concurrent(chain.client(), &path(0), 8, |key| {
        // Later objects cannot be published before this one, whether or not
        // the filesystem batches, so they stay staged. A download can have a
        // stage of its own for a moment, without a file of an object.
        let unpacked = |stage: &fs::DirEntry| {
            is_stage_name(&stage.file_name()) && stage.path().join("file").exists()
        };
        if chain.archive(key) == Some(3) {
            for _ in 0..500 {
                let entries = fs::read_dir("store").unwrap();
                if entries
                    .filter(|entry| unpacked(entry.as_ref().unwrap()))
                    .count()
                    >= 3
                {
                    std::process::exit(17);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            std::process::exit(1);
        }
        chain.fetch(key)
    });
    unreachable!("the install outlived its process");
}

#[test]
fn an_interrupted_install_is_recovered() {
    let (temp, store, registry) = setup();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::gc::concurrent::interrupted_install_process",
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("MISE_PKG_TEST_CONCURRENT_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(17));
    assert!(stages(&store) > 0);
    // A crash can also leave proofs written but not yet named.
    let stale = store.join(PROOFS).join(".pending-0123456789abcdef");
    fs::write(&stale, "unfinished").unwrap();

    let chain = Chain::new(6);
    let install = chain.install(&registry).unwrap();
    assert_eq!(install.objects().len(), 6);
    assert_eq!(stages(&store), 0);
    drop(install);
    // Collection removes what nothing can finish, and no committed proof.
    let reclaimed = registry
        .reclaim(chain.client(), 1, 0, 0, || Ok(vec![]))
        .unwrap();
    assert_eq!(reclaimed.objects, 0);
    assert!(!stale.exists());
    assert_eq!(registry.objects(chain.client()).unwrap().len(), 6);
}

#[test]
fn collection_clears_what_a_killed_download_left() {
    let chain = Chain::new(2);
    let (_temp, store, registry) = setup();
    drop(chain.install(&registry).unwrap());
    let reclaim = || registry.reclaim(chain.client(), 1, 0, 0, || Ok(vec![]));
    // An anonymous file where it needs a name for a moment, now and in 1.5.
    let stage = crate::store::Stage::new(&store, 40).unwrap();
    fs::write(stage.dir.path().join(".tmpAb12Cd"), "").unwrap();
    let left = store.join(".tmpAb12Cd");
    fs::write(&left, "").unwrap();
    // A download holds the store, and its files stay.
    let download = private_dir(&store).unwrap();
    assert_eq!(reclaim().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert!(left.exists() && stages(&store) == 1);
    drop(download);
    let stage = {
        let crate::store::Stage { dir, lock } = stage;
        drop(lock);
        dir.keep()
    };
    reclaim().unwrap();
    assert!(!left.exists() && !stage.exists());
    fs::write(&left, "").unwrap();
    Registry::initialize(&store).unwrap();
    assert!(!left.exists());

    // Anything else is refused as before, and stays.
    for (name, text) in [
        (".tmpAb12Cd", "text"),
        (".tmpAb12C", ""),
        (".tmpAb12Cde", ""),
        (".tmpAb12C-", ""),
        ("tmpAb12Cd", ""),
    ] {
        let other = store.join(name);
        fs::write(&other, text).unwrap();
        assert!(reclaim().is_err(), "{name}");
        fs::remove_file(other).unwrap();
    }
    fs::create_dir(&left).unwrap();
    assert!(reclaim().is_err());
    fs::remove_dir(&left).unwrap();
    std::os::unix::fs::symlink("empty", &left).unwrap();
    assert!(reclaim().is_err());
    fs::remove_file(&left).unwrap();
    reclaim().unwrap();
}

#[test]
fn a_store_that_is_no_longer_admitted_is_not_cleaned() {
    use crate::system::ADMITTED;
    let chain = Chain::new(2);
    let (_temp, store, registry) = setup();
    drop(chain.install(&registry).unwrap());
    let reclaim = || registry.reclaim(chain.client(), 1, 0, 0, || Ok(vec![]));
    let inspect = || registry.with_candidates(chain.client(), 1, 0, || Ok(vec![]), |_, _| Ok(()));
    let limited = |admitted: usize, run: &dyn Fn() -> io::Result<()>| {
        ADMITTED.set(Some(admitted));
        let result = run();
        ADMITTED.set(None);
        result
    };
    // An observation doesn't need it.
    limited(0, &inspect).unwrap();
    let left = store.join(".tmpAb12Cd");
    let stage = store.join(format!("{STAGE_PREFIX}{}", "a".repeat(24)));
    fs::write(&left, "").unwrap();
    fs::create_dir(&stage).unwrap();
    let refused = |admitted, run: &dyn Fn() -> io::Result<()>| {
        let error = limited(admitted, run).unwrap_err();
        assert_eq!(error.to_string(), "not admitted");
    };
    let initialize = || Registry::initialize(&store).map(drop);
    // Also if that changes after the first look.
    refused(0, &initialize);
    refused(1, &initialize);
    refused(0, &|| reclaim().map(drop));
    assert!(limited(0, &inspect).is_err());
    assert!(left.exists() && stage.exists());
    refused(1, &|| reclaim().map(drop));
    assert!(stage.exists());
    reclaim().unwrap();
    assert!(!left.exists() && !stage.exists());
}

const MOUNTED: &str = "TEST_STORE_MOUNTED_STAGE";

// Runs inside the mount namespace that bwrap sets up.
#[test]
#[ignore = "run by a_mount_inside_a_stage_keeps_its_contents"]
fn mounted_stage_child() {
    let store = std::path::PathBuf::from(std::env::var_os(MOUNTED).unwrap());
    let error = crate::store::clear_stages(&store).unwrap_err();
    assert!(error.to_string().contains("mount inside"), "{error}");
}

// Needs bwrap and user namespaces, and skips without them.
#[test]
fn a_mount_inside_a_stage_keeps_its_contents() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    // Also where the removal would first move a deep directory.
    for depth in [0, 1, crate::nar::MAX_DEPTH - 1, crate::nar::MAX_DEPTH + 2] {
        let (temp, store, _registry) = setup();
        let stage = store.join(format!("{STAGE_PREFIX}{}", "a".repeat(24)));
        let mut target = stage.clone();
        target.extend(std::iter::repeat_n("d", depth));
        fs::create_dir_all(&target).unwrap();
        let mounted = temp.path().join("mounted");
        fs::create_dir(&mounted).unwrap();
        fs::write(mounted.join("file"), "data").unwrap();
        fs::set_permissions(&mounted, fs::Permissions::from_mode(0o750)).unwrap();
        let bwrap = |args: &[&std::ffi::OsStr]| {
            Command::new("bwrap")
                .args(["--dev-bind", "/", "/"])
                .args(args)
                .env(MOUNTED, &store)
                .status()
        };
        if !bwrap(&["--".as_ref(), "true".as_ref()]).is_ok_and(|status| status.success()) {
            eprintln!("skipped: bwrap cannot create a mount namespace here");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let test = module_path!().split_once("::").unwrap().1;
        let status = bwrap(&[
            "--bind".as_ref(),
            mounted.as_os_str(),
            target.as_os_str(),
            "--".as_ref(),
            exe.as_os_str(),
            "--exact".as_ref(),
            format!("{test}::mounted_stage_child").as_ref(),
            "--ignored".as_ref(),
            "--quiet".as_ref(),
        ]);
        assert!(status.unwrap().success(), "{depth}");
        assert_eq!(fs::read(mounted.join("file")).unwrap(), b"data");
        let mode = mounted.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o750);
        // Without the mount, it goes.
        crate::store::clear_stages(&store).unwrap();
        assert!(!stage.exists());
    }
}

#[test]
fn an_anonymous_file_leaves_no_name() {
    let (_temp, store, _registry) = setup();
    let count = || fs::read_dir(&store).unwrap().count();
    let before = count();
    let mut file = crate::store::anonymous_file(&store).unwrap();
    file.write_all(b"text").unwrap();
    assert_eq!(file.metadata().unwrap().nlink(), 0);
    assert_eq!(count(), before);
}

#[test]
fn a_failed_install_records_what_it_reused() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    // The first two are in the store without proofs.
    chain
        .client()
        .install(&path(2), &store, |key| chain.fetch(key))
        .unwrap();
    assert!(registry.objects(chain.client()).unwrap().is_empty());
    let attempt = |refused: usize| {
        registry
            .install_concurrent(chain.client(), &path(0), 8, |key| {
                if chain.archive(key) == Some(refused) {
                    return Err(io::Error::other("connection reset"));
                }
                chain.fetch(key)
            })
            .map(drop)
    };
    // Nothing is published after them that would settle them.
    assert!(attempt(1).is_err());
    assert_eq!(chain.installed(&store), [2, 3]);
    assert_eq!(proofs(&store).len(), 2);
    assert!(attempt(0).is_err());
    assert_eq!(chain.installed(&store), [1, 2, 3]);
    assert_eq!(proofs(&store).len(), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn proofs_before_a_failed_report_are_made_durable() {
    let chain = Chain::new(4);
    let (_temp, store, _registry) = setup();
    if !batched_sync(&File::open(&store).unwrap()).unwrap() {
        return;
    }
    let _batch = FixedBatch::new(4);
    let mut events = Vec::new();
    let error = chain
        .client()
        .install_concurrent(
            &path(0),
            &store,
            8,
            false,
            |key| chain.fetch(key),
            |event| {
                match event {
                    crate::store::InstallEvent::Verified(object, _) => {
                        events.push(object.store_path.clone());
                        if object.store_path == path(2) {
                            return Err(io::Error::other("conflicting record"));
                        }
                    }
                    crate::store::InstallEvent::Reported => events.push("reported".to_owned()),
                    _ => {}
                }
                Ok(())
            },
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("conflicting record"), "{error}");
    assert_eq!(events, [path(3), path(2), "reported".to_owned()]);
}

#[test]
fn an_alias_published_during_the_downloads_stops_only_its_object() {
    let chain = Chain::new(4);
    let (_temp, store, registry) = setup();
    let alias = format!("{}-alias", name(1).split_once('-').unwrap().0);
    assert!(
        registry
            .install_concurrent(chain.client(), &path(0), 8, |key| {
                if chain.archive(key) == Some(3) {
                    fs::write(store.join(&alias), "")?;
                }
                chain.fetch(key)
            })
            .is_err()
    );
    assert_eq!(chain.installed(&store), [2, 3]);
    assert_eq!(proofs(&store).len(), 2);
}

#[test]
fn a_refused_batch_still_records_what_was_reused() {
    let chain = Chain::new(2);
    let (_temp, store, registry) = setup();
    chain
        .client()
        .install(&path(1), &store, |key| chain.fetch(key))
        .unwrap();
    let wrong = conflicting(0);
    let claimed = Mutex::new(None);
    let result = registry.install_concurrent(chain.client(), &path(0), 8, |key| {
        if chain.archive(key) == Some(0) {
            *claimed.lock().unwrap() = Some(registry.lease(&wrong).unwrap());
        }
        chain.fetch(key)
    });
    assert!(result.is_err());
    assert_eq!(chain.installed(&store), [1]);
    assert_eq!(proofs(&store).len(), 1);
}
