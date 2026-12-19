use super::setup::{Host, MacHost, VOLUME, setup_for, teardown_for};
use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

fn uid() -> u32 {
    geteuid().as_raw()
}

/// A root with a complete system store for the current user.
fn store_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let nix = root.path().join("nix");
    fs::DirBuilder::new().mode(0o755).create(&nix).unwrap();
    fs::write(nix.join(".mise-pkg-store"), marker_text(uid())).unwrap();
    fs::set_permissions(
        nix.join(".mise-pkg-store"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(nix.join("store"))
        .unwrap();
    root
}

#[test]
fn opens_a_store_set_up_for_this_user() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    assert_eq!(store.path(), root.path().join("nix/store"));
}

#[test]
fn refuses_any_sign_of_a_nix_installation() {
    for evidence in [
        "nix/var/nix/db",
        "nix/var/nix/daemon-socket",
        "nix/var/nix/profiles",
        "nix/receipt.json",
        "Library/LaunchDaemons/org.nixos.nix-daemon.plist",
        "Library/LaunchDaemons/systems.determinate.nix-daemon.plist",
        "etc/systemd/system/nix-daemon.service",
        "etc/systemd/system/nix-daemon.socket",
    ] {
        // Even a store that is otherwise valid and marked for this user.
        let root = store_root();
        let path = root.path().join(evidence);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        match SystemStore::open_in(root.path()) {
            Err(Refusal::NixInstallation { evidence: found }) => assert_eq!(found, path),
            other => panic!("{evidence}: {other:?}"),
        }
        let error = io::Error::from(SystemStore::open_in(root.path()).unwrap_err());
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("Nix installation"), "{error}");
    }
}

#[test]
fn refuses_a_store_mise_pkg_did_not_set_up() {
    let root = store_root();
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    assert!(matches!(
        SystemStore::open_in(root.path()),
        Err(Refusal::NotOurs { .. })
    ));
    fs::write(root.path().join("nix/.mise-pkg-store"), "something else\n").unwrap();
    fs::set_permissions(
        root.path().join("nix/.mise-pkg-store"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(matches!(
        SystemStore::open_in(root.path()),
        Err(Refusal::NotOurs { .. })
    ));
}

#[test]
fn refuses_a_store_set_up_for_another_user() {
    let root = store_root();
    let other = uid().wrapping_add(1);
    fs::write(root.path().join("nix/.mise-pkg-store"), marker_text(other)).unwrap();
    match SystemStore::open_in(root.path()) {
        Err(Refusal::Foreign { owner, user, .. }) => assert_eq!((owner, user), (other, uid())),
        other => panic!("{other:?}"),
    }
}

#[test]
fn refuses_a_store_others_can_reach_or_a_linked_one() {
    let root = store_root();
    let store = root.path().join("nix/store");
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        SystemStore::open_in(root.path()),
        Err(Refusal::Unsafe { .. })
    ));
    fs::remove_dir(&store).unwrap();
    let elsewhere = root.path().join("elsewhere");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    std::os::unix::fs::symlink(&elsewhere, &store).unwrap();
    assert!(matches!(
        SystemStore::open_in(root.path()),
        Err(Refusal::Unsafe { .. })
    ));
    // Nor a /nix that other users can write.
    let root = store_root();
    fs::set_permissions(root.path().join("nix"), fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        SystemStore::open_in(root.path()),
        Err(Refusal::Unsafe { .. })
    ));
}

#[test]
fn reports_a_missing_store() {
    let root = tempfile::tempdir().unwrap();
    let error = SystemStore::open_in(root.path()).unwrap_err();
    assert!(matches!(error, Refusal::Missing { .. }), "{error:?}");
    assert_eq!(io::Error::from(error).kind(), io::ErrorKind::NotFound);
}

#[test]
fn guards_every_store_under_nix() {
    let outside = tempfile::tempdir().unwrap();
    assert!(!guard(outside.path()).unwrap());
    for path in ["/nix/other", "/nix/store/x", "/nix", "/nix/var/nix/db"] {
        let error = guard(Path::new(path)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{path}");
    }
    // This host may have nothing at /nix, a Nix installation or a mise-pkg
    // store. Only the last passes.
    match (guard(Path::new(STORE)), SystemStore::open()) {
        (Ok(true), Ok(_)) => {}
        (Err(_), Err(_)) => {}
        other => panic!("{other:?}"),
    }
}

fn linux(root: &Path) -> Host {
    Host::at_root(root, 1000, 100, None)
}

fn mac(root: &Path, mac: MacHost) -> Host {
    Host::at_root(root, 501, 20, Some(mac))
}

fn clean_mac() -> MacHost {
    MacHost {
        container: "disk3".into(),
        ..MacHost::default()
    }
}

fn commands(plan: &Plan) -> Vec<String> {
    plan.steps.iter().map(ToString::to_string).collect()
}

#[test]
fn plans_a_linux_setup() {
    let root = tempfile::tempdir().unwrap();
    let plan = setup_for(&linux(root.path())).unwrap();
    assert_eq!(
        commands(&plan),
        [
            "/bin/mkdir -m 0755 /nix",
            "/usr/bin/tee /nix/.mise-pkg-store <<< $'mise-pkg-store v1\\nuid 1000'",
            "/bin/chmod 0644 /nix/.mise-pkg-store",
            "/bin/mkdir -m 0700 /nix/store",
            "/bin/chown 1000:100 /nix/store",
        ]
    );
    assert_eq!(
        plan.steps[1].stdin.as_deref(),
        Some("mise-pkg-store v1\nuid 1000\n")
    );
}

#[test]
fn plans_a_macos_setup_on_its_own_volume() {
    let root = tempfile::tempdir().unwrap();
    let host = mac(
        root.path(),
        MacHost {
            synthetic: Some("opt\tUsers/me/opt".into()),
            ..clean_mac()
        },
    );
    let plan = setup_for(&host).unwrap();
    let commands = commands(&plan);
    assert_eq!(
        commands,
        [
            "/usr/bin/tee -a /etc/synthetic.conf <<< $'\\nnix'",
            "/System/Library/Filesystems/apfs.fs/Contents/Resources/apfs.util -t",
            "/usr/bin/tee -a /etc/fstab <<< 'LABEL=mise-pkg-nix /nix apfs rw,nobrowse'",
            "/usr/sbin/diskutil apfs addVolume disk3 APFS mise-pkg-nix -mountpoint /nix",
            "/usr/sbin/diskutil enableOwnership /nix",
            "/usr/bin/mdutil -i off -d /nix",
            "/usr/bin/touch /nix/.metadata_never_index",
            "/usr/sbin/chown root:wheel /nix",
            "/bin/chmod 0755 /nix",
            "/usr/bin/tee /nix/.mise-pkg-store <<< $'mise-pkg-store v1\\nuid 501'",
            "/bin/chmod 0644 /nix/.mise-pkg-store",
            "/bin/mkdir -m 0700 /nix/store",
            "/usr/sbin/chown 501:20 /nix/store",
        ]
    );
    assert!(plan.steps[1].tolerate_failure);
}

#[test]
fn setup_refuses_what_it_did_not_create() {
    let root = tempfile::tempdir().unwrap();
    for (host, expected) in [
        (
            mac(
                root.path(),
                MacHost {
                    filevault: true,
                    ..clean_mac()
                },
            ),
            "FileVault",
        ),
        (
            mac(
                root.path(),
                MacHost {
                    synthetic: Some("# a comment\nnix\n".into()),
                    ..clean_mac()
                },
            ),
            "synthetic.conf",
        ),
        (
            mac(
                root.path(),
                MacHost {
                    fstab: Some("UUID=1234 /nix apfs rw\n".into()),
                    ..clean_mac()
                },
            ),
            "fstab",
        ),
        (Host::at_root(root.path(), 0, 0, None), "regular user"),
    ] {
        let error = setup_for(&host).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    // An existing /nix, which mise-pkg never takes over.
    fs::create_dir(root.path().join("nix")).unwrap();
    let error = setup_for(&linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    // A Nix installation, even one whose store the user owns.
    fs::create_dir_all(root.path().join("nix/var/nix/db")).unwrap();
    let error = setup_for(&linux(root.path())).unwrap_err();
    assert!(
        matches!(error, Refusal::NixInstallation { .. }),
        "{error:?}"
    );
    let error = teardown_for(&linux(root.path())).unwrap_err();
    assert!(
        matches!(error, Refusal::NixInstallation { .. }),
        "{error:?}"
    );
}

#[test]
fn an_existing_store_needs_no_setup() {
    let root = store_root();
    let host = Host::at_root(root.path(), uid(), 0, None);
    assert!(setup_for(&host).unwrap().is_empty());
}

#[test]
fn plans_a_linux_teardown_of_its_own_store_only() {
    let root = store_root();
    let host = Host::at_root(root.path(), uid(), 0, None);
    assert_eq!(
        commands(&teardown_for(&host).unwrap()),
        [
            "/bin/rm -rf --one-file-system /nix/store",
            "/bin/rm -f /nix/.mise-pkg-store",
            "/bin/rmdir /nix",
        ]
    );
    // Another user's store stays.
    let other = Host::at_root(root.path(), uid().wrapping_add(1), 0, None);
    assert!(teardown_for(&other).is_err());
    // An unmarked one too.
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    assert!(teardown_for(&host).is_err());
    // Nothing to do on a clean host.
    let clean = tempfile::tempdir().unwrap();
    assert!(teardown_for(&linux(clean.path())).unwrap().is_empty());
}

#[test]
fn plans_a_macos_teardown_that_keeps_other_entries() {
    let root = store_root();
    let host = Host::at_root(
        root.path(),
        uid(),
        0,
        Some(MacHost {
            synthetic: Some("opt\tUsers/me/opt\nnix\n".into()),
            fstab: Some("LABEL=mise-pkg-nix /nix apfs rw,nobrowse\n".into()),
            nix_volume: Some(("disk3s7".into(), VOLUME.into())),
            ..clean_mac()
        }),
    );
    let plan = teardown_for(&host).unwrap();
    assert_eq!(
        commands(&plan),
        [
            "/usr/sbin/diskutil apfs deleteVolume disk3s7",
            "/bin/rm -f /etc/fstab",
            "/usr/bin/tee /etc/synthetic.conf <<< $'opt\\tUsers/me/opt'",
        ]
    );
    assert_eq!(plan.steps[2].stdin.as_deref(), Some("opt\tUsers/me/opt\n"));
    // Another volume at /nix is never deleted.
    let foreign = Host::at_root(
        root.path(),
        uid(),
        0,
        Some(MacHost {
            nix_volume: Some(("disk3s7".into(), "Nix Store".into())),
            ..clean_mac()
        }),
    );
    assert!(teardown_for(&foreign).is_err());
    // Nor a synthetic entry that nothing ties to mise-pkg.
    let clean = tempfile::tempdir().unwrap();
    let unrelated = Host::at_root(
        clean.path(),
        uid(),
        0,
        Some(MacHost {
            synthetic: Some("nix\n".into()),
            ..clean_mac()
        }),
    );
    assert!(teardown_for(&unrelated).unwrap().is_empty());
}

#[test]
fn reads_plist_strings() {
    let plist = "<dict>\n\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
                 \t<key>MountPoint</key>\n\t<string>/nix</string>\n</dict>";
    assert_eq!(
        setup::plist_string(plist, "APFSContainerReference").as_deref(),
        Some("disk3")
    );
    assert_eq!(
        setup::plist_string(plist, "MountPoint").as_deref(),
        Some("/nix")
    );
    assert_eq!(setup::plist_string(plist, "VolumeName"), None);
}

fn nar(tokens: &[&str]) -> Vec<u8> {
    let mut bytes = vec![];
    for token in std::iter::once(&"nix-archive-1").chain(tokens) {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

/// A directory with an absolute link into another store object, as a
/// build output has.
fn output_nar(contents: &str) -> Vec<u8> {
    nar(&[
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "bin",
        "node",
        "(",
        "type",
        "regular",
        "contents",
        contents,
        ")",
        ")",
        "entry",
        "(",
        "name",
        "lib",
        "node",
        "(",
        "type",
        "symlink",
        "target",
        "/nix/store/11111111111111111111111111111111-dep/lib",
        ")",
        ")",
        ")",
    ])
}

fn hash(nar: &[u8]) -> String {
    use sha2::Digest;
    let mut text = String::from("sha256:");
    let digest: [u8; 32] = sha2::Sha256::digest(nar).into();
    crate::identity::append_nix32(&mut text, &digest);
    text
}

const BUILT: &str = "/nix/store/00000000000000000000000000000000-built";

#[test]
fn imports_a_local_output_verbatim_and_verifies_it() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let size = archive.len() as u64;
    let path = store
        .import_nar(BUILT, size, &hash(&archive), &archive[..])
        .unwrap();
    assert_eq!(path, store.path().join(&BUILT[11..]));
    assert_eq!(fs::read(path.join("bin")).unwrap(), b"#!/bin/sh\n");
    // The link stays absolute, as signed objects' do in this store.
    assert_eq!(
        fs::read_link(path.join("lib")).unwrap(),
        Path::new("/nix/store/11111111111111111111111111111111-dep/lib")
    );
    // Importing the same bytes again verifies the existing object.
    store
        .import_nar(BUILT, size, &hash(&archive), &archive[..])
        .unwrap();
    // Different bytes for the same path never replace it.
    let other = output_nar("#!/bin/bash\n");
    let error = store
        .import_nar(BUILT, other.len() as u64, &hash(&other), &other[..])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert_eq!(fs::read(path.join("bin")).unwrap(), b"#!/bin/sh\n");
}

#[test]
fn refuses_an_import_that_does_not_match_its_hash() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let claimed = hash(&output_nar("something else"));
    assert!(
        store
            .import_nar(BUILT, archive.len() as u64, &claimed, &archive[..])
            .is_err()
    );
    assert!(!store.path().join(&BUILT[11..]).exists());
    // Nothing is left behind but the store itself.
    assert_eq!(fs::read_dir(store.path()).unwrap().count(), 0);
}

#[test]
fn installers_refuse_a_nix_store_before_fetching() {
    let client = crate::Client::default();
    let root = "/nix/store/00000000000000000000000000000000-example";
    let fetch = |key: &str| -> io::Result<io::Empty> { panic!("fetched {key}") };
    let host_has_store = SystemStore::open().is_ok();
    for (store, verbatim) in [
        ("/nix/store", true),
        ("/nix/store", false),
        ("/nix/var/nix", true),
        ("/nix", false),
    ] {
        if host_has_store && store == STORE && verbatim {
            continue;
        }
        let result = if verbatim {
            client.install_verbatim(root, Path::new(store), fetch)
        } else {
            client.install(root, Path::new(store), fetch)
        };
        assert!(result.is_err(), "{store}");
    }
    assert!(crate::gc::Registry::initialize(Path::new("/nix/var")).is_err());
    assert!(!Path::new("/nix/var/.mise-pkg-roots-v1").exists());
    let source = crate::install_source(Path::new("/nix/var"), root, b"");
    assert!(source.is_err());
}
