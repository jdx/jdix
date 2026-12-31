//! Syncing each file and directory of a staged object on a few threads.
use super::super::syncs::{HOOK, Hook, THREADS};
use super::*;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const FILES: usize = 40;

/// An object with files `d<i>/f<i>`, two directories deep.
fn object() -> Vec<u8> {
    let names: Vec<_> = (0..FILES)
        .map(|i| (format!("d{i:02}"), format!("f{i:02}")))
        .collect();
    let mut tokens = vec!["(", "type", "directory"];
    for (dir, file) in &names {
        tokens.extend(["entry", "(", "name", dir, "node", "(", "type", "directory"]);
        tokens.extend(["entry", "(", "name", file, "node", "(", "type", "regular"]);
        tokens.extend(["contents", file, ")", ")", ")", ")"]);
    }
    tokens.push(")");
    nar(&tokens)
}

struct Test {
    _temp: crate::temp::TempDir,
    store: PathBuf,
}

impl Test {
    fn new() -> Self {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap().join("store");
        private_dir(&store).unwrap();
        Self { _temp: temp, store }
    }

    fn links(&self) -> nar::Links<'_> {
        nar::Links {
            max_nodes: crate::nar::MAX_NODES,
            store: &self.store,
            dependencies: HashSet::new(),
            own: None,
            references: &nar::no_references,
            verbatim: true,
            check_root_reference: true,
            fingerprinted: false,
            deferred: None,
            tree_check: None,
        }
    }

    /// Stage `bytes` as on a filesystem that one sync does not cover, with
    /// `hook` in place of each fsync, given the path below the stage.
    fn stage(
        &self,
        threads: usize,
        bytes: &[u8],
        expected: &[u8],
        hook: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<Staged> {
        let store = self.store.clone();
        let hook: Hook = Arc::new(move |file| {
            use std::os::fd::AsRawFd;
            let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            // A failed extraction removes its stage before the last syncs end.
            let path = path.to_str().unwrap();
            let path = Path::new(path.strip_suffix(" (deleted)").unwrap_or(path));
            let mut below = path.strip_prefix(&store).unwrap().components();
            below.next();
            // Its mode and time are part of what the sync makes durable.
            let meta = file.metadata()?;
            assert_eq!((meta.mtime(), meta.mode() & 0o222), (1, 0), "{path:?}");
            hook(below.as_path().to_str().unwrap())
        });
        HOOK.set(Some(hook));
        THREADS.set(Some(threads));
        let hash = nix_hash(&Sha256::digest(expected).into());
        let expected = (expected.len() as u64, hash.as_str());
        let staged = stage_archive(&self.links(), NAME, expected, false, || Ok(bytes));
        HOOK.set(None);
        THREADS.set(None);
        staged
    }

    fn error(
        &self,
        threads: usize,
        bytes: &[u8],
        expected: &[u8],
        hook: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
    ) -> String {
        let error = self.stage(threads, bytes, expected, hook).err().unwrap();
        // Neither an object nor its stage is left.
        assert_eq!(fs::read_dir(&self.store).unwrap().count(), 0);
        error.to_string()
    }
}

#[test]
fn every_file_and_directory_is_synced_before_staging_ends() {
    let bytes = object();
    let mut expected = BTreeSet::from([String::new()]);
    for i in 0..FILES {
        expected.insert(format!("d{i:02}"));
        expected.insert(format!("d{i:02}/f{i:02}"));
    }
    for threads in [0, 2, 8] {
        let test = Test::new();
        let synced = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&synced);
        let staged = test
            .stage(threads, &bytes, &bytes, move |path| {
                std::thread::sleep(Duration::from_millis(1));
                log.lock().unwrap().push(path.to_owned());
                Ok(())
            })
            .unwrap();
        let synced = std::mem::take(&mut *synced.lock().unwrap());
        assert_eq!(synced.len(), expected.len(), "{threads}: each once");
        assert_eq!(BTreeSet::from_iter(synced), expected);
        assert_eq!(fs::read(staged.tree.join("d07/f07")).unwrap(), b"f07");
    }
}

#[test]
fn the_first_failed_sync_is_reported_and_nothing_stays() {
    let bytes = object();
    // The last file extracted, the first directory and the root also fail,
    // and all of them sooner.
    let failing = |path: &str| match path {
        "d20/f20" => {
            std::thread::sleep(Duration::from_millis(50));
            Err(io::Error::other("the first"))
        }
        "d21/f21" | "d39/f39" | "d00" | "" => Err(io::Error::other(path.to_owned())),
        _ => Ok(()),
    };
    for threads in [0, 2, 8] {
        let test = Test::new();
        assert_eq!(test.error(threads, &bytes, &bytes, failing), "the first");
        let root = |path: &str| match path {
            "" => Err(io::Error::other("the root")),
            _ => Ok(()),
        };
        assert_eq!(test.error(threads, &bytes, &bytes, root), "the root");
        test.stage(threads, &bytes, &bytes, |_| Ok(())).unwrap();
    }
}

#[test]
fn a_failed_sync_precedes_later_errors() {
    let bytes = object();
    let slow = |path: &str| match path {
        "d30/f30" => {
            std::thread::sleep(Duration::from_millis(50));
            Err(io::Error::other("the sync"))
        }
        _ => Ok(()),
    };
    let cut = &bytes[..bytes.len() * 7 / 8];
    let other = nar(&["(", "type", "directory", ")"]);
    for threads in [0, 2, 8] {
        let test = Test::new();
        // An archive that ends early, and a tree that is not the signed one.
        for (archive, signed) in [(cut, &bytes), (&bytes[..], &other)] {
            assert_eq!(test.error(threads, archive, signed, slow), "the sync");
            let own = test.error(threads, archive, signed, |_| Ok(()));
            assert!(!own.contains("sync"), "{own}");
        }
    }
}

#[test]
fn a_sync_that_panics_fails_the_object() {
    let bytes = object();
    let test = Test::new();
    let error = test.error(4, &bytes, &bytes, |path| match path {
        "d30/f30" => panic!("expected by this test"),
        _ => Ok(()),
    });
    assert_eq!(error, "syncing a file stopped unexpectedly");
}

#[test]
fn a_small_object_and_one_sync_for_all_need_no_threads() {
    let test = Test::new();
    let threads = Arc::new(Mutex::new(HashSet::new()));
    let log = Arc::clone(&threads);
    let small = nar(&["(", "type", "regular", "contents", "data", ")"]);
    test.stage(8, &small, &small, move |_| {
        let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
        log.insert(std::thread::current().id());
        Ok(())
    })
    .unwrap();
    let here = HashSet::from([std::thread::current().id()]);
    assert_eq!(*threads.lock().unwrap(), here);
    // Where one sync covers the object, no file gets its own.
    HOOK.set(Some(Arc::new(|_| Err(io::Error::other("a sync")))));
    let bytes = object();
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let expected = (bytes.len() as u64, hash.as_str());
    let staged = stage_archive(&test.links(), NAME, expected, true, || Ok(bytes.as_slice()));
    HOOK.set(None);
    staged.unwrap();
}
