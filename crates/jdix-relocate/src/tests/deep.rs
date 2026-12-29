//! Build trees can nest far deeper than a process may hold descriptors open:
//! macOS starts shells with a soft limit of 256. Walks hold a bounded number
//! of descriptors whatever the depth.
use super::{fs, input, private, relocate};
use crate::StoreObject;
use crate::{remove_tree, restore_store};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Run the calling test again alone in a child process that may hold at most
/// `limit` descriptors, a limit no concurrent test should share. Returns
/// whether this is that child, which runs the test's body.
pub(super) fn with_descriptor_limit(limit: u64) -> bool {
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
        .arg(std::thread::current().name().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

/// `depth` nested directories below `top`, each with a file and an empty
/// sibling directory, sealed read-only from the bottom up when `seal`.
fn nest(top: &Path, depth: usize, seal: bool) -> Vec<PathBuf> {
    let mut dirs = vec![top.to_owned()];
    for _ in 0..depth {
        dirs.push(dirs.last().unwrap().join("d"));
    }
    fs::create_dir_all(dirs.last().unwrap()).unwrap();
    for dir in &dirs {
        fs::write(dir.join("f"), "x").unwrap();
        fs::create_dir(dir.join("e")).unwrap();
    }
    if seal {
        for dir in dirs.iter().rev() {
            fs::set_permissions(dir.join("e"), fs::Permissions::from_mode(0o555)).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
    }
    dirs
}

#[test]
fn removes_deep_read_only_trees_with_few_descriptors() {
    if !with_descriptor_limit(64) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().join("tree");
    nest(&top, 300, true);
    remove_tree(&top).unwrap();
    assert!(!top.exists());
}

#[test]
fn restores_deep_trees_with_few_descriptors() {
    if !with_descriptor_limit(64) {
        return;
    }
    // A directory exactly as long as `/nix/store`, like the builder uses.
    let store = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(5)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let built = store.path().join("0000000000000000000000000000000c-out");
    // Restoration allows 256 levels.
    let dirs = nest(&built, 200, false);
    let deepest = dirs.last().unwrap().strip_prefix(&built).unwrap();
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("out");
    restore_store(&built, &target, store.path(), &[]).unwrap();
    assert_eq!(fs::read(target.join(deepest).join("f")).unwrap(), b"x");
    assert!(target.join(deepest).join("e").is_dir());
    remove_tree(&target).unwrap();
}

#[test]
fn refuses_a_parent_the_walk_did_not_come_from() {
    use jdix_core::tree::{identity, reopen_parent};
    let tmp = tempfile::tempdir().unwrap();
    for dir in ["a/b", "c"] {
        fs::create_dir_all(tmp.path().join(dir)).unwrap();
    }
    let a = fs::File::open(tmp.path().join("a")).unwrap();
    let b = fs::File::open(tmp.path().join("a/b")).unwrap();
    let id = identity(&rustix::fs::fstat(&a).unwrap());
    reopen_parent(&b, id).unwrap();
    // Moved elsewhere while the walk was below it.
    fs::rename(tmp.path().join("a/b"), tmp.path().join("c/b")).unwrap();
    let error = reopen_parent(&b, id).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn relocates_and_seals_deep_trees_with_few_descriptors() {
    if !with_descriptor_limit(64) {
        return;
    }
    let object = StoreObject {
        store_path: format!("/nix/store/{}-deep", "5".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    let sources = private();
    // Relocation allows 256 levels.
    let dirs = nest(&input(sources.path(), &object), 200, false);
    let deepest = dirs.last().unwrap().strip_prefix(&dirs[0]).unwrap();
    let prefix = private();
    let objects = [object];
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    let tool = report.objects[0].path.join(deepest).join("f");
    assert_eq!(fs::read(&tool).unwrap(), b"x");
    let mode = tool.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o444);
}

// Trees are walked recursively. Without optimizations, this one needs more than the 2 MiB
// that a test gets on macOS. A release build needs up to 512 KiB there.
#[test]
fn the_deepest_tree_relocation_accepts_is_reusable() {
    std::thread::Builder::new()
        .stack_size(crate::threads::STACK)
        .spawn(relocates_and_reuses_the_deepest_tree)
        .unwrap()
        .join()
        .unwrap();
}

fn relocates_and_reuses_the_deepest_tree() {
    let object = StoreObject {
        store_path: format!("/nix/store/{}-deepest", "6".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    let sources = private();
    // A file 256 levels below the object's root, the deepest relocation
    // accepts, and 257 below the prefix.
    nest(&input(sources.path(), &object), 255, false);
    let prefix = private();
    let objects = [object];
    relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    if !super::existing::supports_reuse(prefix.path()) {
        return;
    }
    crate::check_reusable_tree(prefix.path()).unwrap();
}

/// A parent with search and write but no read still lets a tree in it be
/// removed: the walk only searches it.
#[test]
fn removes_trees_from_parents_without_read_access() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let top = parent.join("tree");
    nest(&top, 3, true);
    fs::write(parent.join("file"), "x").unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
    remove_tree(&top).unwrap();
    remove_tree(&parent.join("file")).unwrap();
    let mode = parent.symlink_metadata().unwrap().permissions().mode();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
    assert_eq!(mode & 0o7777, 0o300);
}
