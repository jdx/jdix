#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_nix_build::capture_cache::{CaptureAttempt, CaptureCache, CaptureKey};
use jdix_nix_build::{BuildError, DevShellEnv, SandboxError};
use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn make_cache(temp: &Path) -> CaptureCache {
    fs::set_permissions(temp, fs::Permissions::from_mode(0o700)).unwrap();
    CaptureCache::open(&temp.join("cache")).unwrap()
}

fn fake_env(inputs_dir: &Path, marker: &str) -> DevShellEnv {
    let mut variables = BTreeMap::new();
    variables.insert("PATH".into(), format!("{}/bin", inputs_dir.display()));
    variables.insert("SHELL_MARKER".into(), marker.into());
    DevShellEnv {
        variables,
        functions: String::new(),
        function_names: Vec::new(),
        hook: None,
        dropped: Vec::new(),
    }
}

fn key<'a>(flake_lock: &'a [u8], derivation: &'a str, trust: &'a [u8]) -> CaptureKey<'a> {
    CaptureKey {
        flake_lock,
        derivation,
        trust,
        salt: b"v1",
    }
}

fn is_exclusively_lockable(lock_path: &Path) -> bool {
    let file = File::open(lock_path).unwrap();
    match file.try_lock() {
        Ok(()) => {
            file.unlock().unwrap();
            true
        }
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(err)) => panic!("unexpected lock error: {err}"),
    }
}

#[test]
fn cache_hit_holds_shared_lock_and_verifies_fill_identity() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");

    let mut captures = 0usize;
    let first = cache
        .capture_with("00", key_a, |inputs| {
            captures += 1;
            fs::write(inputs.join("shell-a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();
    assert_eq!(captures, 1);
    assert_eq!(first.slot, "00");
    assert_eq!(first.env.variables["SHELL_MARKER"], "shell-a");

    // While the returned capture is held, an exclusive lock on the slot is blocked.
    let lock_path = temp.path().join("cache/l/.lock-00");
    assert!(!is_exclusively_lockable(&lock_path));

    // A concurrent lookup succeeds under a shared lock without re-capturing.
    let second = cache.lookup(key_a).unwrap().expect("expected cache hit");
    assert_eq!(second.fill, first.fill);
    assert_eq!(second.env, first.env);
    assert_eq!(second.inputs_dir, first.inputs_dir);

    // Calling capture_with again hits the cache and does not invoke the callback.
    let third = cache
        .capture_with("00", key_a, |_| {
            captures += 1;
            panic!("warm cache hit should not re-capture");
        })
        .unwrap();
    assert_eq!(captures, 1);
    assert_eq!(third.fill, first.fill);

    drop(first);
    drop(second);
    assert!(!is_exclusively_lockable(&lock_path));
    drop(third);
    assert!(is_exclusively_lockable(&lock_path));
}

#[test]
fn refilling_slot_with_another_shell_rejects_old_record() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");
    let key_b = key(b"lock-b", "/nix/store/bbb-shell-b.drv", b"trust-b");

    // Populate slot 00 with Shell A.
    let cap_a = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("marker"), b"shell-a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();
    let fill_a = cap_a.fill.clone();
    drop(cap_a);

    // Snapshot the on-disk record for Shell A before refilling, so we can also
    // prove a surviving stale record is rejected by the fill-identity check.
    let records_dir = temp.path().join("cache/c");
    let record_a_path = fs::read_dir(&records_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .expect("record for Shell A");
    let record_a_bytes = fs::read(&record_a_path).unwrap();

    // Refill slot 00 with Shell B: first call sees Shell A's contents and reports
    // SlotMismatch; capture_with empties the slot and retries on the empty dir.
    let mut attempts = 0usize;
    let cap_b = cache
        .capture_with("00", key_b, |inputs| {
            attempts += 1;
            if inputs.join("marker").exists() {
                return Ok(CaptureAttempt::SlotMismatch);
            }
            fs::write(inputs.join("marker"), b"shell-b").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-b")))
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_ne!(cap_b.fill, fill_a);
    assert_eq!(cap_b.env.variables["SHELL_MARKER"], "shell-b");
    drop(cap_b);

    // Shell A's record was invalidated when slot 00 was emptied.
    assert!(!record_a_path.exists());
    assert!(cache.lookup(key_a).unwrap().is_none());

    // Even if the stale record file survives on disk, the fill identity check
    // under the slot's shared lock refuses to apply it.
    fs::write(&record_a_path, &record_a_bytes).unwrap();
    assert!(cache.lookup(key_a).unwrap().is_none());

    // Shell B's capture still hits cleanly.
    let hit_b = cache.lookup(key_b).unwrap().expect("Shell B should hit");
    assert_eq!(hit_b.env.variables["SHELL_MARKER"], "shell-b");
}

#[test]
fn emptying_slot_invalidates_its_records_and_preserves_other_slots() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");
    let key_b = key(b"lock-b", "/nix/store/bbb-shell-b.drv", b"trust-b");

    let cap_a = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();
    drop(cap_a);

    let cap_b = cache
        .capture_with("01", key_b, |inputs| {
            fs::write(inputs.join("b"), b"b").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-b")))
        })
        .unwrap();
    let fill_b = cap_b.fill.clone();
    drop(cap_b);

    cache.empty_slot("00").unwrap();

    assert!(cache.fill_id("00").unwrap().is_none());
    assert!(!cache.slot_dir("00").unwrap().exists());
    assert!(cache.lookup(key_a).unwrap().is_none());

    // Slot 01 is untouched.
    let hit_b = cache.lookup(key_b).unwrap().expect("slot 01 should remain");
    assert_eq!(hit_b.slot, "01");
    assert_eq!(hit_b.fill, fill_b);
}

#[test]
fn lookup_never_fills_or_mutates_slots_for_activation() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");

    // On an empty cache, lookup misses and creates nothing in l/ or c/.
    assert!(cache.lookup(key_a).unwrap().is_none());
    assert!(
        fs::read_dir(temp.path().join("cache/l"))
            .unwrap()
            .next()
            .is_none()
    );
    assert!(
        fs::read_dir(temp.path().join("cache/c"))
            .unwrap()
            .next()
            .is_none()
    );

    // Populate slot 00, then remove its contents externally while leaving
    // .fill-00 behind: lookup must treat the missing inputs as a miss.
    let cap_a = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();
    let inputs_dir = cap_a.inputs_dir.clone();
    drop(cap_a);

    fs::remove_dir_all(&inputs_dir).unwrap();
    assert!(cache.lookup(key_a).unwrap().is_none());
    assert!(!inputs_dir.exists());
}

#[test]
fn keep_across_exec_holds_shared_lock_for_child_lifetime() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");

    let cap = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();

    let lock_path = temp.path().join("cache/l/.lock-00");
    let inherited = cap.lock.keep_across_exec().unwrap();
    assert!(
        !rustix::io::fcntl_getfd(&inherited)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    // Name the program by its full path. For a bare name, macOS starts a
    // process for each directory in PATH until one has the program. A process
    // whose start failed exits on its own, and until it has, it holds a copy
    // of the locked descriptor that no one can wait for.
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exec sleep 30"])
        .stdin(Stdio::from(inherited))
        .spawn()
        .unwrap();

    // Parent no longer owns the File, yet the child holds the shared lock.
    assert!(!is_exclusively_lockable(&lock_path));

    child.kill().unwrap();
    child.wait().unwrap();

    // Once the child exits, the kernel releases the shared lock.
    assert!(is_exclusively_lockable(&lock_path));
}

#[test]
fn capture_key_separates_flake_lock_derivation_trust_and_salt() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let base = CaptureKey {
        flake_lock: b"lock-1",
        derivation: "/nix/store/drv-1.drv",
        trust: b"trust-1",
        salt: b"salt-1",
    };

    let cap = cache
        .capture_with("00", base, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "base")))
        })
        .unwrap();
    drop(cap);

    let variants = [
        CaptureKey {
            flake_lock: b"lock-2",
            ..base
        },
        CaptureKey {
            derivation: "/nix/store/drv-2.drv",
            ..base
        },
        CaptureKey {
            trust: b"trust-2",
            ..base
        },
        CaptureKey {
            salt: b"salt-2",
            ..base
        },
    ];
    for variant in variants {
        assert!(cache.lookup(variant).unwrap().is_none(), "{variant:?}");
    }
}

#[test]
fn setup_and_sandbox_errors_do_not_destroy_existing_slot() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");
    let key_b = key(b"lock-b", "/nix/store/bbb-shell-b.drv", b"trust-b");

    let cap_a = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();
    let fill_a = cap_a.fill.clone();
    drop(cap_a);

    let err = cache
        .capture_with("00", key_b, |_| {
            Err(BuildError::Sandbox(SandboxError::Launch(
                std::io::Error::new(std::io::ErrorKind::NotFound, "bwrap"),
            )))
        })
        .unwrap_err();
    assert!(matches!(err, BuildError::Sandbox(_)));

    // A setup error (BuildError::Invalid) on a verified slot also leaves the
    // slot and its existing cached records intact.
    let err = cache
        .capture_with("00", key_b, |_| {
            Err(BuildError::Invalid("stdenv setup failed".into()))
        })
        .unwrap_err();
    assert!(matches!(err, BuildError::Invalid(_)));

    let hit_a = cache
        .lookup(key_a)
        .unwrap()
        .expect("Shell A should survive");
    assert_eq!(hit_a.fill, fill_a);
}

#[test]
fn same_thread_exclusive_operation_while_holding_capture_fails_instead_of_deadlocking() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key_a = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");
    let key_b = key(b"lock-b", "/nix/store/bbb-shell-b.drv", b"trust-b");

    let cap_a = cache
        .capture_with("00", key_a, |inputs| {
            fs::write(inputs.join("a"), b"a").unwrap();
            Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
        })
        .unwrap();

    // Holding cap_a on this thread must fail fast rather than self-deadlocking
    // on flock(2) when attempting a miss refill or empty_slot on the same slot.
    assert!(matches!(
        cache.capture_with("00", key_b, |_| Ok(CaptureAttempt::SlotMismatch)),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        cache.empty_slot("00"),
        Err(BuildError::Invalid(_))
    ));

    // Dropping cap_a releases the thread's lock, allowing empty_slot to succeed.
    drop(cap_a);
    cache.empty_slot("00").unwrap();
}

#[test]
fn invalid_slot_names_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    for bad in ["", ".", "..", "../escape", ".hidden", "@stage", "a/b"] {
        assert!(
            matches!(cache.slot_dir(bad), Err(BuildError::Invalid(_))),
            "{bad:?}"
        );
        assert!(
            matches!(cache.empty_slot(bad), Err(BuildError::Invalid(_))),
            "{bad:?}"
        );
        assert!(
            matches!(cache.fill_id(bad), Err(BuildError::Invalid(_))),
            "{bad:?}"
        );
    }
}

/// An upgrade that relocates differently fills the slots again.
#[test]
fn a_record_of_another_relocation_is_a_miss() {
    let temp = tempfile::tempdir().unwrap();
    let cache = make_cache(temp.path());
    let key = key(b"lock-a", "/nix/store/aaa-shell-a.drv", b"trust-a");
    let capture = |inputs: &Path| {
        if inputs.join("old").exists() {
            return Ok(CaptureAttempt::SlotMismatch);
        }
        fs::write(inputs.join("old"), "").unwrap();
        Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
    };
    drop(cache.capture_with("00", key, capture).unwrap());
    assert!(cache.lookup(key).unwrap().is_some());
    let mut records = Vec::new();
    let mut directories = vec![temp.path().to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if fs::read(&path).unwrap().starts_with(b"{\"format\"") {
                records.push(path);
            }
        }
    }
    let [record] = &records[..] else {
        panic!("{records:?}");
    };
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
    // As jdix 1.4 wrote it.
    saved.as_object_mut().unwrap().remove("transform_version");
    fs::write(record, saved.to_string()).unwrap();
    assert!(cache.lookup(key).unwrap().is_none());
    drop(cache.capture_with("00", key, capture).unwrap());
    assert!(cache.lookup(key).unwrap().is_some());
    // Until 1.8.1 a capture had no `NIX_LDFLAGS`, but stdenv's
    // `NIX_ENFORCE_PURITY`. The inputs in the slot are still good.
    let mut older: serde_json::Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
    older["format"] = serde_json::json!(1);
    fs::write(record, older.to_string()).unwrap();
    assert!(cache.lookup(key).unwrap().is_none());
    let again = |inputs: &Path| {
        assert!(inputs.join("old").exists());
        Ok(CaptureAttempt::Captured(fake_env(inputs, "shell-a")))
    };
    drop(cache.capture_with("00", key, again).unwrap());
    assert!(cache.lookup(key).unwrap().is_some());
}
