use super::*;
use std::collections::BTreeMap;

#[test]
fn signed_replay_checks_the_union_and_holds_collection() {
    const DEP: &str = "/nix/store/11111111111111111111111111111111-dependency";
    let root = tree("bin", &format!("{DEP}/bin"));
    let dep = tree("bin", "bin");
    let a = Cache::signed(ROOT, DEP, &root, &root);
    let b = Cache::signed(DEP, "", &dep, &dep);
    let dir = crate::temp::tempdir().unwrap();
    let store = dir.path().canonicalize().unwrap().join("store");
    let mut infos = BTreeMap::new();
    let installed = a
        .client
        .install(ROOT, &store, |key| {
            let cache = if key.starts_with('0') || a.info.contains(&format!("URL: {key}\n")) {
                &a
            } else {
                &b
            };
            if key.ends_with(".narinfo") {
                infos.insert(key.to_string(), cache.info.clone());
            }
            Ok(cache.fetch(key))
        })
        .unwrap();
    let replay = |roots: &[&str]| a.client.replay_group(roots, &store, infos.clone());
    let group = replay(&[ROOT]).unwrap();
    assert_eq!(group.roots(), &installed[..1]);
    assert_eq!(group.objects(), installed);
    let collection = File::open(&store).unwrap();
    assert!(collection.try_lock().is_err());
    drop(group);
    collection.try_lock().unwrap();
    drop(collection);
    assert_eq!(replay(&[DEP, ROOT]).unwrap().roots()[0], installed[1]);
    assert!(replay(&[DEP]).is_err());
    assert!(replay(&[ROOT, ROOT]).is_err());
    assert!(
        Client::default()
            .replay_group(&[ROOT], &store, infos.clone())
            .is_err()
    );
    let mut incomplete = infos.clone();
    incomplete.pop_last();
    assert!(a.client.replay_group(&[ROOT], &store, incomplete).is_err());
    let file = installed[1].path.join("bin");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&file, b"fake").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&file).unwrap();
    assert!(replay(&[ROOT]).is_err());
    fs::set_permissions(&installed[1].path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(&file).unwrap();
    assert!(replay(&[ROOT]).is_err());
    assert!(!file.exists());
}
