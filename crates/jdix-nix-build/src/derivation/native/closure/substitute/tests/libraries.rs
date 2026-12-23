//! Two independently signed caches can disagree on a transitive shell tool.
use super::*;
use crate::{DevShellLibraries, LocalObject};
use std::{fs::File, process::Command};

const LIBRARY: &str = "/nix/store/22222222222222222222222222222222-headers";

fn libraries(group: &mut Fixture, tool: &[u8]) -> (DevShellLibraries, PathBuf) {
    group.add_nar(
        LIBRARY,
        RUNTIME,
        nar_from_files([("include/api.h", b"header".as_slice(), false)]).unwrap(),
    );
    group.add(RUNTIME, "", tool, true);
    let infos = install(group);
    let entries = group
        .client
        .replay_group(&[LIBRARY], &group.store, infos)
        .unwrap();
    let headers = entries.roots()[0].path.join("include");
    let result =
        DevShellLibraries::from_store(entries, File::open(&group.prefix).unwrap()).unwrap();
    (result, headers)
}

fn install(group: &Fixture) -> BTreeMap<String, String> {
    let mut infos = BTreeMap::new();
    group
        .client
        .install(LIBRARY, &group.store, |key| {
            let bytes = group.fetch(key)?;
            if key.ends_with(".narinfo") {
                infos.insert(key.to_owned(), String::from_utf8(bytes.to_vec()).unwrap());
            }
            Ok(bytes)
        })
        .unwrap();
    infos
}

#[test]
fn a_signed_lib64_alias_keeps_the_real_lib_hint() {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    fs::create_dir(source.path().join("lib")).unwrap();
    fs::write(source.path().join("lib/archive.a"), b"library").unwrap();
    symlink("lib", source.path().join("lib64")).unwrap();
    let nar = jdix_store::source::nar_from_directory(source.path(), |_| true).unwrap();
    let mut group = Fixture::new();
    group.add_nar(LIBRARY, "", nar);
    let infos = install(&group);
    let replay = || {
        group
            .client
            .replay_group(&[LIBRARY], &group.store, infos.clone())
    };
    let verified = replay().unwrap();
    let root = verified.roots()[0].path.clone();
    let mounted =
        DevShellLibraries::from_store(verified, File::open(&group.prefix).unwrap()).unwrap();
    drop(mounted);

    // A valid sibling never excuses a changed link through a host path.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(root.join("lib64")).unwrap();
    symlink("/usr/lib", root.join("lib64")).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(replay().is_err());
    fs::set_permissions(root.join("lib"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn signed_dependency_cannot_shadow_a_shell_tool() {
    let mut shell = Fixture::new();
    shell.add(RUNTIME, "", b"tool", true);
    let entry = shell
        .client
        .install_verbatim(RUNTIME, &shell.store, |key| shell.fetch(key))
        .unwrap()
        .remove(0);
    let name = RUNTIME.strip_prefix(STORE).unwrap().to_owned();
    let tool = LocalObject {
        store_path: entry.object.store_path,
        nar_hash: entry.object.nar_hash,
        path: entry.path,
        references: entry.object.references.into_iter().collect(),
    };
    let existing = BTreeMap::from([(name, tool)]);
    let mut matching = Fixture::new();
    let mut conflicting = Fixture::new();
    let mut cmd = Command::new("never-executed");
    let mut fds = Vec::new();
    let (bad, bad_headers) = libraries(&mut conflicting, b"another signed tool");
    assert!(bad.mounts.attach(&existing, &mut cmd, &mut fds, 3).is_err());
    assert!(fds.is_empty());
    assert_eq!(cmd.get_args().count(), 0);
    let (good, good_headers) = libraries(&mut matching, b"tool");
    good.mounts
        .attach(&existing, &mut cmd, &mut fds, 3)
        .unwrap();
    assert_eq!(fds.len(), 1);
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        ["--ro-bind-fd", "4", LIBRARY]
    );
    // Descriptors reserved for a view are never reused.
    good.mounts
        .attach(&existing, &mut cmd, &mut Vec::new(), 9)
        .unwrap();
    assert!(cmd.get_args().skip(3).eq(["--ro-bind-fd", "10", LIBRARY]));
    drop((fds, bad, good));
    // Fixture cleans single directories. Allow removal of the nested headers too.
    for path in [good_headers, bad_headers] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
