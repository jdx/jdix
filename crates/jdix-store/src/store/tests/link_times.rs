//! The times of symbolic links, which only a sync of the whole filesystem
//! makes durable everywhere. A power cut on ZFS reset them.
use super::*;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};

const WAYS: [&str; 3] = ["linked", "verbatim", "concurrent"];

fn install(cache: &Cache, store: &Path, way: &str) -> Result<(), Error> {
    let fetch = |key: &str| Ok(cache.fetch(key));
    let check = |_: &[crate::CachedObject]| Ok::<_, Error>(());
    let mut verified = VerifiedObjects::default();
    match way {
        "linked" => cache.install(store).map(drop),
        "verbatim" => cache.client.install_verbatim(ROOT, store, fetch).map(drop),
        "concurrent" => cache
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[ROOT],
                store,
                &mut verified,
                2,
                fetch,
                check,
            )
            .map(drop),
        way => panic!("{way}"),
    }
}

/// Give `path` the time of now, as a link that lost its own has.
fn touch(path: &Path) {
    let now = Timespec {
        tv_sec: 1_798_510_741,
        tv_nsec: 230_139_158,
    };
    let times = Timestamps {
        last_access: now,
        last_modification: now,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
}

fn mtime(path: &Path) -> (i64, i64) {
    let meta = path.symlink_metadata().unwrap();
    (meta.mtime(), meta.mtime_nsec())
}

/// Two links, one of them in a directory, and a file.
fn object() -> Vec<u8> {
    let link = |name, target| {
        let node = ["node", "(", "type", "symlink", "target", target, ")", ")"];
        [&["entry", "(", "name", name][..], &node].concat()
    };
    let mut tokens = vec!["(", "type", "directory", "entry", "(", "name", "dir"];
    tokens.extend(["node", "(", "type", "directory"]);
    tokens.extend(["entry", "(", "name", "file", "node", "(", "type"]);
    tokens.extend(["regular", "contents", "data", ")", ")"]);
    tokens.extend(link("inner", "file"));
    tokens.extend([")", ")"]);
    tokens.extend(link("outer", "dir/file"));
    tokens.push(")");
    nar(&tokens)
}

const LINKS: [&str; 2] = ["dir/inner", "outer"];

#[test]
fn an_install_restores_the_times_of_links() {
    let bytes = object();
    let cache = Cache::new(&bytes, &bytes);
    for way in WAYS {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        install(&cache, &store, way).unwrap();
        let object = store.join(NAME);
        let inode = object.symlink_metadata().unwrap().ino();
        for links in [&LINKS[..1], &LINKS] {
            for link in links {
                touch(&object.join(link));
            }
            DEVICE_FLUSHES.set(0);
            // It is there, so nothing is downloaded again.
            let offline = Cache {
                client: cache.client.clone(),
                info: cache.info.clone(),
                file: Vec::new(),
            };
            install(&offline, &store, way).unwrap();
            for link in LINKS {
                assert_eq!(mtime(&object.join(link)), (1, 0), "{way} {link}");
            }
            assert_eq!(object.symlink_metadata().unwrap().ino(), inode);
            assert_eq!(DEVICE_FLUSHES.get(), 1, "{way}");
            // It is as good as new for every other check, too.
            install(&offline, &store, way).unwrap();
            assert_eq!(DEVICE_FLUSHES.get(), 1, "{way}");
        }
    }
}

/// The checks of a plain install.
fn strict(store: &Path) -> nar::Links<'_> {
    nar::Links {
        store,
        max_nodes: crate::nar::MAX_NODES,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: false,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    }
}

/// Whenever another install does it, this one succeeds too.
#[test]
fn another_install_can_restore_the_times_of_links_meanwhile() {
    let bytes = object();
    let cache = Cache::new(&bytes, &bytes);
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let mut restored = Vec::new();
    for call in 1..=4 {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap().join("store");
        install(&cache, &store, "linked").unwrap();
        let path = store.join(NAME);
        let link = path.join("outer");
        touch(&link);
        let calls = std::cell::Cell::new(0);
        // This is asked for at several points of the check.
        let linked = || {
            calls.set(calls.get() + 1);
            if calls.get() == call {
                nar::normalize_mtime(&link)?;
            }
            Ok(false)
        };
        let links = strict(&store);
        DEVICE_FLUSHES.set(0);
        let expected = (bytes.len() as u64, hash.as_str());
        let there = verify_there(&path, &links, expected, &linked);
        assert!(there.unwrap(), "call {call}");
        assert_eq!(mtime(&link), (1, 0));
        restored.push(DEVICE_FLUSHES.get());
    }
    // Only one that found nothing wrong has nothing to sync.
    assert_eq!(restored, [0, 1, 1, 1]);
}

#[test]
fn an_error_of_the_system_during_the_repair_is_reported() {
    let bytes = object();
    let cache = Cache::new(&bytes, &bytes);
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    install(&cache, &store, "linked").unwrap();
    let path = store.join(NAME);
    touch(&path.join("outer"));
    let links = strict(&store);
    let expected = (bytes.len() as u64, hash.as_str());
    for (kind, reported) in [
        (io::ErrorKind::StorageFull, "failed"),
        (io::ErrorKind::InvalidData, "modification time"),
    ] {
        let calls = std::cell::Cell::new(0);
        // Asked for twice by the check that finds the damage.
        let linked = || {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 | 2 => Ok(false),
                _ => Err(io::Error::new(kind, "failed")),
            }
        };
        let error = verify_there(&path, &links, expected, &linked).unwrap_err();
        assert_eq!(error.kind(), kind);
        assert!(error.to_string().contains(reported), "{error}");
    }
}

#[test]
fn anything_else_that_is_wrong_is_still_refused() {
    let bytes = object();
    let cache = Cache::new(&bytes, &bytes);
    let writable = |path: &Path, change: &dyn Fn()| {
        let mode = path.metadata().unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        change();
        fs::set_permissions(path, mode).unwrap();
        nar::normalize_mtime(path).unwrap();
    };
    type Damage<'a> = (&'a str, &'a dyn Fn(&Path));
    let damage: [Damage<'_>; 8] = [
        ("a file's time", &|at| touch(&at.join("dir/file"))),
        ("a directory's time", &|at| touch(&at.join("dir"))),
        ("the root's time", &touch),
        ("contents", &|at| {
            let file = at.join("dir/file");
            writable(&file, &|| fs::write(&file, "evil").unwrap());
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        }),
        ("a mode", &|at| {
            let mode = fs::Permissions::from_mode(0o555);
            fs::set_permissions(at.join("dir/file"), mode).unwrap();
        }),
        ("where a link leads", &|at| {
            writable(at, &|| {
                fs::remove_file(at.join("outer")).unwrap();
                symlink("dir", at.join("outer")).unwrap();
            });
        }),
        ("a missing link", &|at| {
            writable(at, &|| fs::remove_file(at.join("outer")).unwrap());
        }),
        ("one more link", &|at| {
            writable(at, &|| symlink("dir", at.join("more")).unwrap());
        }),
    ];
    for way in WAYS {
        for (what, change) in &damage {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().join("store");
            install(&cache, &store, way).unwrap();
            let object = store.join(NAME);
            change(&object);
            let link = object.join("dir/inner");
            touch(&link);
            let before = mtime(&link);
            for _ in 0..2 {
                let error = install(&cache, &store, way).unwrap_err();
                assert!(
                    matches!(&error, Error::Store { source, .. }
                        if source.kind() == io::ErrorKind::InvalidData),
                    "{way}, {what}: {error}"
                );
                // It is left as it was found.
                assert_eq!(mtime(&link), before, "{way}, {what}");
            }
        }
    }
}

#[test]
fn a_check_that_writes_nothing_leaves_the_times_of_links() {
    let bytes = object();
    let cache = Cache::new(&bytes, &bytes);
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    install(&cache, &store, "verbatim").unwrap();
    let link = store.join(NAME).join("outer");
    touch(&link);
    let before = mtime(&link);
    let key = format!("{}.narinfo", &NAME[..32]);
    let check = || Present::new(&store).narinfo(&cache.client, &key, &cache.info);
    assert_eq!(check().unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(mtime(&link), before);
    install(&cache, &store, "verbatim").unwrap();
    check().unwrap();
}

/// Where each file is synced on its own, an object with links needs one more
/// sync before it is published, and one without them doesn't.
#[cfg(target_os = "linux")]
#[test]
fn links_are_synced_with_the_filesystem_before_the_object_is_published() {
    let plain = ["(", "type", "directory"];
    let file = ["entry", "(", "name", "file", "node", "(", "type", "regular"];
    let plain = nar(&[&plain[..], &file, &["contents", "data", ")", ")", ")"]].concat());
    for batched in [false, true] {
        for (bytes, links) in [(object(), true), (plain.clone(), false)] {
            let cache = Cache::new(&bytes, &bytes);
            for way in WAYS {
                let temp = crate::temp::tempdir().unwrap();
                let store = temp.path().join("store");
                BATCHED.set(Some(batched));
                DEVICE_FLUSHES.set(0);
                SYNC_LOG.take();
                install(&cache, &store, way).unwrap();
                BATCHED.set(None);
                let log = SYNC_LOG.take();
                let flushes = usize::from(batched || links);
                assert_eq!(DEVICE_FLUSHES.get(), flushes, "{way}: {log:?}");
                let renamed = log.iter().position(|e| e.starts_with("rename")).unwrap();
                assert_eq!(renamed, flushes, "{way}: {log:?}");
            }
        }
    }
}
