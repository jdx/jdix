use super::{Path, Report, StoreObject, fs, input, private, relocate, support, symlink};
use crate::{tree, verify_relocated};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

// Probe the clean fixture independently so an unexpected verification
// failure on a supported host cannot turn a positive test into a skip.
fn supports_reuse(prefix: &Path) -> bool {
    use rustix::fs::{AtFlags, CWD, StatxFlags, llistxattr, statx};

    let id = StatxFlags::MNT_ID;
    statx(CWD, prefix, AtFlags::SYMLINK_NOFOLLOW, id)
        .is_ok_and(|info| info.stx_mask & id.bits() != 0)
        && llistxattr(prefix, &mut [0; 1][..]) == Ok(0)
}

pub(super) fn check_reuse(prefix: &Path, verified: std::io::Result<Report>, expected: &Report) {
    if supports_reuse(prefix) {
        assert_eq!(&verified.unwrap(), expected);
    } else {
        assert!(verified.is_err());
    }
}

fn objects() -> [StoreObject; 2] {
    ['1', '2'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-synthetic", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

#[test]
fn compares_rewritten_elf_links_and_file_objects_without_changing_them() {
    let source = private();
    let output = private();
    let objects = objects();
    let [program, loader] = &objects;
    let root = input(source.path(), program);
    fs::create_dir(&root).unwrap();
    let elf = support::elf(&loader.store_path, &format!("{}/lib", program.store_path));
    fs::write(root.join("tool"), elf).unwrap();
    symlink(&loader.store_path, root.join("loader")).unwrap();
    fs::write(input(source.path(), loader), vec![7; 32769]).unwrap();

    let prefix = output.path();
    let mut report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(report.elf_files_changed, 1);
    let verify = || verify_relocated(source.path(), prefix, &objects);
    let file = report.objects[1].path.clone();
    let inode = file.metadata().unwrap().ino();
    check_reuse(prefix, verify(), &report);
    assert_eq!(file.metadata().unwrap().ino(), inode);

    // A matching digest in an edited local report cannot vouch for a file.
    let mut changed = fs::read(&file).unwrap();
    *changed.last_mut().unwrap() = 8;
    fs::write(&file, &changed).unwrap();
    report.objects[1].tree_sha256 = tree::digest(&file, 0).unwrap();
    report.verify_at(prefix).unwrap();
    assert!(verify().is_err());
    assert_eq!(fs::read(file).unwrap(), changed);
}

#[test]
fn checks_exact_aliases_entries_modes_and_raw_link_targets() {
    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        symlink("file", root.join("link")).unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let root = &report.objects[0].path;
    let file = root.join("file");
    let verify = || verify_relocated(source.path(), prefix, &objects);
    for dir in [prefix, root] {
        let extra = dir.join("extra");
        fs::write(&extra, b"").unwrap();
        assert!(verify().is_err());
        fs::remove_file(extra).unwrap();
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o664)).unwrap();
    assert!(verify().is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let outside = source.path().join("outside");
    fs::hard_link(&file, &outside).unwrap();
    assert!(verify().is_err());
    fs::remove_file(outside).unwrap();
    check_reuse(prefix, verify(), &report);
    let moved = source.path().join("moved");
    fs::rename(root, &moved).unwrap();
    symlink(&moved, root).unwrap();
    assert!(verify().is_err());
    fs::remove_file(root).unwrap();
    fs::rename(&moved, root).unwrap();
    check_reuse(prefix, verify(), &report);
    let link = root.join("link");
    fs::remove_file(&link).unwrap();
    symlink("file/", &link).unwrap();
    assert!(verify().is_err());
    fs::remove_file(&link).unwrap();
    symlink("file", &link).unwrap();
    fs::remove_file(&file).unwrap();
    assert!(verify().is_err());
    symlink(input(source.path(), &objects[0]).join("file"), &file).unwrap();
    assert!(verify().is_err());
    assert!(file.is_symlink());
}

#[test]
fn rejects_additional_file_metadata() {
    use rustix::fs::{XattrFlags, setxattr};

    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        fs::write(input(source.path(), object), b"inert").unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let file = &report.objects[0].path;
    if !supports_reuse(prefix) {
        assert!(verify_relocated(source.path(), prefix, &objects).is_err());
        return;
    }
    match setxattr(file, "user.test", b"extra", XattrFlags::CREATE) {
        Ok(()) => (),
        Err(rustix::io::Errno::NOTSUP) => return,
        Err(e) => panic!("cannot set fixture attribute: {e}"),
    }
    assert_eq!(
        verify_relocated(source.path(), prefix, &objects)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
}
