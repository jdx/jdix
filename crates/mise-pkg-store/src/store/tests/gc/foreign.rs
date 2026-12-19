//! An installed object another user owns, as after a restore by another
//! account. GC keeps and reports it without failing, and installs refuse
//! it with the fix. Root makes another user's tree with chown. Other
//! users bind-mount a root-owned file over an installed file object in a
//! private mount namespace, which needs bwrap and user namespaces.
use super::*;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

const STORE: &str = "MISE_PKG_TEST_FOREIGN_STORE";

// Runs where the installed object is replaced by a root-owned file.
#[test]
#[ignore = "run by an_object_another_user_owns_is_kept_reported_and_refused"]
fn foreign_child() -> io::Result<()> {
    check(&PathBuf::from(std::env::var_os(STORE).unwrap()))
}

// Checks a store whose installed object another user owns.
fn check(store: &Path) -> io::Result<()> {
    let registry = Registry::open(store)?;
    let cache = fixture();
    let object = identity(&cache);
    // The pass succeeds, removes nothing and names the object.
    let result = registry.reclaim(&cache.client, 1000, 0, 10, || Ok(vec![]))?;
    assert_eq!(result.objects, 0);
    assert_eq!(result.foreign, [ROOT]);
    registry.with_candidates(
        &cache.client,
        1000,
        0,
        || Ok(vec![]),
        |plan, _| {
            assert!(
                plan.objects[0]
                    .reasons
                    .contains(&reason(&object, RootKind::Foreign))
            );
            Ok(())
        },
    )?;
    // Installs, pins and repair refuse it, naming the fix.
    let error = registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("owned by another user"), "{error}");
    assert!(error.contains("chown -R"), "{error}");
    assert!(registry.pin(&object).is_err());
    let error = registry.repair(&object).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    Ok(())
}

#[test]
fn an_object_another_user_owns_is_kept_reported_and_refused() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = fixture();
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );
    let object = store.join(NAME);
    if rustix::process::geteuid().is_root() {
        // Give the object to nobody, as a restore by that account would.
        std::os::unix::fs::lchown(&object, Some(65534), None)?;
        let checked = check(&store);
        std::os::unix::fs::lchown(&object, Some(0), None)?;
        checked?;
        return given_back(&registry, &cache);
    }
    let foreign = Path::new("/etc/passwd");
    if foreign.metadata()?.uid() == rustix::process::geteuid().as_raw() {
        eprintln!("skipped: no file owned by another user");
        return Ok(());
    }
    let bwrap = |args: &[&OsStr]| {
        Command::new("bwrap")
            .args(["--dev-bind", "/", "/"])
            .args(args)
            .env(STORE, &store)
            .status()
    };
    if !bwrap(&["--".as_ref(), "true".as_ref()]).is_ok_and(|s| s.success()) {
        eprintln!("skipped: bwrap cannot create a mount namespace here");
        return Ok(());
    }
    let test = module_path!().split_once("::").unwrap().1;
    let exe = std::env::current_exe()?;
    let status = bwrap(&[
        "--ro-bind".as_ref(),
        foreign.as_os_str(),
        object.as_os_str(),
        "--".as_ref(),
        exe.as_os_str(),
        "--exact".as_ref(),
        format!("{test}::foreign_child").as_ref(),
        "--ignored".as_ref(),
        "--quiet".as_ref(),
    ])?;
    assert!(status.success());
    given_back(&registry, &cache)
}

// Given back to this user, the object is an ordinary candidate again.
fn given_back(registry: &Registry, cache: &Cache) -> io::Result<()> {
    let result = registry.reclaim(&cache.client, 2000, 0, 10, || Ok(vec![]))?;
    assert_eq!((result.objects, result.foreign.len()), (1, 0));
    Ok(())
}
