use super::*;
use crate::gc::{AutoGcPolicy, Root, RootKind, auto_collect_garbage, auto_collect_garbage_with};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

fn make_store_object(store: &Path, name: &str, payload: &[u8]) -> PathBuf {
    let dir = store.join(name);
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(dir.join("bin/tool"), payload).unwrap();
    fs::set_permissions(dir.join("bin/tool"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(dir.join("bin"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    dir
}

#[test]
fn registry_auto_reclaim_throttles_and_respects_grace_and_roots() -> io::Result<()> {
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
    let dependency = guard.objects()[1].object.clone();
    drop(guard);

    let now = 1_700_000_000u64;
    let disabled = AutoGcPolicy {
        enabled: false,
        ..AutoGcPolicy::default()
    };
    let report =
        registry.auto_reclaim_with(&dependent.client, &disabled, now, || None, || Ok(vec![]))?;
    assert!(report.skipped_throttled);
    assert_eq!(report.deleted, 0);

    let policy = AutoGcPolicy {
        enabled: true,
        interval_secs: 3600,
        grace_secs: 7200,
        min_free: 0,
        max_free: 0,
        max_deletions: 64,
    };

    // Pass 1 starts the grace timer for unreferenced objects and records store-gc.last.
    let first =
        registry.auto_reclaim_with(&dependent.client, &policy, now, || None, || Ok(vec![]))?;
    assert!(!first.skipped_throttled);
    assert!(!first.skipped_busy);
    assert_eq!(first.deleted, 0);
    assert_eq!(registry.objects(&dependent.client)?.len(), 2);

    // Within interval_secs, auto_reclaim is throttled without touching the store.
    let throttled = registry.auto_reclaim_with(
        &dependent.client,
        &policy,
        now + 100,
        || None,
        || {
            panic!("throttled pass must not invoke external_roots");
        },
    )?;
    assert!(throttled.skipped_throttled);
    assert_eq!(throttled.deleted, 0);

    // After grace_secs + interval_secs, an external root protects `dependency`,
    // while `DEP` (unreferenced) is reclaimed.
    let ext_root = Root {
        kind: RootKind::Receipt,
        store_path: ROOT,
        nar_hash: &dependency.nar_hash,
    };
    let reclaimed = registry.auto_reclaim_with(
        &dependent.client,
        &policy,
        now + 8000,
        || None,
        || Ok(vec![ext_root]),
    )?;
    assert!(!reclaimed.skipped_throttled);
    assert!(!reclaimed.skipped_busy);
    assert!(!reclaimed.triggered_by_low_space);
    assert_eq!(reclaimed.deleted, 1);
    assert!(reclaimed.freed_bytes > 0);
    assert_eq!(
        registry.objects(&library.client)?,
        std::slice::from_ref(&dependency)
    );
    Ok(())
}

#[test]
fn registry_auto_reclaim_skips_when_store_lock_is_held() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    let cache = fixture();
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );

    let policy = AutoGcPolicy {
        enabled: true,
        interval_secs: 3600,
        grace_secs: 0,
        min_free: 0,
        max_free: 0,
        max_deletions: 64,
    };
    let now = 1_700_000_000u64;

    // Hold a shared lock on the store (as an installer does).
    let lock = crate::store::StoreLock::shared(File::open(&store)?)?;
    let busy = registry.auto_reclaim_with(&cache.client, &policy, now, || None, || Ok(vec![]))?;
    assert!(busy.skipped_busy);
    assert!(!busy.skipped_throttled);
    assert_eq!(busy.deleted, 0);
    drop(lock);

    // Because the busy pass did not update store-gc.last, a subsequent pass
    // immediately after releasing the lock runs right away.
    let after =
        registry.auto_reclaim_with(&cache.client, &policy, now + 1, || None, || Ok(vec![]))?;
    assert!(!after.skipped_busy);
    assert!(!after.skipped_throttled);
    assert_eq!(after.deleted, 1);
    Ok(())
}

#[test]
fn registry_auto_reclaim_min_free_overrides_interval_and_grace() -> io::Result<()> {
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
    drop(guard);

    let now = 1_700_000_000u64;
    let policy = AutoGcPolicy {
        enabled: true,
        interval_secs: 86_400,
        grace_secs: 7 * 86_400,
        min_free: 10_000,
        max_free: 20_000,
        max_deletions: 1,
    };

    // Routine pass starts grace and stamps store-gc.last.
    let first = registry.auto_reclaim_with(
        &dependent.client,
        &policy,
        now,
        || Some(50_000),
        || Ok(vec![]),
    )?;
    assert_eq!(first.deleted, 0);

    // 10 seconds later (well inside both interval_secs and grace_secs), free
    // space drops below min_free. First batch deletes 1 object, after which
    // simulated free space reaches max_free so the loop stops with 1 object left.
    let mut avail_samples = [Some(5_000), Some(25_000)].into_iter();
    let low = registry.auto_reclaim_with(
        &dependent.client,
        &policy,
        now + 10,
        || avail_samples.next().flatten(),
        || Ok(vec![]),
    )?;
    assert!(low.triggered_by_low_space);
    assert!(!low.skipped_throttled);
    assert!(!low.skipped_busy);
    assert_eq!(low.deleted, 1);
    assert_eq!(registry.objects(&library.client)?.len(), 1);
    Ok(())
}

#[test]
fn plain_store_auto_collect_garbage_throttles_skips_busy_and_preserves_roots() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    fs::create_dir(&store)?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;

    let kept_name = "00000000000000000000000000000000-kept";
    let stale_name = "11111111111111111111111111111111-stale";
    let extra_name = "22222222222222222222222222222222-extra";
    let kept = make_store_object(&store, kept_name, b"keep-me");
    let stale = make_store_object(&store, stale_name, b"delete-me-1234");
    let extra = make_store_object(&store, extra_name, b"extra-payload");
    fs::set_permissions(&stale, fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::symlink(kept.join("bin"), stale.join("link"))?;
    fs::set_permissions(&stale, fs::Permissions::from_mode(0o555))?;

    let mut roots = BTreeSet::new();
    roots.insert(format!("/nix/store/{kept_name}"));

    let now = 1_700_000_000u64;
    let policy = AutoGcPolicy {
        enabled: true,
        interval_secs: 3600,
        grace_secs: 7200,
        min_free: 10_000,
        max_free: 20_000,
        max_deletions: 64,
    };

    // Contended lock skips immediately without deleting or stamping.
    let lock = crate::store::StoreLock::shared(File::open(&store)?)?;
    let busy = auto_collect_garbage_with(
        &store,
        &policy,
        now,
        || Some(50_000),
        || {
            panic!("busy pass must not invoke live_roots");
        },
    )?;
    assert!(busy.skipped_busy);
    assert_eq!(busy.deleted, 0);
    drop(lock);

    // First uncontended pass starts grace for unreferenced objects.
    let first =
        auto_collect_garbage_with(&store, &policy, now, || Some(50_000), || Ok(roots.clone()))?;
    assert!(!first.skipped_busy);
    assert!(!first.skipped_throttled);
    assert_eq!(first.deleted, 0);
    assert!(kept.exists() && stale.exists() && extra.exists());

    // Within interval_secs (and plenty of space), throttled.
    let throttled = auto_collect_garbage_with(
        &store,
        &policy,
        now + 60,
        || Some(50_000),
        || {
            panic!("throttled pass must not invoke live_roots");
        },
    )?;
    assert!(throttled.skipped_throttled);

    // Low-space pressure overrides both interval_secs and grace_secs,
    // deleting unreferenced objects while preserving `kept`.
    let mut samples = [Some(5_000), Some(5_000), Some(25_000)].into_iter();
    let low = auto_collect_garbage_with(
        &store,
        &policy,
        now + 120,
        || samples.next().flatten(),
        || Ok(roots.clone()),
    )?;
    assert!(low.triggered_by_low_space);
    assert_eq!(low.deleted, 1);
    assert!(low.freed_bytes > 0);
    assert!(kept.exists());
    assert!(!stale.exists());
    assert!(extra.exists());
    let mode = fs::metadata(kept.join("bin"))?.permissions().mode();
    assert_eq!(mode & 0o7777, 0o555);
    assert_eq!(fs::read(kept.join("bin/tool"))?, b"keep-me");

    // After grace_secs + interval_secs, the remaining unreferenced object is collected.
    let routine = auto_collect_garbage_with(
        &store,
        &policy,
        now + 8000,
        || Some(50_000),
        || Ok(roots.clone()),
    )?;
    assert!(!routine.triggered_by_low_space);
    assert_eq!(routine.deleted, 1);
    assert!(kept.exists());
    assert!(!extra.exists());

    // A registry-managed store is refused by auto_collect_garbage.
    let reg_store = tmp.path().join("reg-store");
    let _registry = Registry::initialize(&reg_store)?;
    let err = auto_collect_garbage(&reg_store, &policy, || Ok(BTreeSet::new())).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}

#[test]
fn plain_store_low_space_batches_by_max_deletions() -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    fs::create_dir(&store)?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;

    let a = make_store_object(&store, "00000000000000000000000000000000-a", b"aaa");
    let b = make_store_object(&store, "11111111111111111111111111111111-b", b"bbb");

    let policy = AutoGcPolicy {
        enabled: true,
        interval_secs: 86_400,
        grace_secs: 7 * 86_400,
        min_free: 10_000,
        max_free: 20_000,
        max_deletions: 1,
    };

    // Initial pre-lock and under-lock samples are below min_free (10_000);
    // after batch 1 frees an object, space rises to 15_000 (>= min_free,
    // < max_free = 20_000), so batch 2 must stay in low-space mode and delete
    // the second object too.
    let mut samples = [Some(5_000), Some(5_000), Some(15_000), Some(25_000)].into_iter();
    let mut calls = 0usize;
    let report = auto_collect_garbage_with(
        &store,
        &policy,
        1_700_000_000,
        || samples.next().flatten(),
        || {
            calls += 1;
            Ok(BTreeSet::new())
        },
    )?;
    assert!(report.triggered_by_low_space);
    assert_eq!(report.deleted, 2);
    // With max_deletions = 1 and 2 objects, low-space collection runs in 2
    // bounded lock acquisitions (re-evaluating live_roots per batch).
    assert_eq!(calls, 2);
    assert!(!a.exists() && !b.exists());
    Ok(())
}
