use super::setup::{
    ADD_NIX, DAEMON_PLIST, FSTAB_LINE, FSTAB_NOTE, Host, MacHost, RootCommand, VOLUME_RECORD,
    Volume, add_volume, plan_for, status_for,
};
use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

mod claims;

fn uid() -> u32 {
    geteuid().as_raw()
}

/// A root with a complete system store for the current user.
fn store_root() -> crate::temp::TempDir {
    let root = crate::temp::tempdir().unwrap();
    let nix = root.path().join("nix");
    fs::DirBuilder::new().mode(0o755).create(&nix).unwrap();
    fs::write(nix.join(".mise-pkg-store"), marker_text(uid())).unwrap();
    fs::set_permissions(
        nix.join(".mise-pkg-store"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    for dir in ["store", ".mise-pkg-state-store"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(nix.join(dir))
            .unwrap();
    }
    root
}

#[test]
fn opens_a_store_set_up_for_this_user() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    assert_eq!(store.path(), root.path().join("nix/store"));
}

#[test]
fn system_store_initializes_and_opens_its_registry_with_fresh_admission() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    assert_eq!(
        store.open_registry().err().unwrap().kind(),
        io::ErrorKind::NotFound
    );
    let registry = store.initialize_registry().unwrap();
    assert_eq!(registry.store(), store.path().as_path());
    let reopened = store.open_registry().unwrap();
    assert_eq!(reopened.store(), store.path().as_path());

    // If a Nix installation appears later, fresh admission fails closed.
    let evidence = root.path().join("nix/receipt.json");
    fs::write(&evidence, "").unwrap();
    assert_eq!(
        store.open_registry().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        store.initialize_registry().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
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
    // Others can reach it, or its owner cannot add objects.
    for mode in [0o755, 0o500] {
        fs::set_permissions(&store, fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(
            SystemStore::open_in(root.path()),
            Err(Refusal::Unsafe { .. })
        ));
    }
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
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
    let root = crate::temp::tempdir().unwrap();
    let error = SystemStore::open_in(root.path()).unwrap_err();
    assert!(matches!(error, Refusal::Missing { .. }), "{error:?}");
    assert_eq!(io::Error::from(error).kind(), io::ErrorKind::NotFound);
}

#[test]
fn guards_every_store_under_nix() {
    let outside = crate::temp::tempdir().unwrap();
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

/// A Linux host for the current user, whose files the test owns in place
/// of root.
fn linux(root: &Path) -> Host {
    let mut host = Host::at_root(root, uid(), 100, None);
    host.superuser = uid();
    host
}

fn mac(root: &Path, mac: MacHost) -> Host {
    Host::at_root(root, 501, 20, Some(mac))
}

fn mac_as(root: &Path, uid: u32, mac: MacHost) -> Host {
    let mut host = Host::at_root(root, uid, 20, Some(mac));
    host.superuser = uid;
    host
}

fn clean_mac() -> MacHost {
    MacHost {
        container: "disk3".into(),
        filevault: Some(false),
        ..MacHost::default()
    }
}

fn commands(plan: &Plan) -> Vec<String> {
    plan.steps
        .iter()
        .map(|step| step.command.to_string())
        .collect()
}

fn pending(plan: &Plan) -> Vec<String> {
    plan.pending()
        .map(|step| step.command.to_string())
        .collect()
}

/// Runs the Linux commands of a plan against a fake root, as root would.
#[derive(Default)]
struct FakeRoot {
    root: PathBuf,
    ran: Vec<String>,
    /// Fail the first command whose text starts with this.
    fail: Option<&'static str>,
    /// Report failure for commands starting with this after doing their work.
    fail_after: Option<&'static str>,
}

impl FakeRoot {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            ..Self::default()
        }
    }
}

impl Runner for FakeRoot {
    fn run(&mut self, command: &RootCommand) -> io::Result<()> {
        let text = command.to_string();
        if self.fail.is_some_and(|prefix| text.starts_with(prefix)) {
            return Err(io::Error::other("refused"));
        }
        self.ran.push(text.clone());
        let at = |path: &str| self.root.join(path.trim_start_matches('/'));
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        let fail_after = self
            .fail_after
            .is_some_and(|prefix| text.starts_with(prefix));
        let done = match (command.program.as_str(), args.as_slice()) {
            ("/bin/mkdir", ["-p", path]) => fs::create_dir_all(at(path)),
            // Every file already belongs to the test user.
            ("/bin/chown", [_, _]) => Ok(()),
            ("/bin/chmod", [mode, path]) => fs::set_permissions(
                at(path),
                fs::Permissions::from_mode(u32::from_str_radix(mode, 8).unwrap()),
            ),
            ("/usr/bin/tee", [path]) => fs::write(at(path), command.stdin.as_deref().unwrap()),
            ("/bin/rm", ["-rf", "--one-file-system", path]) => fs::remove_dir_all(at(path)),
            ("/bin/rm", ["-f", "-d", paths @ ..]) => paths.iter().try_for_each(|path| {
                let path = at(path);
                match path.symlink_metadata() {
                    Ok(meta) if meta.is_dir() => fs::remove_dir(path),
                    Ok(_) => fs::remove_file(path),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            }),
            _ => panic!("unexpected command {text}"),
        };
        if fail_after {
            done?;
            return Err(io::Error::other("exit status: 253"));
        }
        done
    }
}

/// Runs nothing, as when a command succeeds without effect.
struct NoEffect(Vec<String>);

impl Runner for NoEffect {
    fn run(&mut self, command: &RootCommand) -> io::Result<()> {
        self.0.push(command.to_string());
        Ok(())
    }
}

const LINUX_SETUP: [&str; 11] = [
    "/bin/mkdir -p /nix",
    "/bin/chown 0:0 /nix",
    "/bin/chmod 0755 /nix",
    "/usr/bin/tee /nix/.mise-pkg-store <<< $'mise-pkg-store v1\\nuid 1000'",
    "/bin/chmod 0644 /nix/.mise-pkg-store",
    "/bin/mkdir -p /nix/store",
    "/bin/chown 1000:100 /nix/store",
    "/bin/chmod 0700 /nix/store",
    "/bin/mkdir -p /nix/.mise-pkg-state-store",
    "/bin/chown 1000:100 /nix/.mise-pkg-state-store",
    "/bin/chmod 0700 /nix/.mise-pkg-state-store",
];

#[test]
fn plans_a_fresh_linux_setup() {
    let root = crate::temp::tempdir().unwrap();
    let host = Host::at_root(root.path(), 1000, 100, None);
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert_eq!(commands(&plan), LINUX_SETUP);
    assert_eq!(pending(&plan), LINUX_SETUP);
    assert_eq!(
        plan.steps[3].command.stdin.as_deref(),
        Some("mise-pkg-store v1\nuid 1000\n")
    );
    assert!(matches!(status_for(&host), Status::Absent));
}

#[test]
fn setup_runs_only_what_is_left_and_then_nothing() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    // A setup interrupted after the marker.
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    let marker = root.path().join("nix/.mise-pkg-store");
    fs::write(&marker, marker_text(uid())).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o664)).unwrap();
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert_eq!(
        pending(&plan),
        [
            "/bin/chmod 0644 /nix/.mise-pkg-store",
            "/bin/mkdir -p /nix/store",
            &format!("/bin/chown {}:100 /nix/store", uid()),
            "/bin/chmod 0700 /nix/store",
            "/bin/mkdir -p /nix/.mise-pkg-state-store",
            &format!("/bin/chown {}:100 /nix/.mise-pkg-state-store", uid()),
            "/bin/chmod 0700 /nix/.mise-pkg-state-store",
        ]
    );
    let Status::Partial { pending, reboot } = status_for(&host) else {
        panic!("{:?}", status_for(&host));
    };
    assert_eq!(pending.len(), 7);
    assert!(!reboot);

    let mut runner = FakeRoot::new(root.path());
    let ((), events) = jdix_core::progress::Recorder::record(|| {
        plan.run_with(&mut runner, || Ok(host.clone())).unwrap()
    });
    // One counted task, through every step, done or not.
    assert!(matches!(
        &events[0],
        jdix_core::progress::Event::Start { label, total: Some(11), .. }
            if label == "setting up the system store"
    ));
    let advanced: u64 = events
        .iter()
        .map(|event| match event {
            jdix_core::progress::Event::Advance { by, .. } => *by,
            _ => 0,
        })
        .sum();
    assert_eq!(advanced, 11);
    assert_eq!(
        jdix_core::progress::outcomes(&events),
        [(
            "setting up the system store".to_owned(),
            jdix_core::progress::Outcome::Done
        )]
    );
    // The chown had nothing to do, since the test user owns the store.
    assert_eq!(
        runner.ran,
        [
            "/bin/chmod 0644 /nix/.mise-pkg-store",
            "/bin/mkdir -p /nix/store",
            "/bin/chmod 0700 /nix/store",
            "/bin/mkdir -p /nix/.mise-pkg-state-store",
            "/bin/chmod 0700 /nix/.mise-pkg-state-store",
        ]
    );
    assert!(status_for(&host).is_healthy());
    assert!(SystemStore::open_in(root.path()).is_ok());

    // Done: the same plan runs nothing more, and a new one has nothing.
    let mut again = FakeRoot::new(root.path());
    plan.run_with(&mut again, || Ok(host.clone())).unwrap();
    assert!(again.ran.is_empty());
    assert!(plan_for(Action::Setup, &host).unwrap().is_done());
}

#[test]
fn teardown_reverses_setup() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    let probe = || Ok(host.clone());
    let setup = plan_for(Action::Setup, &host).unwrap();
    setup
        .run_with(&mut FakeRoot::new(root.path()), probe)
        .unwrap();
    assert!(status_for(&host).is_healthy());
    fs::write(root.path().join("nix/store/object"), "").unwrap();

    let teardown = plan_for(Action::Teardown, &host).unwrap();
    assert_eq!(
        pending(&teardown),
        [
            "/bin/rm -rf --one-file-system /nix/store",
            "/bin/rm -rf --one-file-system /nix/.mise-pkg-state-store",
            "/bin/rm -f -d /nix/.mise-pkg-store /nix",
        ]
    );
    teardown
        .run_with(&mut FakeRoot::new(root.path()), probe)
        .unwrap();
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    assert!(matches!(status_for(&host), Status::Absent));
    assert!(plan_for(Action::Teardown, &host).unwrap().is_done());
}

#[test]
fn a_plan_stops_at_the_first_failure() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    let mut runner = FakeRoot::new(root.path());
    runner.fail = Some("/usr/bin/tee");
    let error = plan.run_with(&mut runner, || Ok(host.clone())).unwrap_err();
    assert_eq!(error.number, 4);
    assert!(error.reason.contains("refused"), "{error}");
    // The chmod runs only if the umask left /nix other than 0755.
    assert_eq!(runner.ran[0], "/bin/mkdir -p /nix");
    assert!(
        runner.ran[1..]
            .iter()
            .all(|ran| ran == "/bin/chmod 0755 /nix")
    );
    assert!(!root.path().join("nix/store").exists());
    // Running again picks up where it stopped.
    let mut runner = FakeRoot::new(root.path());
    plan.run_with(&mut runner, || Ok(host.clone())).unwrap();
    assert_eq!(
        runner.ran[0],
        LINUX_SETUP[3].replace("1000", &uid().to_string())
    );
    assert!(status_for(&host).is_healthy());
}

#[test]
fn a_step_whose_result_is_missing_fails() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    let mut runner = NoEffect(Vec::new());
    let error = plan.run_with(&mut runner, || Ok(host.clone())).unwrap_err();
    assert_eq!(error.number, 1);
    assert!(error.reason.contains("result is missing"), "{error}");
    assert_eq!(runner.0.len(), 1);
}

#[test]
fn a_set_up_store_needs_nothing() {
    let root = store_root();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert!(plan.is_done());
    assert_eq!(plan.steps.len(), LINUX_SETUP.len());
    assert!(status_for(&host).is_healthy());
    let mut runner = NoEffect(Vec::new());
    plan.run_with(&mut runner, || Ok(host.clone())).unwrap();
    assert!(runner.0.is_empty());
}

#[test]
fn plans_a_macos_setup_on_its_own_volume() {
    let root = crate::temp::tempdir().unwrap();
    let host = mac(
        root.path(),
        MacHost {
            synthetic: Some("opt\tUsers/me/opt".into()),
            ..clean_mac()
        },
    );
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert_eq!(
        commands(&plan),
        [
            "/usr/bin/tee -a /etc/fstab <<< 'LABEL=mise-pkg-nix /nix apfs rw,nobrowse'",
            &add_nix(),
            "/System/Library/Filesystems/apfs.fs/Contents/Resources/apfs.util -t",
            &RootCommand::new("/bin/sh", &["-c", &add_volume("disk3", false)]).to_string(),
            "/usr/sbin/diskutil mount -mountPoint /nix mise-pkg-nix",
            "/usr/sbin/diskutil enableOwnership /nix",
            "/usr/bin/mdutil -i off -d /nix",
            "/usr/bin/touch /nix/.metadata_never_index",
            "/usr/sbin/chown 0:0 /nix",
            "/bin/chmod 0755 /nix",
            "/usr/bin/tee /nix/.mise-pkg-store <<< $'mise-pkg-store v1\\nuid 501'",
            "/bin/chmod 0644 /nix/.mise-pkg-store",
            "/bin/mkdir -p /nix/store",
            "/usr/sbin/chown 501:20 /nix/store",
            "/bin/chmod 0700 /nix/store",
            "/bin/mkdir -p /nix/.mise-pkg-state-store",
            "/usr/sbin/chown 501:20 /nix/.mise-pkg-state-store",
            "/bin/chmod 0700 /nix/.mise-pkg-state-store",
        ]
    );
    assert_eq!(pending(&plan).len(), plan.steps.len());
    assert!(plan.notes.iter().any(|note| note.contains("reboot")));
}

#[test]
fn macos_setup_asks_for_a_reboot_when_it_cannot_create_nix() {
    let root = crate::temp::tempdir().unwrap();
    // synthetic.conf names /nix, but it does not exist yet.
    let host = mac(
        root.path(),
        MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            ..clean_mac()
        },
    );
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert!(plan.steps[0].done && plan.steps[1].done);
    let Status::Partial { reboot, .. } = status_for(&host) else {
        panic!("{:?}", status_for(&host));
    };
    assert!(reboot);
    let mut runner = NoEffect(Vec::new());
    let error = plan.run_with(&mut runner, || Ok(host.clone())).unwrap_err();
    assert_eq!(error.number, 3);
    assert!(error.reason.contains("Reboot"), "{error}");
    assert_eq!(
        runner.0,
        ["/System/Library/Filesystems/apfs.fs/Contents/Resources/apfs.util -t"]
    );
}

#[test]
fn macos_status_after_an_update_reset_the_mount_point() {
    let root = store_root();
    let volume = Volume {
        device: "disk3s7".into(),
        uuid: VOLUME_UUID.into(),
        mount_point: Some("/nix".into()),
        ownership: true,
        indexing_off: true,
        ..Volume::default()
    };
    fs::write(root.path().join("nix/.metadata_never_index"), "").unwrap();
    let mut host = Host::at_root(
        root.path(),
        uid(),
        20,
        Some(MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            volume: Some(volume),
            at_nix: Some(VOLUME.into()),
            ..clean_mac()
        }),
    );
    host.superuser = uid();
    assert!(status_for(&host).is_healthy());
    // An update dropped the synthetic entry.
    host.macos.as_mut().unwrap().synthetic = Some(String::new());
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert_eq!(pending(&plan), [add_nix()]);
    assert!(matches!(status_for(&host), Status::Partial { .. }));
}

#[test]
fn setup_refuses_what_it_did_not_create() {
    let root = crate::temp::tempdir().unwrap();
    for (host, expected) in [
        (
            mac(
                root.path(),
                MacHost {
                    at_nix: Some("Nix Store".into()),
                    ..clean_mac()
                },
            ),
            "Nix Store",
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
        (
            // Another entry for /nix beside setup's own.
            mac(
                root.path(),
                MacHost {
                    fstab: Some(format!("{FSTAB_LINE}\nUUID=1234 /nix apfs rw\n")),
                    ..clean_mac()
                },
            ),
            "fstab",
        ),
    ] {
        let error = plan_for(Action::Setup, &host).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        // With FileVault on, nothing is set up yet: only creating is refused.
        let status = status_for(&host);
        if expected == "FileVault" {
            assert!(matches!(status, Status::Absent), "{status}");
        } else {
            assert!(matches!(status, Status::Refused(_)), "{status}");
        }
    }
    // Root, whom only the real host's entry point refuses, so that these
    // tests do not depend on who runs them.
    let error = super::setup::regular_user(&Host::at_root(root.path(), 0, 0, None)).unwrap_err();
    assert!(error.to_string().contains("regular user"), "{error}");
    // An existing /nix holding other files, which mise-pkg never takes over.
    fs::create_dir_all(root.path().join("nix/opt")).unwrap();
    let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    // A store with objects but no marker.
    fs::remove_dir(root.path().join("nix/opt")).unwrap();
    fs::create_dir_all(root.path().join("nix/store/object")).unwrap();
    let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    // Another user's marker.
    fs::write(
        root.path().join("nix/.mise-pkg-store"),
        marker_text(uid().wrapping_add(1)),
    )
    .unwrap();
    fs::set_permissions(
        root.path().join("nix/.mise-pkg-store"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::Foreign { .. }), "{error:?}");
    let error = plan_for(Action::Teardown, &linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::Foreign { .. }), "{error:?}");
}

#[test]
fn refuses_to_plan_anything_for_a_nix_installation() {
    // A Nix installation, even one whose store the user owns.
    let root = store_root();
    fs::create_dir_all(root.path().join("nix/var/nix/db")).unwrap();
    let host = linux(root.path());
    for action in [Action::Setup, Action::Teardown] {
        let error = plan_for(action, &host).unwrap_err();
        assert!(
            matches!(error, Refusal::NixInstallation { .. }),
            "{error:?}"
        );
    }
    assert!(matches!(
        status_for(&host),
        Status::Refused(Refusal::NixInstallation { .. })
    ));
}

#[test]
fn linux_teardown_keeps_what_it_cannot_attribute() {
    let root = store_root();
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    assert!(plan_for(Action::Teardown, &linux(root.path())).is_err());
    let clean = crate::temp::tempdir().unwrap();
    let plan = plan_for(Action::Teardown, &linux(clean.path())).unwrap();
    assert!(plan.is_done() && plan.notes.is_empty());
    // An empty /nix, as left when setup stopped before the marker or
    // teardown stopped after removing it, stays, with a note that says so.
    fs::create_dir(clean.path().join("nix")).unwrap();
    let plan = plan_for(Action::Teardown, &linux(clean.path())).unwrap();
    assert!(plan.is_done());
    assert!(
        plan.notes
            .iter()
            .any(|note| note.contains("sudo rmdir /nix")),
        "{:?}",
        plan.notes
    );
    // A /nix holding anything else gets no such note.
    fs::write(clean.path().join("nix/other"), "").unwrap();
    let plan = plan_for(Action::Teardown, &linux(clean.path())).unwrap();
    assert!(plan.is_done() && plan.notes.is_empty());
}

#[test]
fn plans_a_macos_teardown_that_keeps_other_entries() {
    let root = store_root();
    let volume = Volume {
        device: "disk3s7".into(),
        uuid: VOLUME_UUID.into(),
        mount_point: Some("/nix".into()),
        ownership: true,
        indexing_off: true,
        ..Volume::default()
    };
    let host = mac_as(
        root.path(),
        uid(),
        MacHost {
            synthetic: Some("opt\tUsers/me/opt\nnix\n".into()),
            fstab: Some(format!("{FSTAB_NOTE}\n{FSTAB_LINE}\n")),
            volume: Some(volume),
            at_nix: Some(VOLUME.into()),
            ..clean_mac()
        },
    );
    let plan = plan_for(Action::Teardown, &host).unwrap();
    let fstab = "/usr/bin/sed -i '' -e '/^LABEL=mise-pkg-nix \\/nix apfs rw,nobrowse$/d' \
                 -e '/^# mise-pkg added nix to \\/etc\\/synthetic\\.conf$/d' \
                 -e '/^# mise-pkg volume [0-9A-Fa-f-]*$/d' /etc/fstab";
    assert_eq!(
        pending(&plan),
        [
            "/usr/sbin/diskutil apfs deleteVolume mise-pkg-nix",
            "/usr/bin/sed -i '' -e '/^nix[[:space:]]*$/d' /etc/synthetic.conf",
            fstab,
        ]
    );
    assert!(plan.notes.iter().any(|note| note.contains("reboot")));
    // A nix line that was there before setup stays.
    let mut kept = host.clone();
    kept.macos.as_mut().unwrap().fstab = Some(format!("{FSTAB_LINE}\n"));
    let plan = plan_for(Action::Teardown, &kept).unwrap();
    assert_eq!(
        pending(&plan),
        ["/usr/sbin/diskutil apfs deleteVolume mise-pkg-nix", fstab]
    );
    assert!(plan.notes.iter().any(|note| note.contains("stays")));
    // Another volume at /nix is never deleted.
    let foreign = mac_as(
        root.path(),
        uid(),
        MacHost {
            at_nix: Some("Nix Store".into()),
            ..clean_mac()
        },
    );
    assert!(plan_for(Action::Teardown, &foreign).is_err());
    // Nor a synthetic entry that nothing ties to mise-pkg.
    let clean = crate::temp::tempdir().unwrap();
    let unrelated = mac(
        clean.path(),
        MacHost {
            synthetic: Some("nix\n".into()),
            ..clean_mac()
        },
    );
    assert!(plan_for(Action::Teardown, &unrelated).unwrap().is_done());
}

#[test]
fn reads_plist_values() {
    let plist = "<dict>\n\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
                 \t<key>MountPoint</key>\n\t<string>/nix</string>\n\
                 \t<key>GlobalPermissionsEnabled</key>\n\t<true/>\n</dict>";
    assert_eq!(
        setup::plist_string(plist, "APFSContainerReference").as_deref(),
        Some("disk3")
    );
    assert_eq!(
        setup::plist_string(plist, "MountPoint").as_deref(),
        Some("/nix")
    );
    assert_eq!(setup::plist_string(plist, "VolumeName"), None);
    assert_eq!(
        setup::plist_bool(plist, "GlobalPermissionsEnabled"),
        Some(true)
    );
    assert_eq!(setup::plist_bool(plist, "MountPoint"), None);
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
    linked_nar(
        contents,
        "/nix/store/11111111111111111111111111111111-dep/lib",
    )
}

fn linked_nar(contents: &str, target: &str) -> Vec<u8> {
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
        target,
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
        .import_nar(BUILT, size, &hash(&archive), &[], &archive[..])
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
        .import_nar(BUILT, size, &hash(&archive), &[], &archive[..])
        .unwrap();
    // Different bytes for the same path never replace it.
    let other = output_nar("#!/bin/bash\n");
    let error = store
        .import_nar(BUILT, other.len() as u64, &hash(&other), &[], &other[..])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert_eq!(fs::read(path.join("bin")).unwrap(), b"#!/bin/sh\n");
}

#[test]
fn imports_keep_the_links_nixos_makes_to_the_system() {
    for target in [
        "/dev/null",
        "/proc/mounts",
        "/var/lib/cups",
        "/run/systemd/resolve/stub-resolv.conf",
        "/run/systemd/resolve/resolv.conf",
        "/run/opengl-driver/share/egl/egl_external_platform.d/",
        "/etc/environment",
        "../../../etc/environment",
        "/etc/bluetooth/main.conf",
    ] {
        let root = store_root();
        let store = SystemStore::open_in(root.path()).unwrap();
        let archive = linked_nar("", target);
        // The second import verifies what the first one wrote.
        for _ in 0..2 {
            let path = store
                .import_nar(
                    BUILT,
                    archive.len() as u64,
                    &hash(&archive),
                    &[],
                    &archive[..],
                )
                .unwrap();
            assert_eq!(fs::read_link(path.join("lib")).unwrap().as_os_str(), target);
        }
        // Never as the object itself.
        let link = nar(&["(", "type", "symlink", "target", target, ")"]);
        let other = "/nix/store/22222222222222222222222222222222-link";
        let result = store.import_nar(other, link.len() as u64, &hash(&link), &[], &link[..]);
        assert!(result.is_err(), "{target}");
    }
}

#[test]
fn refuses_an_import_that_does_not_match_its_hash() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let claimed = hash(&output_nar("something else"));
    assert!(
        store
            .import_nar(BUILT, archive.len() as u64, &claimed, &[], &archive[..])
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
    let roots = Path::new("/nix/var/.mise-pkg-roots-v1");
    let before = roots.symlink_metadata().ok().map(|m| (m.ino(), m.mtime()));
    let Err(refusal) = crate::gc::Registry::initialize(Path::new("/nix/var")) else {
        panic!("a registry at /nix/var");
    };
    assert!(refusal.to_string().contains("/nix"), "{refusal}");
    let after = roots.symlink_metadata().ok().map(|m| (m.ino(), m.mtime()));
    assert_eq!(before, after);
    let source = crate::install_source(Path::new("/nix/var"), root, b"");
    assert!(source.is_err());
}

/// Runs the macOS commands of a plan against a simulated host.
struct FakeMac<'a> {
    host: &'a std::cell::RefCell<Host>,
    /// Whether `apfs.util -t` can create /nix without a reboot.
    stitches: bool,
    /// Whether `apfs.util -t` exits with an error even when it worked.
    stitch_fails: bool,
    /// The uid whose marker the volume holds, seen once it is mounted.
    volume_marker: Option<u32>,
    /// The passphrase stored in the fake System keychain.
    passphrase: Option<String>,
}

impl Runner for FakeMac<'_> {
    fn run(&mut self, command: &RootCommand) -> io::Result<()> {
        let mut host = self.host.borrow_mut();
        let root = host.root.clone();
        let at = |path: &str| root.join(path.trim_start_matches('/'));
        let mac = host.macos.as_mut().unwrap();
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        let stdin = command.stdin.as_deref().unwrap_or_default();
        match (command.program.as_str(), args.as_slice()) {
            ("/bin/sh", ["-c", ADD_NIX]) => {
                let synthetic = mac.synthetic.get_or_insert_default();
                if !synthetic.lines().any(|line| line.trim_end() == "nix") {
                    if !synthetic.is_empty() && !synthetic.ends_with('\n') {
                        synthetic.push('\n');
                    }
                    synthetic.push_str("nix\n");
                    let fstab = mac.fstab.get_or_insert_default();
                    if !fstab.is_empty() && !fstab.ends_with('\n') {
                        fstab.push('\n');
                    }
                    fstab.push_str(&format!("{FSTAB_NOTE}\n"));
                }
            }
            ("/usr/bin/tee", ["-a", "/etc/fstab"]) => {
                mac.fstab.get_or_insert_default().push_str(stdin);
            }
            (program, ["-t"]) if program.ends_with("/apfs.util") => {
                if self.stitches && mac.synthetic.as_deref().is_some_and(|s| s.contains("nix")) {
                    fs::DirBuilder::new().mode(0o755).create(at("/nix"))?;
                }
                if self.stitch_fails {
                    return Err(io::Error::other("exit status: 253"));
                }
            }
            ("/bin/sh", ["-c", script]) if *script == add_volume("disk3", false) => {
                mac.volume = Some(Volume {
                    device: "disk3s7".into(),
                    uuid: VOLUME_UUID.into(),
                    mount_point: Some("/nix".into()),
                    ..Volume::default()
                });
                mac.at_nix = Some(VOLUME.into());
                mac.fstab
                    .get_or_insert_default()
                    .push_str(&format!("{VOLUME_RECORD}{VOLUME_UUID}\n"));
            }
            ("/usr/sbin/diskutil", ["mount", "-mountPoint", "/nix", VOLUME]) => {
                mac.volume.as_mut().unwrap().mount_point = Some("/nix".into());
                mac.at_nix = Some(VOLUME.into());
                if let Some(owner) = self.volume_marker {
                    let marker = at(MARKER);
                    fs::write(&marker, marker_text(owner))?;
                    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644))?;
                }
            }
            ("/usr/sbin/diskutil", ["enableOwnership", "/nix"]) => {
                mac.volume.as_mut().unwrap().ownership = true;
            }
            ("/usr/bin/mdutil", ["-i", "off", "-d", "/nix"]) => {
                mac.volume.as_mut().unwrap().indexing_off = true;
            }
            ("/usr/sbin/diskutil", ["apfs", "deleteVolume", VOLUME]) => {
                mac.volume = None;
                mac.at_nix = None;
                for entry in fs::read_dir(at("/nix"))? {
                    let path = entry?.path();
                    if path.is_dir() {
                        fs::remove_dir_all(path)?;
                    } else {
                        fs::remove_file(path)?;
                    }
                }
            }
            ("/usr/bin/sed", ["-i", "", "-e", _, "/etc/synthetic.conf"]) => {
                let text = mac.synthetic.take().unwrap_or_default();
                mac.synthetic = Some(
                    text.lines()
                        .filter(|line| line.trim() != "nix")
                        .map(|line| format!("{line}\n"))
                        .collect(),
                );
            }
            ("/usr/bin/sed", ["-i", "", "-e", _, "-e", _, "-e", _, "/etc/fstab"]) => {
                let text = mac.fstab.take().unwrap_or_default();
                mac.fstab = Some(
                    text.lines()
                        .filter(|line| *line != FSTAB_LINE && *line != FSTAB_NOTE)
                        .filter(|line| !line.starts_with(VOLUME_RECORD))
                        .map(|line| format!("{line}\n"))
                        .collect(),
                );
            }
            ("/usr/bin/touch", [path]) => fs::write(at(path), "")?,
            // Every file already belongs to the test user.
            ("/usr/sbin/chown", [_, _]) => {}
            ("/bin/chmod", [mode, path]) => fs::set_permissions(
                at(path),
                fs::Permissions::from_mode(u32::from_str_radix(mode, 8).unwrap()),
            )?,
            ("/usr/bin/tee", [path]) => fs::write(at(path), stdin)?,
            ("/usr/bin/security", ["-i"]) => {
                assert!(!mac.keychain_item, "the passphrase is stored once");
                let words: Vec<&str> = stdin.split_whitespace().collect();
                let at_w = words.iter().position(|w| *w == "-w").unwrap();
                let secret = words[at_w + 1];
                assert_eq!(secret.len(), 64, "{stdin}");
                assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(stdin.contains("-T /usr/sbin/diskutil -T /usr/bin/security "));
                self.passphrase = Some(secret.into());
                mac.keychain_item = true;
            }
            ("/usr/bin/security", ["delete-generic-password", ..]) => {
                mac.keychain_item = false;
                self.passphrase = None;
            }
            ("/bin/sh", ["-c", script]) if *script == add_volume("disk3", true) => {
                assert!(mac.keychain_item && self.passphrase.is_some());
                mac.volume = Some(Volume {
                    device: "disk3s7".into(),
                    uuid: UUID.into(),
                    encrypted: true,
                    mount_point: Some("/nix".into()),
                    ..Volume::default()
                });
                mac.at_nix = Some(VOLUME.into());
                mac.fstab
                    .get_or_insert_default()
                    .push_str(&format!("{VOLUME_RECORD}{UUID}\n"));
            }
            ("/bin/sh", ["-c", script]) if script.contains(" unlockVolume ") => {
                // The fixed unlock command for exactly this volume, which
                // reads the passphrase from the keychain only to unlock.
                assert_eq!(*script, super::setup::unlock_command(UUID));
                assert!(script.contains(&format!(
                    "/usr/bin/security find-generic-password -a mise-pkg-nix \
                     -s dev.jdx.mise-pkg.nix-volume -w /Library/Keychains/System.keychain \
                     | /usr/sbin/diskutil apfs unlockVolume {UUID} -stdinpassphrase"
                )));
                assert!(mac.keychain_item && self.passphrase.is_some());
                mac.volume.as_mut().unwrap().locked = false;
            }
            ("/bin/rm", ["-f", path]) => fs::remove_file(at(path))?,
            ("/bin/mkdir", ["-p", path]) => fs::create_dir_all(at(path))?,
            _ => panic!("unexpected command {command}"),
        }
        Ok(())
    }
}

#[test]
fn macos_setup_and_teardown_run_to_completion() {
    let root = crate::temp::tempdir().unwrap();
    let host = std::cell::RefCell::new(mac_as(
        root.path(),
        uid(),
        MacHost {
            synthetic: Some("opt\tUsers/me/opt\n".into()),
            ..clean_mac()
        },
    ));
    let probe = || Ok(host.borrow().clone());
    let mut runner = FakeMac {
        host: &host,
        stitches: false,
        stitch_fails: false,
        volume_marker: None,
        passphrase: None,
    };
    // Without a reboot, setup stops once synthetic.conf names /nix.
    let setup = plan_for(Action::Setup, &host.borrow()).unwrap();
    let error = setup.run_with(&mut runner, probe).unwrap_err();
    assert_eq!(error.number, 3);
    let Status::Partial { reboot, .. } = status_for(&host.borrow()) else {
        panic!();
    };
    assert!(reboot);
    // After the reboot, running it again finishes, even though apfs.util
    // reports an error.
    runner.stitches = true;
    runner.stitch_fails = true;
    let setup = plan_for(Action::Setup, &host.borrow()).unwrap();
    assert!(setup.steps[1].done);
    setup.run_with(&mut runner, probe).unwrap();
    assert!(status_for(&host.borrow()).is_healthy());
    assert!(plan_for(Action::Setup, &host.borrow()).unwrap().is_done());

    let teardown = plan_for(Action::Teardown, &host.borrow()).unwrap();
    assert_eq!(teardown.pending().count(), 3);
    teardown.run_with(&mut runner, probe).unwrap();
    assert!(
        plan_for(Action::Teardown, &host.borrow())
            .unwrap()
            .is_done()
    );
    let mac = host.borrow().macos.clone().unwrap();
    assert_eq!(mac.synthetic.as_deref(), Some("opt\tUsers/me/opt\n"));
    assert_eq!(mac.fstab.as_deref(), Some(""));
    assert!(mac.volume.is_none());
}

#[test]
fn refuses_what_teardown_cannot_attribute() {
    let root = crate::temp::tempdir().unwrap();
    // A volume with mise-pkg's name but none of setup's evidence.
    let volume = mac(
        root.path(),
        MacHost {
            volume: Some(Volume::default()),
            ..clean_mac()
        },
    );
    let error = plan_for(Action::Teardown, &volume).unwrap_err();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    // An empty /nix that setup did not mark is left alone.
    fs::create_dir(root.path().join("nix")).unwrap();
    let plan = plan_for(Action::Teardown, &linux(root.path())).unwrap();
    assert!(plan.steps.is_empty());
    // A /nix that is a link is refused either way.
    fs::remove_dir(root.path().join("nix")).unwrap();
    let elsewhere = crate::temp::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), root.path().join("nix")).unwrap();
    for action in [Action::Setup, Action::Teardown] {
        let error = plan_for(action, &linux(root.path())).unwrap_err();
        assert!(matches!(error, Refusal::Unsafe { .. }), "{error:?}");
    }
    // So is a synthetic.conf that makes /nix a link.
    let clean = crate::temp::tempdir().unwrap();
    let linked = mac(
        clean.path(),
        MacHost {
            synthetic: Some("nix\tUsers/me/nix\n".into()),
            ..clean_mac()
        },
    );
    let error = plan_for(Action::Setup, &linked).unwrap_err();
    assert!(error.to_string().contains("link"), "{error}");
}

#[test]
fn an_unmounted_volume_is_checked_once_mounted() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    // Another user's store, not mounted, so its marker does not show.
    let host = std::cell::RefCell::new(mac_as(
        root.path(),
        uid(),
        MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            volume: Some(Volume {
                uuid: VOLUME_UUID.into(),
                ..Volume::default()
            }),
            ..clean_mac()
        },
    ));
    let probe = || Ok(host.borrow().clone());
    let mut runner = FakeMac {
        host: &host,
        stitches: true,
        stitch_fails: false,
        volume_marker: Some(uid().wrapping_add(1)),
        passphrase: None,
    };
    for action in [Action::Teardown, Action::Setup] {
        let plan = plan_for(action, &host.borrow()).unwrap();
        let error = plan.run_with(&mut runner, probe).unwrap_err();
        assert!(error.reason.contains("belongs to uid"), "{error}");
        // The volume is still there.
        assert!(host.borrow().macos.as_ref().unwrap().volume.is_some());
        let mut host = host.borrow_mut();
        host.macos.as_mut().unwrap().volume = Some(Volume {
            uuid: VOLUME_UUID.into(),
            ..Volume::default()
        });
        fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    }
}

#[test]
fn setup_refuses_links_that_root_would_follow() {
    let elsewhere = crate::temp::tempdir().unwrap();
    for path in [
        "nix/store",
        "nix/.mise-pkg-store",
        "nix/.metadata_never_index",
    ] {
        let root = crate::temp::tempdir().unwrap();
        fs::DirBuilder::new()
            .mode(0o755)
            .create(root.path().join("nix"))
            .unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join(path)).unwrap();
        let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
        assert!(matches!(error, Refusal::Unsafe { .. }), "{path}: {error:?}");
    }
    // Nor a marker owned by someone else, even with this user's contents.
    let root = store_root();
    let mut host = linux(root.path());
    host.superuser = uid().wrapping_add(1);
    host.uid = uid().wrapping_add(2);
    let marker = root.path().join("nix/.mise-pkg-store");
    fs::write(&marker, marker_text(host.uid)).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o664)).unwrap();
    let error = plan_for(Action::Setup, &host).unwrap_err();
    assert!(matches!(error, Refusal::Unsafe { .. }), "{error:?}");
}

#[test]
fn filevault_only_blocks_creating_a_volume() {
    let root = store_root();
    fs::write(root.path().join("nix/.metadata_never_index"), "").unwrap();
    let host = mac_as(
        root.path(),
        uid(),
        MacHost {
            filevault: Some(true),
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            volume: Some(Volume {
                device: "disk3s7".into(),
                uuid: VOLUME_UUID.into(),
                mount_point: Some("/nix".into()),
                ownership: true,
                indexing_off: true,
                ..Volume::default()
            }),
            at_nix: Some(VOLUME.into()),
            ..clean_mac()
        },
    );
    assert!(status_for(&host).is_healthy());
    // An encrypted volume whose passphrase is lost cannot be unlocked.
    let mut encrypted = host.macos.clone().unwrap();
    encrypted.volume.as_mut().unwrap().encrypted = true;
    let encrypted = mac_as(root.path(), uid(), encrypted);
    let error = plan_for(Action::Setup, &encrypted).unwrap_err().to_string();
    assert!(error.contains("not in the System keychain"), "{error}");
}

#[test]
fn a_step_that_reports_failure_after_its_work_counts_as_done() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    let mut runner = FakeRoot::new(root.path());
    runner.fail_after = Some("/bin/mkdir");
    plan.run_with(&mut runner, || Ok(host.clone())).unwrap();
    assert!(status_for(&host).is_healthy());
}

#[test]
fn steps_after_a_pending_mount_are_pending() {
    // The volume exists but is not mounted: /nix is the empty mount point,
    // whose owner and mode say nothing about the volume's root.
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    let host = mac_as(
        root.path(),
        uid(),
        MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            volume: Some(Volume {
                uuid: VOLUME_UUID.into(),
                ..Volume::default()
            }),
            ..clean_mac()
        },
    );
    let plan = plan_for(Action::Setup, &host).unwrap();
    let done: Vec<bool> = plan.steps.iter().map(|step| step.done).collect();
    assert_eq!(done[..4], [true; 4]);
    assert!(done[4..].iter().all(|done| !done), "{done:?}");
    let Status::Partial { pending, .. } = status_for(&host) else {
        panic!();
    };
    assert!(pending.iter().any(|step| step == "give /nix to root"));
}

#[test]
fn a_config_file_changed_since_approval_stops_the_run() {
    let root = crate::temp::tempdir().unwrap();
    let approved = mac(
        root.path(),
        MacHost {
            fstab: Some("UUID=1 /Volumes/data apfs rw\n".into()),
            ..clean_mac()
        },
    );
    let plan = plan_for(Action::Setup, &approved).unwrap();
    // Someone removed the final newline, so the approved append would now
    // join the last line.
    let mut now = approved.clone();
    now.macos.as_mut().unwrap().fstab = Some("UUID=1 /Volumes/data apfs rw".into());
    let mut runner = NoEffect(Vec::new());
    let error = plan.run_with(&mut runner, || Ok(now.clone())).unwrap_err();
    assert_eq!(error.number, 1);
    assert!(error.reason.contains("the command is now"), "{error}");
    assert!(runner.0.is_empty());
}

/// Runs the Linux commands, and after `after` also runs `undo`, as if
/// someone else changed the host in between.
struct Meddler<'a> {
    inner: FakeRoot,
    after: &'static str,
    undo: &'a dyn Fn(),
}

impl Runner for Meddler<'_> {
    fn run(&mut self, command: &RootCommand) -> io::Result<()> {
        let result = self.inner.run(command);
        if command.to_string().starts_with(self.after) {
            (self.undo)();
        }
        result
    }
}

#[test]
fn an_earlier_step_undone_during_the_run_stops_it() {
    let root = crate::temp::tempdir().unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    let nix = root.path().join("nix");
    let undo = || fs::set_permissions(&nix, fs::Permissions::from_mode(0o777)).unwrap();
    let mut runner = Meddler {
        inner: FakeRoot::new(root.path()),
        after: "/usr/bin/tee",
        undo: &undo,
    };
    let error = plan.run_with(&mut runner, || Ok(host.clone())).unwrap_err();
    assert!(error.reason.contains("make /nix read-only"), "{error}");
    // Nothing ran after the step that undid it. Which step stops depends on
    // the umask, which can leave the marker's mode right already.
    assert!(runner.inner.ran.last().unwrap().starts_with("/usr/bin/tee"));
}

#[test]
fn teardown_removes_a_marker_whose_mode_setup_did_not_fix_yet() {
    let root = store_root();
    let marker = root.path().join("nix/.mise-pkg-store");
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o664)).unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Teardown, &host).unwrap();
    plan.run_with(&mut FakeRoot::new(root.path()), || Ok(host.clone()))
        .unwrap();
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn a_volume_setup_cannot_attribute_is_refused() {
    let root = crate::temp::tempdir().unwrap();
    let host = mac(
        root.path(),
        MacHost {
            volume: Some(Volume {
                device: "disk3s7".into(),
                uuid: VOLUME_UUID.into(),
                ..Volume::default()
            }),
            ..clean_mac()
        },
    );
    assert!(plan_for(Action::Setup, &host).is_err());
    // Status names it, rather than reporting nothing set up.
    let Status::Refused(refusal) = status_for(&host) else {
        panic!("{:?}", status_for(&host));
    };
    assert!(refusal.to_string().contains(VOLUME), "{refusal}");
    assert!(plan_for(Action::Teardown, &host).is_err());
}

#[test]
fn an_unknown_filevault_state_blocks_only_creating_a_volume() {
    let root = crate::temp::tempdir().unwrap();
    let unknown = MacHost {
        filevault: None,
        ..clean_mac()
    };
    let error = plan_for(Action::Setup, &mac(root.path(), unknown.clone())).unwrap_err();
    assert!(error.to_string().contains("cannot tell"), "{error}");
    let existing = MacHost {
        fstab: Some(recorded_fstab()),
        volume: Some(Volume {
            device: "disk3s7".into(),
            uuid: VOLUME_UUID.into(),
            ..Volume::default()
        }),
        ..unknown
    };
    assert!(plan_for(Action::Setup, &mac(root.path(), existing)).is_ok());
}

#[test]
fn setup_refuses_a_store_it_cannot_inspect() {
    let root = crate::temp::tempdir().unwrap();
    let store = root.path().join("nix/store");
    fs::create_dir_all(store.join("object")).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o000)).unwrap();
    // Unreadable for a regular user; root reads it and finds an object.
    let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
}

#[test]
fn an_import_never_recreates_a_store_removed_since_it_was_opened() {
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    // As teardown would, between opening the store and importing.
    fs::remove_dir(store.path()).unwrap();
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    let archive = output_nar("#!/bin/sh\n");
    let size = archive.len() as u64;
    assert!(
        store
            .import_nar(BUILT, size, &hash(&archive), &[], &archive[..])
            .is_err()
    );
    assert!(!store.path().exists());
    // Nor imports into a store whose marker is gone, though it still exists.
    let root = store_root();
    let store = SystemStore::open_in(root.path()).unwrap();
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    assert!(
        store
            .import_nar(BUILT, size, &hash(&archive), &[], &archive[..])
            .is_err()
    );
    assert_eq!(fs::read_dir(store.path()).unwrap().count(), 0);
}

const UUID: &str = "0A1B2C3D-4E5F-4A6B-8C7D-9E0F1A2B3C4D";

#[test]
fn with_filevault_on_the_volume_is_encrypted_and_unlocked_at_boot() {
    let root = crate::temp::tempdir().unwrap();
    fs::create_dir_all(root.path().join("Library/LaunchDaemons")).unwrap();
    let host = std::cell::RefCell::new(mac_as(
        root.path(),
        uid(),
        MacHost {
            filevault: Some(true),
            ..clean_mac()
        },
    ));
    let probe = || Ok(host.borrow().clone());
    let mut runner = FakeMac {
        host: &host,
        stitches: true,
        stitch_fails: false,
        volume_marker: None,
        passphrase: None,
    };
    let setup = plan_for(Action::Setup, &host.borrow()).unwrap();
    assert!(
        setup
            .notes
            .iter()
            .any(|note| note.contains("any administrator"))
    );
    setup.run_with(&mut runner, probe).unwrap();
    let status = status_for(&host.borrow());
    assert!(status.is_healthy(), "{status}");
    // The passphrase is in no plan, command or message.
    let secret = runner.passphrase.clone().unwrap();
    assert!(!format!("{setup:?}").contains(&secret));
    assert!(!commands(&setup).concat().contains(&secret));
    // The daemon unlocks exactly this volume with a fixed command.
    let plist_path = root.path().join(&DAEMON_PLIST[1..]);
    let plist = fs::read_to_string(&plist_path).unwrap();
    assert_eq!(plist, super::setup::daemon_plist(UUID));
    assert!(plist.contains(&format!("unlockVolume {UUID} -stdinpassphrase")));
    assert!(!plist.contains(&secret));

    // A boot at which the daemon did not run leaves the volume locked.
    {
        let mut host = host.borrow_mut();
        let mac = host.macos.as_mut().unwrap();
        let volume = mac.volume.as_mut().unwrap();
        volume.locked = true;
        volume.mount_point = None;
        mac.at_nix = None;
    }
    assert!(matches!(status_for(&host.borrow()), Status::Locked));
    let again = plan_for(Action::Setup, &host.borrow()).unwrap();
    let store_step = again
        .steps
        .iter()
        .find(|step| step.check_is_keychain())
        .unwrap();
    assert!(store_step.done, "the stored passphrase is reused");
    again.run_with(&mut runner, probe).unwrap();
    assert!(status_for(&host.borrow()).is_healthy());
    assert_eq!(runner.passphrase.as_deref(), Some(secret.as_str()));

    // A daemon plist that someone but root could change is broken.
    fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o664)).unwrap();
    let status = status_for(&host.borrow());
    assert!(matches!(status, Status::Broken(_)), "{status}");
    assert!(status.to_string().contains("unlock daemon"), "{status}");
    // One setup has not made readable yet is an unfinished step.
    fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o600)).unwrap();
    let status = status_for(&host.borrow());
    assert!(matches!(status, Status::Partial { .. }), "{status}");
    fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o644)).unwrap();

    let teardown = plan_for(Action::Teardown, &host.borrow()).unwrap();
    teardown.run_with(&mut runner, probe).unwrap();
    let host = host.borrow();
    let mac = host.macos.as_ref().unwrap();
    assert!(mac.volume.is_none() && !mac.keychain_item);
    assert!(!plist_path.exists());
    assert!(plan_for(Action::Teardown, &host).unwrap().is_done());
}

#[test]
fn the_unlock_daemon_takes_only_a_volume_uuid() {
    let root = crate::temp::tempdir().unwrap();
    fs::create_dir_all(root.path().join("nix")).unwrap();
    let host = |uuid: &str| {
        mac(
            root.path(),
            MacHost {
                fstab: Some(format!("{FSTAB_LINE}\n{VOLUME_RECORD}{uuid}\n")),
                synthetic: Some("nix\n".into()),
                keychain_item: true,
                volume: Some(Volume {
                    device: "disk3s7".into(),
                    uuid: uuid.into(),
                    encrypted: true,
                    locked: true,
                    ..Volume::default()
                }),
                ..clean_mac()
            },
        )
    };
    // Something that is not a UUID is never attributed, so it never reaches
    // a command, even with a record that matches it.
    let error = plan_for(Action::Setup, &host("x; touch /tmp/pwned")).unwrap_err();
    assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    // A UUID is filled in only when the step runs.
    let plan = plan_for(Action::Setup, &host(UUID)).unwrap();
    let mut runner = NoEffect(Vec::new());
    assert!(plan.run_with(&mut runner, || Ok(host(UUID))).is_err());
    assert_eq!(runner.0.len(), 1);
    assert!(
        runner.0[0].contains(&format!("unlockVolume {UUID} ")),
        "{}",
        runner.0[0]
    );
}

const VOLUME_UUID: &str = "47C57E14-2692-4D8F-9A8D-B8D0D5EE8B0B";

/// fstab as setup leaves it once it has made the volume.
fn recorded_fstab() -> String {
    format!("{FSTAB_LINE}\n{VOLUME_RECORD}{VOLUME_UUID}\n")
}

fn add_nix() -> String {
    RootCommand::new("/bin/sh", &["-c", ADD_NIX]).to_string()
}

/// The synthetic.conf step, run by a real shell against copies of the files.
#[test]
fn adding_nix_records_only_an_edit_it_made() {
    let run = |synthetic: Option<&str>, fstab: &str| {
        let dir = crate::temp::tempdir().unwrap();
        let (syn, tab) = (dir.path().join("synthetic.conf"), dir.path().join("fstab"));
        if let Some(text) = synthetic {
            fs::write(&syn, text).unwrap();
        }
        fs::write(&tab, fstab).unwrap();
        let (syn, tab) = (syn.display(), tab.display());
        let mut script = ADD_NIX.to_owned();
        for (from, to) in [
            // Quoted, so that a temporary path with spaces stays one word.
            ("' /etc/synthetic.conf", format!("' '{syn}'")),
            ("nl /etc/synthetic.conf", format!("nl '{syn}'")),
            (">> /etc/synthetic.conf", format!(">> '{syn}'")),
            ("nl /etc/fstab", format!("nl '{tab}'")),
            (">> /etc/fstab", format!(">> '{tab}'")),
        ] {
            assert!(script.contains(from), "{from}");
            script = script.replace(from, &to);
        }
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .status()
            .unwrap();
        assert!(status.success());
        let files = dir.path();
        (
            fs::read_to_string(files.join("synthetic.conf")).unwrap_or_default(),
            fs::read_to_string(files.join("fstab")).unwrap(),
        )
    };
    let line = format!("{FSTAB_LINE}\n");
    let noted = format!("{FSTAB_LINE}\n{FSTAB_NOTE}\n");
    assert_eq!(run(None, &line), ("nix\n".into(), noted.clone()));
    assert_eq!(
        run(Some("opt\tUsers/me/opt"), FSTAB_LINE),
        ("opt\tUsers/me/opt\nnix\n".into(), noted.clone())
    );
    // Someone else's nix line gets no note.
    assert_eq!(run(Some("nix \n"), &line), ("nix \n".into(), line.clone()));
}

#[test]
fn a_step_shown_as_done_that_is_undone_stops_the_run() {
    let root = store_root();
    let store = root.path().join("nix/store");
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    let host = linux(root.path());
    let plan = plan_for(Action::Setup, &host).unwrap();
    assert_eq!(pending(&plan), ["/bin/chmod 0700 /nix/store"]);
    // The marker, shown as done, disappears before the run.
    fs::remove_file(root.path().join("nix/.mise-pkg-store")).unwrap();
    let mut runner = NoEffect(Vec::new());
    let error = plan.run_with(&mut runner, || Ok(host.clone())).unwrap_err();
    assert!(error.reason.contains("shown as done"), "{error}");
    assert!(runner.0.is_empty());
}

#[test]
fn an_empty_mount_point_left_by_teardown_is_nothing_set_up() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    let host = mac(root.path(), clean_mac());
    assert!(matches!(status_for(&host), Status::Absent));
}

#[test]
fn a_same_named_volume_without_setup_record_is_never_adopted() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    // Setup wrote its fstab entry, then someone else's volume appeared under
    // the same name before setup created one.
    let foreign = Volume {
        device: "disk3s9".into(),
        uuid: "11111111-2222-3333-4444-555555555555".into(),
        ..Volume::default()
    };
    let host = mac(
        root.path(),
        MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(recorded_fstab()),
            volume: Some(foreign.clone()),
            ..clean_mac()
        },
    );
    for action in [Action::Setup, Action::Teardown] {
        let error = plan_for(action, &host).unwrap_err();
        assert!(matches!(error, Refusal::NotOurs { .. }), "{error:?}");
    }
    assert!(matches!(status_for(&host), Status::Refused(_)));
    // The same with only the fstab entry and no record at all.
    let host = mac(
        root.path(),
        MacHost {
            synthetic: Some("nix\n".into()),
            fstab: Some(format!("{FSTAB_LINE}\n")),
            volume: Some(foreign),
            ..clean_mac()
        },
    );
    assert!(plan_for(Action::Teardown, &host).is_err());
}

#[test]
fn an_empty_mount_point_with_filevault_on_is_nothing_set_up() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    for filevault in [Some(true), None] {
        let host = mac(
            root.path(),
            MacHost {
                filevault,
                ..clean_mac()
            },
        );
        assert!(matches!(status_for(&host), Status::Absent));
    }
}

/// The daemon's command, run by a real shell against stand-ins for
/// diskutil, plutil and security.
#[test]
fn the_unlock_command_retries_and_succeeds_only_when_unlocked() {
    // `states` lists what `Locked` reads as on each inspection: `true`,
    // `false`, or `fail` for an inspection that fails.
    let run = |states: &[&str]| {
        let dir = crate::temp::tempdir().unwrap();
        let d = dir.path().display().to_string();
        fs::write(dir.path().join("states"), states.join("\n") + "\n").unwrap();
        let stub = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        // `info` takes the next state, and the last one repeats.
        stub(
            "diskutil",
            &format!(
                "D='{d}'; case $1 in info) s=$(head -n 1 \"$D/states\"); \
                 n=$(wc -l < \"$D/states\"); [ \"$n\" -gt 1 ] && sed -i.bak 1d \"$D/states\"; \
                 echo \"$s\";; apfs) cat > \"$D/passphrase\"; echo unlocked >> \"$D/log\"; \
                 echo false > \"$D/states\";; esac"
            ),
        );
        stub("plutil", "read s; [ \"$s\" = fail ] && exit 1; echo \"$s\"");
        stub("security", "echo secret");
        let script = super::setup::unlock_command(UUID)
            .replace("/usr/sbin/diskutil", &format!("'{d}/diskutil'"))
            .replace("/usr/bin/plutil", &format!("'{d}/plutil'"))
            .replace("/usr/bin/security", &format!("'{d}/security'"))
            .replace("sleep 2", "sleep 0");
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .status()
            .unwrap();
        let unlocks = fs::read_to_string(dir.path().join("log"))
            .unwrap_or_default()
            .lines()
            .count();
        let passphrase = fs::read_to_string(dir.path().join("passphrase")).unwrap_or_default();
        (status.success(), unlocks, passphrase)
    };
    // Already unlocked: nothing to do, and the passphrase is not read.
    assert_eq!(run(&["false"]), (true, 0, String::new()));
    assert_eq!(run(&["true"]), (true, 1, "secret\n".into()));
    // Early in a boot the volume may not be inspectable yet.
    assert_eq!(run(&["fail", "fail", "true"]), (true, 1, "secret\n".into()));
    // An inspection that never works fails, rather than passing as unlocked.
    assert_eq!(run(&["fail"]), (false, 0, String::new()));
}

#[test]
fn a_nix_daemon_beside_an_empty_mount_point_is_still_refused() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    let daemons = root.path().join("Library/LaunchDaemons");
    fs::create_dir_all(&daemons).unwrap();
    fs::write(daemons.join("org.nixos.nix-daemon.plist"), "").unwrap();
    let host = mac(root.path(), clean_mac());
    assert!(matches!(
        status_for(&host),
        Status::Refused(Refusal::NixInstallation { .. })
    ));
}

/// The command that creates the volume, run by a real shell against
/// stand-ins for diskutil and plutil and a copy of fstab.
#[test]
fn the_volume_record_goes_on_its_own_line() {
    let dir = crate::temp::tempdir().unwrap();
    let d = dir.path().display().to_string();
    let stub = |name: &str, body: &str| {
        let path = dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    stub("diskutil", "exit 0");
    stub("plutil", &format!("echo {VOLUME_UUID}"));
    let fstab = dir.path().join("fstab");
    // Someone left fstab without a final newline.
    fs::write(&fstab, format!("{FSTAB_LINE}\nUUID=1 /other apfs rw")).unwrap();
    let script = add_volume("disk3", false)
        .replace("/usr/sbin/diskutil", &format!("'{d}/diskutil'"))
        .replace("/usr/bin/plutil", &format!("'{d}/plutil'"))
        .replace("/etc/fstab", &format!("'{d}/fstab'"));
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", &script])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(&fstab).unwrap(),
        format!("{FSTAB_LINE}\nUUID=1 /other apfs rw\n{VOLUME_RECORD}{VOLUME_UUID}\n")
    );
}

#[test]
fn a_store_set_up_before_its_state_directory_needs_only_that() {
    let root = store_root();
    let state = root.path().join("nix/.mise-pkg-state-store");
    fs::remove_dir(&state).unwrap();
    let host = linux(root.path());
    // The store is still usable: without fingerprints every reuse hashes
    // in full.
    assert!(SystemStore::open_in(root.path()).is_ok());
    let Status::Partial { pending, .. } = status_for(&host) else {
        panic!("{}", status_for(&host));
    };
    assert_eq!(pending.len(), 3, "{pending:?}");
    let plan = plan_for(Action::Setup, &host).unwrap();
    let mut runner = FakeRoot::new(root.path());
    plan.run_with(&mut runner, || Ok(host.clone())).unwrap();
    assert_eq!(
        runner.ran,
        [
            "/bin/mkdir -p /nix/.mise-pkg-state-store",
            "/bin/chmod 0700 /nix/.mise-pkg-state-store",
        ]
    );
    assert!(status_for(&host).is_healthy());

    // One that others can read is not set up.
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(status_for(&host), Status::Partial { .. }));
}

#[test]
fn setup_never_follows_a_linked_state_directory() {
    let root = crate::temp::tempdir().unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.path().join("nix"))
        .unwrap();
    let elsewhere = crate::temp::tempdir().unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path(),
        root.path().join("nix/.mise-pkg-state-store"),
    )
    .unwrap();
    let error = plan_for(Action::Setup, &linux(root.path())).unwrap_err();
    assert!(matches!(error, Refusal::Unsafe { .. }), "{error:?}");
}

#[test]
fn an_unmarked_nix_with_only_a_store_and_its_state_is_set_up() {
    let root = crate::temp::tempdir().unwrap();
    for dir in ["nix", "nix/store", "nix/.mise-pkg-state-store"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join(dir))
            .unwrap();
    }
    assert!(plan_for(Action::Setup, &linux(root.path())).is_ok());
    fs::write(root.path().join("nix/other"), "").unwrap();
    assert!(plan_for(Action::Setup, &linux(root.path())).is_err());
}

#[test]
fn the_daemon_plist_is_valid_xml_for_its_command() {
    let plist = super::setup::daemon_plist(UUID);
    let command = super::setup::unlock_command(UUID);
    assert!(command.contains("&&"));
    // Every `&` in the plist starts an entity.
    for (at, _) in plist.match_indices('&') {
        let rest = &plist[at..];
        assert!(
            ["&amp;", "&lt;", "&gt;"]
                .iter()
                .any(|e| rest.starts_with(e)),
            "{rest}"
        );
    }
    let escaped = command
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    assert!(plist.contains(&format!("<string>{escaped}</string>")));
    // Where plutil exists, it reads the command back exactly.
    if Path::new("/usr/bin/plutil").exists() {
        let dir = crate::temp::tempdir().unwrap();
        let path = dir.path().join("daemon.plist");
        fs::write(&path, &plist).unwrap();
        let lint = std::process::Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .status()
            .unwrap();
        assert!(lint.success());
        let read = std::process::Command::new("/usr/bin/plutil")
            .args(["-extract", "ProgramArguments.2", "raw"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(read.stdout).unwrap().trim_end(), command);
    }
}
