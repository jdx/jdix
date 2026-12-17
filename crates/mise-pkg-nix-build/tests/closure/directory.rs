use super::{BUSYBOX, BuildCache, Dirs, FakeCache, OUT, base, no_upstream, populate};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn directory_snapshot_keeps_logical_paths_and_rechecks_verbatim_bytes() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"#!/not/executed\n", &[BUSYBOX, OUT]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert!(plan.builds().is_empty() && plan.fetches().is_empty());
    let capture = || plan.execute_directory_trusted(&mut BuildCache::default(), no_upstream);
    let snapshot = capture().unwrap();
    assert_eq!(plan.store_path(), OUT);
    let expected = format!("#!{BUSYBOX}/bin/sh\necho cached\n");
    assert_eq!(
        snapshot.index().unwrap().file("bin/hello").unwrap(),
        expected.as_bytes()
    );
    let file = dirs.store.join(base(OUT)).join("bin/hello");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file, b"changed").unwrap();
    assert!(capture().is_err());
    assert_eq!(
        snapshot.index().unwrap().file("bin/hello").unwrap(),
        expected.as_bytes()
    );
}
