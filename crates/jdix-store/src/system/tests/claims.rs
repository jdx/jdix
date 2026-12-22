//! Claims on store names that a build writes in place.
use super::*;
use crate::gc::{Inventory, Registry};
use crate::store::{StoreLock, open_private};
use std::ffi::CStr;
use std::fs::File;
use std::sync::{Arc, Barrier};
use std::thread;

const OTHER: &str = "/nix/store/22222222222222222222222222222222-other";
const CONFIRMED: &str = "mise-pkg claim v1\n";

fn name() -> &'static str {
    &BUILT["/nix/store/".len()..]
}

fn claims(root: &Path) -> PathBuf {
    root.join("nix/.mise-pkg-state-store/claims-v1")
}

fn marker(root: &Path) -> PathBuf {
    claims(root).join(name())
}

fn import(store: &SystemStore) -> io::Result<PathBuf> {
    let archive = output_nar("#!/bin/sh\n");
    store.import_nar(
        BUILT,
        archive.len() as u64,
        &hash(&archive),
        &[],
        &archive[..],
    )
}

fn intact(store: &SystemStore) {
    assert_eq!(
        fs::read(store.path().join(name()).join("bin")).unwrap(),
        b"#!/bin/sh\n"
    );
}

/// A partial build output, with a directory the build sealed.
fn partial(path: &Path) {
    fs::create_dir_all(path.join("lib/sealed")).unwrap();
    fs::write(path.join("lib/sealed/half"), "half").unwrap();
    fs::set_permissions(path.join("lib/sealed"), fs::Permissions::from_mode(0o555)).unwrap();
}

/// Sweep stale claims, as every claim does first.
fn sweep(store: &SystemStore) {
    store.claim(OTHER).unwrap().release().unwrap();
}

#[test]
fn a_claim_and_an_import_of_the_same_name_never_both_succeed() {
    let mut claims_won = 0;
    for _ in 0..300 {
        let root = store_root();
        let store = Arc::new(SystemStore::open_in(root.path()).unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let claimer = {
            let (store, barrier) = (store.clone(), barrier.clone());
            thread::spawn(move || {
                barrier.wait();
                store.claim(BUILT)
            })
        };
        barrier.wait();
        let imported = import(&store);
        match (claimer.join().unwrap(), imported) {
            (Ok(claim), Err(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
                assert!(!claim.path().exists());
                claim.release().unwrap();
                claims_won += 1;
            }
            (Err(error), Ok(_)) => {
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
                intact(&store);
                assert!(!marker(root.path()).exists());
            }
            (claim, import) => panic!("{claim:?} {import:?}"),
        }
    }
    // Both orders ran; this only guards against a test that races nothing.
    eprintln!("the claim won {claims_won} of 300");
}

#[test]
fn a_claim_refuses_an_existing_object() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    import(&store).unwrap();
    let error = store.claim(BUILT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    intact(&store);
    assert!(!marker(root.path()).exists());
    import(&store).unwrap();
}

#[test]
fn an_unconfirmed_marker_never_costs_an_object() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    import(&store).unwrap();
    // A claim that crashed after creating its marker, before it found the
    // object and gave up.
    fs::create_dir_all(claims(root.path())).unwrap();
    fs::set_permissions(claims(root.path()), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(marker(root.path()), "").unwrap();
    // It is no claim: the object is still reused.
    import(&store).unwrap();
    sweep(&store);
    assert!(!marker(root.path()).exists());
    intact(&store);
}

#[test]
fn a_stale_confirmed_claim_is_finished_by_the_next_sweep() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    // A build that crashed while writing in place.
    sweep(&store);
    fs::write(marker(root.path()), CONFIRMED).unwrap();
    partial(&store.path().join(name()));
    // Until a sweep, the name stays claimed.
    let error = import(&store).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    sweep(&store);
    assert!(!marker(root.path()).exists());
    assert!(!store.path().join(name()).exists());
    import(&store).unwrap();
    intact(&store);
}

#[test]
fn a_live_claim_survives_sweeps_and_refuses_everyone_else() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    sweep(&store);
    assert!(marker(root.path()).exists());
    assert!(claim.path().join("lib/sealed/half").exists());
    let error = store.claim(BUILT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    let error = import(&store).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert!(claim.path().join("lib/sealed/half").exists());
    claim.release().unwrap();
    import(&store).unwrap();
}

/// One build of [BUILT], as [sweeps_never_take_a_live_claim_or_an_object]
/// runs it: `between` runs between each step that holds the store lock.
fn build(store: &SystemStore, marker: &Path, valid: bool, between: &mut dyn FnMut()) {
    match store.claim(BUILT) {
        Ok(claim) => {
            assert!(!valid);
            between();
            fs::create_dir(claim.path()).unwrap();
            between();
            assert_eq!(fs::read_to_string(marker).unwrap(), CONFIRMED);
            assert!(claim.path().exists());
            claim.release().unwrap();
        }
        Err(error) => {
            assert!(valid);
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        }
    }
    between();
}

#[test]
fn sweeps_never_take_a_live_claim_or_an_object() {
    for valid in [false, true] {
        let root = store_root();
        let store = Arc::new(SystemStore::open_in(root.path()).unwrap());
        if valid {
            import(&store).unwrap();
        }
        let marker = marker(root.path());
        // Taking, releasing and sweeping claims all hold the store lock, so
        // a sweep lands only between those steps. First a sweep at each
        // point in turn: before the claim, while it is held before and
        // after its output exists, and after it is released.
        sweep(&store);
        build(&store, &marker, valid, &mut || sweep(&store));
        // Then both run freely, so each also waits on the other's lock.
        let builder = {
            let (store, marker) = (store.clone(), marker.clone());
            thread::spawn(move || {
                for _ in 0..10 {
                    build(&store, &marker, valid, &mut || {});
                }
            })
        };
        for _ in 0..10 {
            sweep(&store);
        }
        builder.join().unwrap();
        if valid {
            intact(&store);
        } else {
            assert!(!store.path().join(name()).exists());
        }
        assert!(!marker.exists());
    }
}

#[test]
fn release_removes_only_what_is_at_the_claimed_path() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    claim.release().unwrap();
    assert!(!store.path().join(name()).exists());
    assert!(!marker(root.path()).exists());

    // A finished output moved out of the store first is left alone.
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let out = root.path().join("out");
    fs::rename(claim.path(), &out).unwrap();
    claim.release().unwrap();
    assert!(out.join("lib/sealed/half").exists());
    assert!(!marker(root.path()).exists());
}

#[test]
fn gc_never_plans_over_a_claimed_name() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let registry = Registry::initialize(&store.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let inventory = Inventory {
        complete: true,
        entries: &[],
        roots: &[],
    };
    let error = registry.plan(&inventory, 1, 0).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert!(error.to_string().contains("claimed"), "{error}");
    assert!(claim.path().join("lib/sealed/half").exists());
    claim.release().unwrap();
    assert!(registry.plan(&inventory, 1, 0).is_ok());
}

#[test]
fn a_claim_is_never_inherited_and_unlocks_on_drop() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    let flags = rustix::io::fcntl_getfd(claim.marker()).unwrap();
    assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    partial(&claim.path());
    // A spawn between fork and exec can hold a duplicate descriptor.
    let duplicate = claim.marker().try_clone().unwrap();
    // While an installation holds the store, dropping the claim cannot
    // release it. It still unlocks the marker, leaving a stale claim.
    let installing = StoreLock::shared(open_private(&store.path()).unwrap()).unwrap();
    drop(claim);
    drop(installing);
    assert!(marker(root.path()).exists());
    let error = import(&store).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    sweep(&store);
    assert!(!marker(root.path()).exists());
    assert!(!store.path().join(name()).exists());
    drop(duplicate);
    import(&store).unwrap();
}

#[test]
fn a_claim_takes_only_a_store_path() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    for path in ["built", "/nix/store/x", "/nix/store/../etc"] {
        assert!(store.claim(path).is_err(), "{path}");
    }
    assert!(!claims(root.path()).join("x").exists());
}

#[test]
fn gc_candidates_refuse_a_claimed_name_without_a_proof() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let registry = Registry::initialize(&store.path()).unwrap();
    let client =
        crate::Client::new("cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=")
            .unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let error = registry
        .with_candidates(&client, 1, 0, || Ok(vec![]), |_, _| Ok(()))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert!(claim.path().join("lib/sealed/half").exists());
}

#[test]
fn a_file_beside_a_private_store_is_no_claim() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    fs::write(temp.path().join(".mise-pkg-state-store"), "unrelated").unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let expected = (archive.len() as u64, hash(&archive));
    for _ in 0..2 {
        crate::store::import_verbatim(
            &store,
            || Ok(()),
            BUILT,
            (expected.0, &expected.1),
            &[],
            &archive[..],
        )
        .unwrap();
    }
}

#[test]
fn a_claim_covers_every_ascii_case_of_its_name() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let upper = "/nix/store/00000000000000000000000000000000-BUILT";
    let claim = store.claim(BUILT).unwrap();
    let error = store.claim(upper).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    let archive = output_nar("#!/bin/sh\n");
    let error = store
        .import_nar(
            upper,
            archive.len() as u64,
            &hash(&archive),
            &[],
            &archive[..],
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    claim.release().unwrap();
    store
        .import_nar(
            upper,
            archive.len() as u64,
            &hash(&archive),
            &[],
            &archive[..],
        )
        .unwrap();
}

#[test]
fn a_stale_claim_over_a_very_deep_tree_is_finished() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    sweep(&store);
    fs::write(marker(root.path()), CONFIRMED).unwrap();
    // A tree deeper than a sweep walks, made level by level, since its
    // path is longer than macOS allows.
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    fs::create_dir(store.path().join(name())).unwrap();
    let mut dir = File::open(store.path().join(name())).unwrap();
    for _ in 0..1030 {
        mkdirat(&dir, "a", Mode::RWXU).unwrap();
        let next = File::from(
            openat(&dir, "a", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap(),
        );
        // Sealed, as a build may leave it, so a subtree moved up cannot be
        // moved as it is.
        rustix::fs::fchmod(&dir, Mode::RUSR | Mode::XUSR).unwrap();
        dir = next;
    }
    sweep(&store);
    assert!(store.path().join(name()).symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    store.claim(BUILT).unwrap().release().unwrap();
}

#[test]
fn an_old_claim_never_touches_a_store_set_up_again() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    // Teardown removes the store and its state; setup makes them again.
    for dir in ["nix/store", "nix/.mise-pkg-state-store"] {
        fs::remove_dir_all(root.path().join(dir)).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join(dir))
            .unwrap();
    }
    let store = SystemStore::open_in(root.path()).unwrap();
    import(&store).unwrap();
    claim.release().unwrap();
    intact(&store);
}

#[test]
fn setup_creates_the_state_directory_the_store_uses() {
    assert_eq!(
        crate::store::state_directory(Path::new(STORE)).unwrap(),
        Path::new(STATE)
    );
}

#[test]
fn gc_refuses_a_claimed_name_even_when_the_inventory_names_it() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let registry = Registry::initialize(&store.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let object = crate::Object {
        store_path: BUILT.to_owned(),
        nar_hash: format!("sha256:{:052}", 1),
        nar_size: 1,
        references: vec![],
        url: format!("nar/{:052}.nar", 1),
        compression: crate::Compression::None,
        file_hash: format!("sha256:{:052}", 1),
        file_size: 1,
    };
    let entries = [crate::gc::Entry {
        object: &object,
        unreferenced_since: Some(0),
    }];
    let inventory = Inventory {
        complete: true,
        entries: &entries,
        roots: &[],
    };
    let error = registry.plan(&inventory, 1, 0).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert!(claim.path().join("lib/sealed/half").exists());
}

#[test]
fn gc_candidates_refuse_a_claimed_link() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let registry = Registry::initialize(&store.path()).unwrap();
    let client =
        crate::Client::new("cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=")
            .unwrap();
    let claim = store.claim(BUILT).unwrap();
    std::os::unix::fs::symlink("/nowhere", claim.path()).unwrap();
    let error = registry
        .with_candidates(&client, 1, 0, || Ok(vec![]), |_, _| Ok(()))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    claim.release().unwrap();
    assert!(claim_path_is_gone(&store));
}

fn claim_path_is_gone(store: &SystemStore) -> bool {
    store.path().join(name()).symlink_metadata().is_err()
}

#[test]
fn a_private_store_with_a_long_name_installs_without_claims() {
    let temp = tempfile::tempdir().unwrap();
    // The store's name fits, but its state directory's name does not.
    let store = temp.path().join("s".repeat(240));
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let expected = (archive.len() as u64, hash(&archive));
    for _ in 0..2 {
        crate::store::import_verbatim(
            &store,
            || Ok(()),
            BUILT,
            (expected.0, &expected.1),
            &[],
            &archive[..],
        )
        .unwrap();
    }
}

#[test]
fn a_stale_marker_this_user_cannot_write_blocks_only_its_name() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    sweep(&store);
    fs::write(marker(root.path()), CONFIRMED).unwrap();
    fs::set_permissions(marker(root.path()), fs::Permissions::from_mode(0o400)).unwrap();
    sweep(&store);
    let error = store.claim(BUILT).unwrap_err();
    assert!(error.to_string().contains("cannot be finished"), "{error}");
    let error = import(&store).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
}

#[test]
fn an_unreadable_marker_refuses_only_its_own_name() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    sweep(&store);
    let other = marker(root.path()).with_file_name("11111111111111111111111111111111-other");
    fs::write(&other, CONFIRMED).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).unwrap();
    import(&store).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let error = store
        .import_nar(
            "/nix/store/11111111111111111111111111111111-other",
            archive.len() as u64,
            &hash(&archive),
            &[],
            &archive[..],
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn a_claims_path_that_is_no_directory_holds_no_claims() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claims = marker(root.path()).parent().unwrap().to_owned();
    let _ = fs::remove_dir_all(&claims);
    fs::write(&claims, "not a directory").unwrap();
    import(&store).unwrap();
    intact(&store);
}

#[test]
fn a_release_never_touches_a_store_whose_claims_were_replaced() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    let claims = marker(root.path()).parent().unwrap().to_owned();
    fs::rename(&claims, claims.with_file_name("old-claims")).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&claims).unwrap();
    // Nothing refuses the name now, so it is installed.
    import(&store).unwrap();
    claim.release().unwrap();
    intact(&store);
}

#[test]
fn a_stale_claim_over_unreadable_directories_is_finished() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    sweep(&store);
    for top in [false, true] {
        fs::write(marker(root.path()), CONFIRMED).unwrap();
        let out = store.path().join(name());
        partial(&out);
        // A build can leave directories with no access at all.
        let sealed = if top { out.clone() } else { out.join("lib") };
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
        sweep(&store);
        assert!(out.symlink_metadata().is_err(), "top: {top}");
        assert!(!marker(root.path()).exists());
    }
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    fs::set_permissions(claim.path(), fs::Permissions::from_mode(0o000)).unwrap();
    claim.release().unwrap();
    import(&store).unwrap();
}

#[test]
fn an_abandoned_claim_lasts_while_a_duplicate_holds_its_lock() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let path = claim.path();
    // A builder's inherited duplicate.
    let builder = std::os::fd::AsFd::as_fd(&claim)
        .try_clone_to_owned()
        .unwrap();
    claim.abandon();
    assert!(marker(root.path()).exists());
    sweep(&store);
    assert!(path.join("lib/sealed/half").exists());
    assert_eq!(
        import(&store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    // Once the builder exits the claim is stale, and a sweep finishes it.
    drop(builder);
    sweep(&store);
    assert!(path.symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    import(&store).unwrap();
}

/// Run the calling test again in a child process with at most `limit`
/// open descriptors. True in that child.
fn with_descriptor_limit(limit: u64) -> bool {
    use rustix::process::{Resource, Rlimit, setrlimit};
    const CHILD: &str = "MISE_TEST_DESCRIPTOR_LIMIT";
    if std::env::var_os(CHILD).is_some() {
        let limit = Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        };
        setrlimit(Resource::Nofile, limit).unwrap();
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .args(["--exact", "--test-threads=1"])
        .arg(thread::current().name().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

/// A tree `levels` deep at `path`, made level by level.
fn deep(path: &Path, levels: usize) {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    fs::create_dir(path).unwrap();
    let mut dir = File::open(path).unwrap();
    for _ in 0..levels {
        mkdirat(&dir, "a", Mode::RWXU).unwrap();
        dir = File::from(
            openat(&dir, "a", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap(),
        );
    }
}

#[test]
fn a_deep_claimed_tree_is_finished_under_a_low_descriptor_limit() {
    if !with_descriptor_limit(64) {
        return;
    }
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    // Released by its holder.
    let claim = store.claim(BUILT).unwrap();
    deep(&claim.path(), 200);
    claim.release().unwrap();
    assert!(store.path().join(name()).symlink_metadata().is_err());
    // Left by a holder that crashed.
    fs::write(marker(root.path()), CONFIRMED).unwrap();
    deep(&store.path().join(name()), 200);
    sweep(&store);
    assert!(store.path().join(name()).symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    import(&store).unwrap();
}

#[test]
fn a_claimed_output_moves_out_and_finishes_its_claim() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let out = root.path().join("out");
    // An existing destination is never replaced, and the claim stays.
    fs::create_dir(&out).unwrap();
    let error = claim.move_out(&out).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(
        import(&store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    fs::remove_dir(&out).unwrap();
    claim.move_out(&out).unwrap();
    assert!(out.join("lib/sealed/half").exists());
    assert!(store.path().join(name()).symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    drop(claim);
    assert!(out.join("lib/sealed/half").exists());
    import(&store).unwrap();
}

#[test]
fn a_move_out_never_takes_what_was_published_after_the_claims_were_replaced() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    let claims = marker(root.path()).parent().unwrap().to_owned();
    fs::rename(&claims, claims.with_file_name("old-claims")).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&claims).unwrap();
    // Nothing refuses the name now, so it is installed.
    import(&store).unwrap();
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(!out.exists());
    claim.release().unwrap();
    intact(&store);
}

#[test]
fn a_sealed_output_moves_out_and_stays_sealed() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    fs::set_permissions(claim.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let out = root.path().join("out");
    claim.move_out(&out).unwrap();
    let mode = fs::symlink_metadata(&out).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
    assert!(out.join("lib/sealed/half").exists());
    assert!(!marker(root.path()).exists());
}

#[test]
fn a_move_out_never_lands_in_the_store() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    partial(&claim.path());
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(store.path(), &alias).unwrap();
    for to in [
        store.path().join(&OTHER["/nix/store/".len()..]),
        alias.join(&OTHER["/nix/store/".len()..]),
    ] {
        let error = claim.move_out(&to).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert!(!to.exists());
    }
    // The claim is kept, so the name stays refused until it is released.
    assert_eq!(
        import(&store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    claim.release().unwrap();
}

/// A tree with what a build may leave: sealed directories and files, a
/// directory and a file no one may read, a link and an executable.
fn sealed_output(path: &Path) {
    partial(path);
    fs::create_dir(path.join("closed")).unwrap();
    fs::write(path.join("closed/secret"), "secret").unwrap();
    fs::set_permissions(path.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(path.join("unreadable"), "unreadable").unwrap();
    fs::set_permissions(path.join("unreadable"), fs::Permissions::from_mode(0o000)).unwrap();
    // A hard link to it: copying one must not change the other's mode.
    fs::hard_link(path.join("unreadable"), path.join("alias")).unwrap();
    fs::write(path.join("run"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(path.join("run"), fs::Permissions::from_mode(0o555)).unwrap();
    std::os::unix::fs::symlink("lib/sealed/half", path.join("link")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// Check a copy of [sealed_output], opening it up to read it.
fn check_sealed_output(out: &Path) {
    assert_eq!(mode(out), 0o555);
    assert_eq!(mode(&out.join("lib/sealed")), 0o555);
    assert_eq!(
        fs::read_to_string(out.join("lib/sealed/half")).unwrap(),
        "half"
    );
    assert_eq!(mode(&out.join("run")), 0o555);
    assert_eq!(
        fs::read_link(out.join("link")).unwrap(),
        Path::new("lib/sealed/half")
    );
    assert_eq!(mode(&out.join("closed")), 0o000);
    assert_eq!(mode(&out.join("unreadable")), 0o000);
    assert_eq!(mode(&out.join("alias")), 0o000);
    fs::set_permissions(out.join("closed"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        fs::read_to_string(out.join("closed/secret")).unwrap(),
        "secret"
    );
    fs::set_permissions(out.join("unreadable"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        fs::read_to_string(out.join("unreadable")).unwrap(),
        "unreadable"
    );
    fs::set_permissions(out.join("alias"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read_to_string(out.join("alias")).unwrap(), "unreadable");
    // Opened up again, so the temporary directory can be removed.
    for dir in [out.join("lib/sealed"), out.to_owned()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_copy_out_to_a_name_like_its_temporary_one_succeeds() {
    // The same name, and names a case-insensitive file system takes for
    // it: never made as a temporary name, so never filled in place.
    let pid = std::process::id();
    for name in [
        format!(".mise-pkg-copy-{pid}-0"),
        format!(".MISE-PKG-COPY-{pid}-0"),
        format!(".mise-p\u{212A}g-copy-{pid}-0"),
        format!(".mi\u{017F}e-pkg-copy-{pid}-0"),
    ] {
        let root = store_root();
        let store = SystemStore::open_in(root.path()).unwrap();
        let mut claim = store.claim(BUILT).unwrap();
        sealed_output(&claim.path());
        crate::store::FORCE_COPY.set(true);
        crate::store::AFTER_MKDIR.set(|_, name| {
            TEMPORARY.with(|names| names.borrow_mut().push(name.to_bytes().to_vec()));
        });
        let out = root.path().join(&name);
        let moved = claim.move_out(&out);
        crate::store::FORCE_COPY.set(false);
        crate::store::AFTER_MKDIR.set(|_, _| {});
        moved.unwrap();
        check_sealed_output(&out);
        let used = TEMPORARY.with(|names| names.take());
        assert_eq!(
            used,
            [format!(".mise-pkg-copy-{pid}-1").into_bytes()],
            "{name}"
        );
    }
}

thread_local! {
    /// The temporary names a copy made, in order.
    static TEMPORARY: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[test]
fn a_copy_out_that_cannot_open_its_own_directory_leaves_nothing() {
    // Root opens any directory, so as root only the injected failure runs.
    let real = !rustix::process::geteuid().is_root();
    for injected in [false, true] {
        if !injected && !real {
            eprintln!("as root a 0300 directory opens anyway: checking the injected failure only");
            continue;
        }
        let root = store_root();
        let store = SystemStore::open_in(root.path()).unwrap();
        let mut claim = store.claim(BUILT).unwrap();
        let path = claim.path();
        sealed_output(&path);
        crate::store::FORCE_COPY.set(true);
        if injected {
            crate::store::FAIL_TOP_OPEN.set(true);
        } else {
            // As a umask clearing owner read would leave it.
            crate::store::AFTER_MKDIR.set(|parent, name| {
                rustix::fs::chmodat(
                    parent,
                    name,
                    rustix::fs::Mode::from_raw_mode(0o300),
                    rustix::fs::AtFlags::empty(),
                )
                .unwrap();
            });
        }
        let out = root.path().join("out");
        let error = claim.move_out(&out).unwrap_err();
        crate::store::AFTER_MKDIR.set(|_, _| {});
        crate::store::FAIL_TOP_OPEN.set(false);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        let left: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".mise-pkg-copy-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // The output stays as the build left it, and moves once it can.
        assert_eq!(mode(&path), 0o555);
        claim.move_out(&out).unwrap();
        crate::store::FORCE_COPY.set(false);
        check_sealed_output(&out);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_copy_out_never_fills_a_directory_others_can_change() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    let path = claim.path();
    sealed_output(&path);
    // Every new entry in the destination's directory would let another
    // user add to it, whatever its mode.
    let parent = root.path().join("shared");
    fs::create_dir(&parent).unwrap();
    let flags = exacl::Flag::FILE_INHERIT | exacl::Flag::DIRECTORY_INHERIT;
    let entry = exacl::AclEntry::allow_user("nobody", exacl::Perm::WRITE, flags);
    exacl::setfacl(&[&parent], std::slice::from_ref(&entry), None).unwrap();
    crate::store::FORCE_COPY.set(true);
    let out = parent.join("out");
    let error = claim.move_out(&out).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(error.to_string().contains("access control list"), "{error}");
    // Nothing is left in the destination's directory, and the output stays
    // as the build left it.
    assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
    assert_eq!(mode(&path), 0o555);
    assert_eq!(mode(&path.join("unreadable")), 0o000);
    // Without the list, it moves.
    exacl::setfacl(&[&parent], &[], None).unwrap();
    crate::store::FORCE_COPY.set(true);
    let moved = claim.move_out(&out);
    crate::store::FORCE_COPY.set(false);
    moved.unwrap();
    check_sealed_output(&out);
}

#[test]
fn a_published_copy_is_never_moved_again() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    sealed_output(&claim.path());
    crate::store::FORCE_COPY.set(true);
    crate::store::FAIL_AFTER_PUBLISH.set(true);
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    crate::store::FAIL_AFTER_PUBLISH.set(false);
    assert!(error.to_string().contains("injected"), "{error}");
    check_sealed_output(&out);
    // The store's copy keeps the modes the copy opened up, so a second
    // destination never gets it.
    let error = claim.move_out(&root.path().join("again")).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(error.to_string().contains("copied out already"), "{error}");
    assert!(root.path().join("again").symlink_metadata().is_err());
    // Releasing still works.
    claim.release().unwrap();
}

#[test]
fn a_copy_that_a_failed_rename_left_in_place_counts_as_published() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    sealed_output(&claim.path());
    crate::store::FORCE_COPY.set(true);
    // The copy is at its destination already, so the rename fails with it
    // there.
    crate::store::BEFORE_RENAME.set(|parent, name| {
        // macOS 15 renames a directory only while it is writable.
        let mode = rustix::fs::Mode::from_raw_mode;
        let flags = rustix::fs::AtFlags::empty();
        rustix::fs::chmodat(parent, name, mode(0o755), flags).unwrap();
        rustix::fs::renameat(parent, name, parent, "out").unwrap();
        rustix::fs::chmodat(parent, "out", mode(0o555), flags).unwrap();
    });
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    crate::store::BEFORE_RENAME.set(|_, _| {});
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert!(error.to_string().contains("the output is at"), "{error}");
    check_sealed_output(&out);
    // A second destination never gets another copy.
    let again = root.path().join("again");
    let error = claim.move_out(&again).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    assert!(error.to_string().contains("copied out already"), "{error}");
    assert!(again.symlink_metadata().is_err());
    claim.release().unwrap();
}

/// Before the rename, swap the copy for a substitute, as a writer in the
/// destination's directory could.
fn substitute(parent: &File, name: &CStr) {
    // macOS 15 renames a directory only while it is writable.
    let open = rustix::fs::Mode::from_raw_mode(0o755);
    rustix::fs::chmodat(parent, name, open, rustix::fs::AtFlags::empty()).unwrap();
    rustix::fs::renameat(parent, name, parent, "moved-away").unwrap();
    rustix::fs::mkdirat(parent, name, rustix::fs::Mode::RWXU).unwrap();
}

#[test]
fn a_copy_out_never_fills_a_directory_that_replaced_its_own() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    let path = claim.path();
    sealed_output(&path);
    crate::store::FORCE_COPY.set(true);
    // Between making the copy's top directory and opening it, another
    // writer swaps in one of their own, open to others.
    crate::store::AFTER_MKDIR.set(|parent, name| {
        rustix::fs::renameat(parent, name, parent, "moved-away").unwrap();
        rustix::fs::mkdirat(parent, name, rustix::fs::Mode::from_raw_mode(0o755)).unwrap();
    });
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    crate::store::AFTER_MKDIR.set(|_, _| {});
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(error.to_string().contains("replaced the copy"), "{error}");
    // Nothing is published, theirs is left alone, and the output stays
    // as the build left it.
    assert!(out.symlink_metadata().is_err());
    let theirs = root
        .path()
        .join(format!(".mise-pkg-copy-{}-0", std::process::id()));
    assert_eq!(mode(&theirs), 0o755);
    assert_eq!(mode(&path), 0o555);
    assert_eq!(mode(&path.join("unreadable")), 0o000);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    claim.release().unwrap();
}

#[test]
fn a_copy_out_never_publishes_a_substitute_for_its_copy() {
    for fail_reseal in [false, true] {
        let root = store_root();
        let store = SystemStore::open_in(root.path()).unwrap();
        let mut claim = store.claim(BUILT).unwrap();
        let path = claim.path();
        sealed_output(&path);
        crate::store::FORCE_COPY.set(true);
        crate::store::BEFORE_RENAME.set(substitute);
        crate::store::FAIL_RESEAL.set(fail_reseal);
        let out = root.path().join("out");
        let error = claim.move_out(&out).unwrap_err();
        crate::store::BEFORE_RENAME.set(|_, _| {});
        crate::store::FAIL_RESEAL.set(false);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(error.to_string().contains("replaced the copy"), "{error}");
        // The substitute went back out of the destination.
        assert!(out.symlink_metadata().is_err());
        // The output stays in the store, claimed.
        assert!(path.join("lib/sealed/half").exists());
        assert_eq!(
            import(&store).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let retry = claim.move_out(&root.path().join("again"));
        crate::store::FORCE_COPY.set(false);
        if fail_reseal {
            // Its modes may not be the build's, so it never moves.
            let error = retry.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
            assert!(error.to_string().contains("could not seal"), "{error}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            claim.release().unwrap();
        } else {
            // Sealed again as the build left it, so a retry copies that.
            retry.unwrap();
            check_sealed_output(&root.path().join("again"));
        }
        let moved_away = root.path().join("moved-away");
        for dir in [
            moved_away.join("lib/sealed"),
            moved_away.join("closed"),
            moved_away.clone(),
        ] {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

#[test]
fn a_failed_copy_out_of_a_single_entry_never_removes_what_it_did_not_make() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    // An output no copy takes, failing before anything is made.
    let status = std::process::Command::new("mkfifo")
        .arg(claim.path())
        .status()
        .unwrap();
    assert!(status.success());
    crate::store::FORCE_COPY.set(true);
    crate::store::BEFORE_COPY.set(|parent, name| {
        rustix::fs::mkdirat(parent, name, rustix::fs::Mode::RWXU).unwrap();
    });
    let error = claim.move_out(&root.path().join("out")).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    crate::store::BEFORE_COPY.set(|_, _| {});
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    // Another writer's entry at the temporary name stays.
    let theirs = root
        .path()
        .join(format!(".mise-pkg-copy-{}-0", std::process::id()));
    assert!(theirs.is_dir());
    claim.release().unwrap();
}

#[test]
fn a_copy_out_never_removes_a_temporary_name_another_writer_took() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    sealed_output(&claim.path());
    crate::store::FORCE_COPY.set(true);
    // Another writer takes the first temporary name after the copy found
    // it free, and puts something in it.
    crate::store::BEFORE_COPY.set(|parent, name| {
        if name.to_bytes().ends_with(b"-0") {
            rustix::fs::mkdirat(parent, name, rustix::fs::Mode::RWXU).unwrap();
            let dir = rustix::fs::openat(
                parent,
                name,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            let theirs = rustix::fs::openat(
                &dir,
                "theirs",
                rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::CREATE,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            )
            .unwrap();
            rustix::io::write(&theirs, b"theirs").unwrap();
        }
    });
    let out = root.path().join("out");
    let moved = claim.move_out(&out);
    crate::store::FORCE_COPY.set(false);
    crate::store::BEFORE_COPY.set(|_, _| {});
    moved.unwrap();
    let theirs = root
        .path()
        .join(format!(".mise-pkg-copy-{}-0/theirs", std::process::id()));
    assert_eq!(fs::read_to_string(theirs).unwrap(), "theirs");
    check_sealed_output(&out);
}

#[test]
fn a_sealed_output_is_copied_out_across_file_systems_and_its_claim_finished() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    sealed_output(&claim.path());
    crate::store::FORCE_COPY.set(true);
    let out = root.path().join("out");
    // An existing destination is never replaced, and the claim stays.
    fs::create_dir(&out).unwrap();
    let error = claim.move_out(&out).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(
        import(&store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    fs::remove_dir(&out).unwrap();
    claim.move_out(&out).unwrap();
    crate::store::FORCE_COPY.set(false);
    assert!(store.path().join(name()).symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    // Nothing is left beside the destination.
    let beside: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".mise-pkg-copy-"))
        .collect();
    assert!(beside.is_empty(), "{beside:?}");
    check_sealed_output(&out);
    drop(claim);
    import(&store).unwrap();
}

#[test]
fn a_copy_out_never_takes_what_was_published_after_the_claims_were_replaced() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    let claims = marker(root.path()).parent().unwrap().to_owned();
    fs::rename(&claims, claims.with_file_name("old-claims")).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&claims).unwrap();
    import(&store).unwrap();
    crate::store::FORCE_COPY.set(true);
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    crate::store::FORCE_COPY.set(false);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(!out.exists());
    claim.release().unwrap();
    intact(&store);
}

#[test]
fn a_deep_output_is_copied_out_under_a_low_descriptor_limit() {
    if !with_descriptor_limit(64) {
        return;
    }
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    deep(&claim.path(), 300);
    crate::store::FORCE_COPY.set(true);
    let out = root.path().join("out");
    claim.move_out(&out).unwrap();
    crate::store::FORCE_COPY.set(false);
    assert!(store.path().join(name()).symlink_metadata().is_err());
    let mut dir = File::open(&out).unwrap();
    for _ in 0..300 {
        use rustix::fs::{Mode, OFlags, openat};
        dir = File::from(
            openat(&dir, "a", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap(),
        );
    }
}

#[test]
fn a_claimed_output_moves_to_another_file_system() {
    use std::os::unix::fs::MetadataExt;
    let root = store_root();
    let device = fs::metadata(root.path()).unwrap().dev();
    let Some(elsewhere) = ["/dev/shm", "/tmp", "/var/tmp"]
        .into_iter()
        .map(PathBuf::from)
        .chain(std::env::var_os("HOME").map(PathBuf::from))
        .find(|path| fs::metadata(path).is_ok_and(|meta| meta.is_dir() && meta.dev() != device))
    else {
        eprintln!("no other file system to move to");
        return;
    };
    let target = tempfile::tempdir_in(elsewhere).unwrap();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    sealed_output(&claim.path());
    let out = target.path().join("out");
    claim.move_out(&out).unwrap();
    assert!(store.path().join(name()).symlink_metadata().is_err());
    assert!(!marker(root.path()).exists());
    check_sealed_output(&out);
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(out.join("lib/sealed"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_failed_copy_out_leaves_the_output_as_the_build_left_it() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let mut claim = store.claim(BUILT).unwrap();
    let path = claim.path();
    sealed_output(&path);
    // Something no copy takes, deep in a directory no one may read, so the
    // copy fails after opening up the rest.
    let closed = path.join("closed");
    let open_closed =
        |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    open_closed(0o700);
    let status = std::process::Command::new("mkfifo")
        .arg(closed.join("fifo"))
        .status()
        .unwrap();
    assert!(status.success());
    open_closed(0o000);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
    crate::store::FORCE_COPY.set(true);
    let out = root.path().join("out");
    let error = claim.move_out(&out).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(!out.exists());
    // Every mode is as the build left it.
    assert_eq!(mode(&path), 0o555);
    assert_eq!(mode(&path.join("lib/sealed")), 0o555);
    assert_eq!(mode(&closed), 0o000);
    assert_eq!(mode(&path.join("unreadable")), 0o000);
    // Without it, a retry copies those modes.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    open_closed(0o700);
    fs::remove_file(closed.join("fifo")).unwrap();
    open_closed(0o000);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
    claim.move_out(&out).unwrap();
    crate::store::FORCE_COPY.set(false);
    check_sealed_output(&out);
}
