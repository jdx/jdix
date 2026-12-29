use super::*;
use crate::test_support::{TempDir, temp_dir};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const OUT: &str = "cccccccccccccccccccccccccccccccc-out";
const OTHER: &str = "dddddddddddddddddddddddddddddddd-other";
const SIGNED: &str = "ffffffffffffffffffffffffffffffff-signed";

/// A system store set up for this user under a temporary root, as
/// `mise-pkg store system setup` lays it out, and a builds directory.
struct Fixture {
    _dir: Option<TempDir>,
    _builds: Option<TempDir>,
    root: PathBuf,
    builds: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = temp_dir();
        let nix = dir.path().join("nix");
        fs::DirBuilder::new().mode(0o755).create(&nix).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let marker = nix.join(".mise-pkg-store");
        fs::write(&marker, format!("mise-pkg-store v1\nuid {uid}\n")).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        for dir in ["store", ".mise-pkg-state-store"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(nix.join(dir))
                .unwrap();
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.path().join("builds"))
            .unwrap();
        let mut fixture = Self::reopen(dir.path());
        fixture._dir = Some(dir);
        fixture
    }

    /// A fixture whose builds directory is on another file system than its
    /// store, if `/dev/shm` is one.
    fn across_devices() -> Option<Self> {
        let mut fixture = Self::new();
        let builds = TempDir::from(tempfile::tempdir_in("/dev/shm").ok()?);
        let device = |path: &Path| fs::metadata(path).unwrap().dev();
        if device(builds.path()) == device(&fixture.store) {
            return None;
        }
        fixture.builds = builds.path().to_owned();
        fixture._builds = Some(builds);
        Some(fixture)
    }

    /// The fixture another process set up at `root`.
    fn reopen(root: &Path) -> Self {
        Self {
            _dir: None,
            _builds: None,
            root: root.to_owned(),
            builds: root.join("builds"),
            store: root.join("nix/store"),
        }
    }

    fn open(&self) -> io::Result<SystemStore> {
        SystemStore::open_in(&self.root).map_err(io::Error::from)
    }

    fn claims(&self) -> usize {
        let claims = self.root.join("nix/.mise-pkg-state-store/claims-v1");
        fs::read_dir(claims).map_or(0, Iterator::count)
    }

    fn claim(&self, name: &str) -> io::Result<Claim> {
        self.open()?.claim(&format!("{STORE}{name}"))
    }

    /// A plan whose builder is the host's `/bin/sh` running `script`, with
    /// `$out` in this store and nothing to mount.
    fn plan(&self, script: &str) -> StorePlan {
        let env = [
            ("out".to_owned(), self.store.join(OUT).display().to_string()),
            ("NIX_BUILD_TOP".to_owned(), "/build".to_owned()),
            ("TMPDIR".to_owned(), "/build/tmp".to_owned()),
            ("HOME".to_owned(), "/homeless-shelter".to_owned()),
            ("NOT_A_PATH".to_owned(), "/build".to_owned()),
        ]
        .into();
        StorePlan {
            id: "fixture".into(),
            directory: self.builds.join("fixture"),
            outputs: BTreeMap::from([("out".to_owned(), OUT.to_owned())]),
            builder: "/bin/sh".into(),
            linux32: false,
            args: vec!["-c".into(), script.into()],
            env,
            build_files: vec![("attrs".into(), "text".into())],
            graphs: None,
            build_paths: BTreeSet::from(["NIX_BUILD_TOP".into(), "TMPDIR".into()]),
            checks: Default::default(),
            closure: Default::default(),
            sandbox_paths: Vec::new(),
            derived: Default::default(),
            kept: Default::default(),
            kept_closure: Default::default(),
            configd: false,
            pin: None,
            host_variables: Vec::new(),
            go: None,
            downloader: None,
            channel: None,
            network: None,
        }
    }

    fn build(&self, script: &str) -> Result<Built, BuildError> {
        self.plan(script).execute_unsandboxed_in(&|| self.open())
    }
}

/// Only the program that starts the builder differs for i686-linux.
#[test]
fn an_i686_plan_sets_the_personality_before_its_builder() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan("two words");
    let native = plan.host_command(&fixture.builds, &[]).unwrap();
    plan.linux32 = true;
    let wrapped = plan.host_command(&fixture.builds, &[]).unwrap();
    assert_eq!(native.get_program(), "/bin/sh");
    assert_eq!(wrapped.get_program(), crate::sandbox::setarch());
    let mut args = wrapped.get_args();
    assert_eq!(args.next().unwrap(), "i686");
    assert_eq!(args.next().unwrap(), "/bin/sh");
    assert!(args.eq(native.get_args()));
    assert!(wrapped.get_envs().eq(native.get_envs()));
}

/// Without util-linux the build stops before it takes anything.
#[cfg(target_arch = "x86_64")]
#[test]
fn an_i686_builder_sees_an_i686_machine() {
    for (linux32, machine) in [(false, "x86_64\n"), (true, "i686\n")] {
        let fixture = Fixture::new();
        let mut plan = fixture.plan(r#"uname -m > "$out""#);
        plan.linux32 = linux32;
        let built = plan.execute_unsandboxed_in(&|| fixture.open());
        if linux32 && !Path::new(crate::sandbox::setarch()).exists() {
            let error = built.err().unwrap().to_string();
            assert!(error.contains(crate::sandbox::setarch()), "{error}");
            assert!(!fixture.builds.join("fixture").exists());
            continue;
        }
        let built = built.unwrap();
        let text = fs::read_to_string(&built.outputs["out"].object.path).unwrap();
        assert_eq!(text, machine);
    }
}

#[test]
fn builds_on_the_host_and_holds_the_output_out_of_the_store() {
    let fixture = Fixture::new();
    let script = r#"mkdir -p "$out" && env > "$out/env" && pwd > "$out/pwd" && cat attrs > "$out/attrs" && ls /proc/self/fd > "$out/fds""#;
    let built = fixture.build(script).unwrap();
    let output = &built.outputs["out"];
    let path = fixture.builds.join("fixture").join(OUT);
    assert_eq!(output.object.path, path);
    assert_eq!(built.nar_hashes["out"], output.object.nar_hash);
    // The store path stays absent until realization imports the output,
    // and no claim is left.
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
    // Only the derivation's environment, with /build replaced where the
    // derivation said so, and the build files in the build directory.
    let build = fixture.builds.join("fixture/build");
    let env = fs::read_to_string(path.join("env")).unwrap();
    for line in [
        format!("NIX_BUILD_TOP={}", build.display()),
        format!("TMPDIR={}/tmp", build.display()),
        "HOME=/homeless-shelter".into(),
        "NOT_A_PATH=/build".into(),
    ] {
        assert!(env.lines().any(|l| l == line), "{line} in {env}");
    }
    let inherited: Vec<&str> = env
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k))
        .filter(|k| {
            ![
                "out",
                "NIX_BUILD_TOP",
                "TMPDIR",
                "HOME",
                "NOT_A_PATH",
                "PWD",
                "SHLVL",
                "_",
            ]
            .contains(k)
        })
        .collect();
    assert!(inherited.is_empty(), "{inherited:?}");
    assert_eq!(
        fs::read_to_string(path.join("pwd")).unwrap().trim(),
        build.display().to_string()
    );
    assert_eq!(fs::read_to_string(path.join("attrs")).unwrap(), "text");
    // The builder gets its standard streams, the build directory's lock at 3
    // and the claim's at 4. `ls` also lists the descriptor it reads
    // /proc/self/fd through.
    let fds: BTreeSet<u32> = fs::read_to_string(path.join("fds"))
        .unwrap()
        .lines()
        .map(|fd| fd.parse().unwrap())
        .collect();
    assert!(fds.is_superset(&BTreeSet::from([0, 1, 2, 3, 4])), "{fds:?}");
    assert!(fds.len() <= 6, "{fds:?}");
    // The private build directory itself is gone.
    assert!(!build.exists());
}

#[test]
fn a_failed_build_removes_what_it_wrote_to_the_store() {
    let fixture = Fixture::new();
    let error = fixture
        .build(r#"mkdir -p "$out/partial" && exit 3"#)
        .unwrap_err();
    assert!(matches!(error, BuildError::Failed(_)), "{error}");
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert!(!fixture.builds.join("fixture").exists());
    assert_eq!(fixture.claims(), 0);
    // A builder that exits without its output fails as well.
    let error = fixture.build("true").unwrap_err();
    assert!(matches!(error, BuildError::Output(_)), "{error}");
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn a_store_that_changed_during_the_build_is_not_trusted() {
    let fixture = Fixture::new();
    let opened = std::cell::Cell::new(0);
    let open = || {
        opened.set(opened.get() + 1);
        if opened.get() > 1 {
            Err(io::Error::other("no longer the system store"))
        } else {
            fixture.open()
        }
    };
    let result = fixture
        .plan(r#"mkdir -p "$out""#)
        .execute_unsandboxed_in(&open);
    assert!(result.is_err());
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn existing_store_paths_and_live_claims_are_left_alone() {
    let fixture = Fixture::new();
    // An object that is already there is never replaced or removed.
    fs::create_dir(fixture.store.join(OUT)).unwrap();
    fs::write(fixture.store.join(OUT).join("kept"), "valid").unwrap();
    let error = fixture.build(r#"rm -rf "$out""#).unwrap_err();
    assert!(
        error.to_string().contains("in the store already"),
        "{error}"
    );
    assert!(fixture.store.join(OUT).join("kept").exists());
    assert!(!fixture.builds.join("fixture").exists());
    assert_eq!(fixture.claims(), 0);
    fs::remove_dir_all(fixture.store.join(OUT)).unwrap();
    // Another build that holds the claim keeps it, with what it wrote.
    let held = fixture.claim(OUT).unwrap();
    fs::create_dir(fixture.store.join(OUT)).unwrap();
    let error = fixture.build(r#"rm -rf "$out""#).unwrap_err();
    assert!(error.to_string().contains("is claimed"), "{error}");
    assert!(fixture.store.join(OUT).exists());
    held.release().unwrap();
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    // So does another build of this plan in the same builds directory.
    fs::create_dir(fixture.builds.join("fixture")).unwrap();
    let error = fixture.build(r#"mkdir "$out""#).unwrap_err();
    assert!(matches!(error, BuildError::Occupied(_)), "{error}");
    assert!(fixture.builds.join("fixture").exists());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn outputs_that_are_already_valid_are_refused() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan("true");
    plan.kept.insert("out".into());
    let error = plan.execute_unsandboxed_in(&|| fixture.open()).unwrap_err();
    assert!(matches!(error, Unsupported(_)), "{error}");
    assert!(!fixture.builds.join("fixture").exists());
    assert_eq!(fixture.claims(), 0);
}

/// Kills its process, or with a pid its process group, when dropped, so a
/// failed assertion leaves nothing running.
struct Kill(Option<std::process::Child>, Option<Pid>);

impl Drop for Kill {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(group) = self.1 {
            let _ = rustix::process::kill_process_group(group, Signal::KILL);
        }
    }
}

/// Set in the copy of this test binary that plays mise, to the fixture's root.
const KILLED_ROOT: &str = "MISE_PKG_TEST_UNSANDBOXED_ROOT";

/// mise is killed mid-build. Its builder keeps running and keeps the claim
/// live, so no sweep removes what it is writing and no second build claims
/// the path. Once the builder is gone, the next claim's sweep removes it.
#[test]
fn a_killed_build_keeps_its_claim_while_the_builder_runs() {
    let script = r#"mkdir -p "$out" && echo $$ > "$out/pid.tmp" && mv "$out/pid.tmp" "$out/pid"
        while :; do date >> "$out/log"; sleep 0.05; done"#;
    if let Some(root) = std::env::var_os(KILLED_ROOT) {
        // The copy that plays mise: build until killed.
        let result = Fixture::reopen(Path::new(&root)).build(script);
        panic!("the build returned: {:?}", result.err());
    }
    let fixture = Fixture::new();
    let test = module_path!().split_once("::").unwrap().1;
    let mise = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("{test}::a_killed_build_keeps_its_claim_while_the_builder_runs"),
            "--exact",
            "--test-threads=1",
        ])
        .env(KILLED_ROOT, &fixture.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = Kill(Some(mise), None);
    let pid_file = fixture.store.join(OUT).join("pid");
    let started = Instant::now();
    while !pid_file.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the builder never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let builder = fs::read_to_string(&pid_file).unwrap();
    let builder = Pid::from_raw(builder.trim().parse().unwrap()).unwrap();
    guard.1 = Some(builder);
    // Kill mise as the OOM killer would: no unwinding, no cleanup.
    let mut mise = guard.0.take().unwrap();
    mise.kill().unwrap();
    mise.wait().unwrap();
    assert!(rustix::process::test_kill_process(builder).is_ok());
    // Another claim sweeps, but the builder's descriptor keeps this claim
    // live: the partial output stays, and the path can't be claimed again.
    let log = fixture.store.join(OUT).join("log");
    fixture.claim(OTHER).unwrap().release().unwrap();
    assert!(log.exists());
    let error = fixture.claim(OUT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    let before = fs::metadata(&log).unwrap().len();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        fs::metadata(&log).unwrap().len() > before,
        "the builder stopped"
    );
    // Once every builder process is gone, the next sweep removes its work.
    drop(guard);
    let started = Instant::now();
    let claim = loop {
        match fixture.claim(OUT) {
            Ok(claim) => break claim,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "the builder's claim outlived it"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("{error}"),
        }
    };
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    claim.release().unwrap();
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn outputs_move_across_file_systems_by_copy() {
    let Some(fixture) = Fixture::across_devices() else {
        eprintln!("skipping: /dev/shm is not another file system");
        return;
    };
    // Files and directories the builder left unreadable to their owner,
    // and a link, which stays a link.
    let script = r#"mkdir -p "$out/bin" "$out/hidden"
printf '#!/bin/sh\n' > "$out/bin/tool" && chmod 755 "$out/bin/tool"
printf '#!/bin/sh\n' > "$out/bin/exec-only" && chmod 111 "$out/bin/exec-only"
echo data > "$out/hidden/data" && chmod 000 "$out/hidden/data" && chmod 111 "$out/hidden"
ln -s bin/tool "$out/lib"
chmod 555 "$out""#;
    let built = fixture.build(script).unwrap();
    let target = &built.outputs["out"].object.path;
    assert_eq!(fs::read(target.join("hidden/data")).unwrap(), b"data\n");
    assert_eq!(
        fs::read(target.join("bin/exec-only")).unwrap(),
        b"#!/bin/sh\n"
    );
    assert_eq!(
        fs::read_link(target.join("lib")).unwrap(),
        Path::new("bin/tool")
    );
    for (path, expected) in [
        (".", 0o555),
        ("bin", 0o555),
        ("hidden", 0o555),
        ("bin/tool", 0o555),
        ("bin/exec-only", 0o555),
        ("hidden/data", 0o444),
    ] {
        let mode = fs::metadata(target.join(path)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o7777, expected, "{path}");
    }
    // Copied out under the claim, which then removed it from the store.
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
    let staged: Vec<_> = fs::read_dir(fixture.builds.join("fixture"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".mise-pkg-copy-"))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
}

/// The copy to another file system included.
#[test]
fn links_nixos_makes_are_kept_and_other_outside_links_refused() {
    for fixture in [Some(Fixture::new()), Fixture::across_devices()] {
        let Some(fixture) = fixture else { continue };
        let built = fixture
            .build(
                r#"mkdir "$out" && ln -s /dev/null "$out/getty.service"
ln -s /proc/mounts "$out/mtab" && ln -s /etc/zoneinfo/UTC "$out/localtime"
ln -s /etc/fonts/fonts.conf "$out/fonts.conf" && ln -s /var/lib/cups "$out/cups"
ln -s /run/systemd/resolve/stub-resolv.conf "$out/resolv.conf"
ln -s /run/systemd/resolve/resolv.conf "$out/dnsmasq-resolv.conf"
ln -s /run/opengl-driver/share/egl/egl_external_platform.d/ "$out/egl"
ln -s /etc/environment "$out/environment"
mkdir -p "$out/lib/environment.d"
ln -s ../../../../../etc/environment "$out/lib/environment.d/99-environment.conf""#,
            )
            .unwrap();
        let output = &built.outputs["out"];
        for (name, target) in [
            ("getty.service", "/dev/null"),
            ("mtab", "/proc/mounts"),
            ("localtime", "/etc/zoneinfo/UTC"),
            ("fonts.conf", "/etc/fonts/fonts.conf"),
            ("cups", "/var/lib/cups"),
            ("resolv.conf", "/run/systemd/resolve/stub-resolv.conf"),
            ("dnsmasq-resolv.conf", "/run/systemd/resolve/resolv.conf"),
            (
                "egl",
                "/run/opengl-driver/share/egl/egl_external_platform.d/",
            ),
            ("environment", "/etc/environment"),
            (
                "lib/environment.d/99-environment.conf",
                "../../../../../etc/environment",
            ),
        ] {
            let kept = fs::read_link(output.object.path.join(name)).unwrap();
            assert_eq!(kept.as_os_str(), target);
        }
        assert!(output.object.references.is_empty());
    }
    for script in [
        r#"mkdir "$out" && ln -s /dev//null "$out/getty.service""#,
        r#"mkdir "$out" && ln -s /etc/passwd "$out/getty.service""#,
        r#"ln -s /dev/null "$out""#,
        r#"ln -s /proc/mounts "$out""#,
        r#"ln -s /var/lib/cups "$out""#,
        r#"ln -s /etc/environment "$out""#,
        r#"ln -s ../../etc/environment "$out""#,
        r#"mkdir "$out" && ln -s ../../../../etc/environment "$out/environment""#,
        r#"mkdir "$out" && ln -s /var/lib/cups/ "$out/cups""#,
        r#"mkdir "$out" && ln -s /run/opengl-driver/share/egl/egl_external_platform.d "$out/egl""#,
    ] {
        let error = Fixture::new().build(script).err().unwrap();
        assert!(matches!(error, BuildError::Output(_)), "{script}: {error}");
    }
}

fn soon() -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(10))
}

/// Whether `pid` is gone or a zombie, which can't write: not if only its
/// main thread has exited, which shows the same state.
fn dead(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
        let fields: Vec<_> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        matches!(fields[0], "Z" | "X") && fields[17].parse::<u32>().unwrap() <= 1
    })
}

#[test]
fn nothing_the_builder_started_outlives_the_build() {
    let setsid = Path::new("/usr/bin/setsid");
    if !setsid.exists() {
        eprintln!("skipping: no {}", setsid.display());
        return;
    }
    let fixture = Fixture::new();
    let pids = fixture.root.join("pids");
    // One process stays in the builder's group; the other leaves it with
    // setsid, keeping the claim's descriptor.
    let script = r#"sleep 60 & echo $! >> "$PIDS"
/usr/bin/setsid sleep 60 & echo $! >> "$PIDS"
mkdir -p "$out" && echo done > "$out/x""#;
    let mut plan = fixture.plan(script);
    plan.env.insert("PIDS".into(), pids.display().to_string());
    plan.execute_unsandboxed_in(&|| fixture.open()).unwrap();
    let pids: Vec<u32> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    for pid in pids {
        assert!(dead(pid), "{pid} still runs after the build");
    }
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn killed_descendants_are_reaped() {
    let setsid = Path::new("/usr/bin/setsid");
    if !setsid.exists() {
        eprintln!("skipping: no {}", setsid.display());
        return;
    }
    let fixture = Fixture::new();
    let pids = fixture.root.join("pids");
    // A process that leaves the session, keeping the claim's descriptor,
    // with a child of its own. Killed while its parent still runs, the
    // child is not this process's yet; it is adopted once the parent dies,
    // and must not stay a zombie.
    let script = r#"/usr/bin/setsid sh -c 'echo $$ >> "$PIDS"; sleep 60 & echo $! >> "$PIDS"; wait' &
while [ "$(wc -l < "$PIDS" 2>/dev/null || echo 0)" -lt 2 ]; do sleep 0.01; done
mkdir -p "$out" && echo done > "$out/x""#;
    let mut plan = fixture.plan(script);
    plan.env.insert("PIDS".into(), pids.display().to_string());
    plan.execute_unsandboxed_in(&|| fixture.open()).unwrap();
    let pids: Vec<u32> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    for pid in pids {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
        assert!(stat.is_err(), "{pid} is left unreaped: {stat:?}");
    }
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn a_process_killed_again_keeps_one_pidfd() {
    let me = rustix::process::getpid();
    let open = || rustix::process::pidfd_open(me, rustix::process::PidfdFlags::empty()).unwrap();
    let mut killed = Vec::new();
    for _ in 0..3 {
        track(&mut killed, me.as_raw_nonzero().get() as u32, open());
    }
    assert_eq!(killed.len(), 1);
}

const INPUT: &str = "ffffffffffffffffffffffffffffffff-input";

/// A local input in a private store beside the fixture's system store.
fn private_input(fixture: &Fixture) -> LocalObject {
    let path = fixture.root.join("private").join(INPUT);
    fs::create_dir_all(path.join("bin")).unwrap();
    fs::write(path.join("bin/tool"), "#!/bin/sh\necho from-input\n").unwrap();
    fs::set_permissions(path.join("bin/tool"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(path.join("data"), "data").unwrap();
    fs::set_permissions(path.join("data"), fs::Permissions::from_mode(0o444)).unwrap();
    std::os::unix::fs::symlink("data", path.join("link")).unwrap();
    let digest = crate::output::nar_digest::<sha2::Sha256>(&path).unwrap();
    LocalObject {
        store_path: format!("{STORE}{INPUT}"),
        nar_hash: crate::derivation::store::nix32(&digest.into()),
        path,
        references: BTreeSet::new(),
    }
}

impl Fixture {
    fn build_with(&self, script: &str, input: &LocalObject) -> Result<Built, BuildError> {
        let mut plan = self.plan(script);
        plan.env
            .insert("input".into(), self.store.join(INPUT).display().to_string());
        plan.closure.insert(input.store_path.clone(), input.clone());
        plan.execute_unsandboxed_in(&|| self.open())
    }
}

#[test]
fn inputs_are_in_the_store_only_while_the_build_runs() {
    let fixture = Fixture::new();
    let input = private_input(&fixture);
    let built = fixture
        .build_with(
            r#"mkdir -p "$out" && "$input/bin/tool" > "$out/ran" && cat "$input/link" > "$out/data""#,
            &input,
        )
        .unwrap();
    let path = &built.outputs["out"].object.path;
    assert_eq!(
        fs::read_to_string(path.join("ran")).unwrap(),
        "from-input\n"
    );
    assert_eq!(fs::read_to_string(path.join("data")).unwrap(), "data");
    // The copy and its claim are gone; the private object is untouched.
    assert!(fixture.store.join(INPUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
    let digest = crate::output::nar_digest::<sha2::Sha256>(&input.path).unwrap();
    assert_eq!(
        crate::derivation::store::nix32(&digest.into()),
        input.nar_hash
    );

    // A failed build removes it as well.
    remove_tree(&fixture.builds.join("fixture")).unwrap();
    let error = fixture
        .build_with(r#"test -x "$input/bin/tool" && exit 3"#, &input)
        .unwrap_err();
    assert!(matches!(error, BuildError::Failed(_)), "{error}");
    assert!(fixture.store.join(INPUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn inputs_that_differ_or_are_claimed_fail_the_build() {
    let fixture = Fixture::new();
    let mut input = private_input(&fixture);
    // Another build holds the input's path.
    let held = fixture.claim(INPUT).unwrap();
    let error = fixture.build_with(r#"mkdir "$out""#, &input).unwrap_err();
    assert!(
        error.to_string().contains("claimed by another build"),
        "{error}"
    );
    assert!(!fixture.builds.join("fixture").exists());
    held.release().unwrap();
    // A private object that no longer matches its hash isn't used.
    input.nar_hash = crate::derivation::store::nix32(&[0; 32]);
    let error = fixture.build_with(r#"mkdir "$out""#, &input).unwrap_err();
    assert!(matches!(error, BuildError::Output(_)), "{error}");
    assert!(fixture.store.join(INPUT).symlink_metadata().is_err());
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn an_input_already_in_the_store_stays() {
    let fixture = Fixture::new();
    let input = private_input(&fixture);
    crate::closure::publish_in_system_store(vec![input.clone()], &fixture.open().unwrap()).unwrap();
    fixture
        .build_with(
            r#"mkdir -p "$out" && "$input/bin/tool" > "$out/ran""#,
            &input,
        )
        .unwrap();
    assert!(fixture.store.join(INPUT).join("bin/tool").exists());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn an_input_used_in_place_survives_reclaim_while_the_build_runs() {
    let fixture = Fixture::new();
    let registry = jdix_store::gc::Registry::initialize(&fixture.store).unwrap();
    let input = private_input(&fixture);
    crate::closure::publish_in_system_store(vec![input.clone()], &fixture.open().unwrap()).unwrap();
    let client = jdix_store::Client::default();
    let reclaim = |now| registry.reclaim(&client, now, 10, 10, || Ok(vec![]));
    // Unrooted, its grace period starts.
    assert_eq!(reclaim(1).unwrap().objects, 0);
    // The builder waits, before it writes anything, while GC runs long
    // past the grace period.
    let signals = temp_dir();
    let mut plan = fixture.plan(
        r#"touch "$signals/started"; while [ ! -e "$signals/go" ]; do sleep 0.05; done
           mkdir -p "$out" && "$input/bin/tool" > "$out/ran""#,
    );
    plan.env.insert(
        "input".into(),
        fixture.store.join(INPUT).display().to_string(),
    );
    plan.env
        .insert("signals".into(), signals.path().display().to_string());
    plan.closure.insert(input.store_path.clone(), input.clone());
    let during = std::thread::scope(|scope| {
        let gc = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !signals.path().join("started").exists() {
                assert!(Instant::now() < deadline, "the builder never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            let reclaimed = reclaim(100).map(|reclaimed| reclaimed.objects);
            fs::write(signals.path().join("go"), "").unwrap();
            reclaimed
        });
        let built = plan.execute_unsandboxed_in(&|| fixture.open());
        (built, gc.join().unwrap())
    });
    let (built, reclaimed) = during;
    assert_eq!(reclaimed.unwrap(), 0);
    let built = built.unwrap();
    assert_eq!(
        fs::read_to_string(built.outputs["out"].object.path.join("ran")).unwrap(),
        "from-input\n"
    );
    // Once the build is done, nothing keeps it: its grace period starts
    // again, and it goes once that has passed.
    assert_eq!(reclaim(200).unwrap().objects, 0);
    assert!(fixture.store.join(INPUT).exists());
    assert_eq!(reclaim(211).unwrap().objects, 1);
    assert!(fixture.store.join(INPUT).symlink_metadata().is_err());

    // If another local output replaces the path with different bytes before the
    // build leases it, an in-place input whose recorded NAR hash differs from
    // the plan's expected hash is refused rather than leased.
    let other = Fixture::new();
    let mut replacement = private_input(&other);
    fs::set_permissions(&replacement.path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(
        replacement.path.join("data"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::write(replacement.path.join("data"), "replaced").unwrap();
    crate::output::canonicalize(&replacement.path).unwrap();
    let digest = crate::output::nar_digest::<sha2::Sha256>(&replacement.path).unwrap();
    replacement.nar_hash = crate::derivation::store::nix32(&digest.into());
    crate::closure::publish_in_system_store(vec![replacement], &fixture.open().unwrap()).unwrap();
    let mut in_place_expected = input.clone();
    in_place_expected.path = PathBuf::from(&input.store_path);
    let mut second = fixture.plan(r#"mkdir -p "$out""#);
    second.directory = fixture.builds.join("fixture-replaced");
    second
        .closure
        .insert(in_place_expected.store_path.clone(), in_place_expected);
    let error = second
        .execute_unsandboxed_in(&|| fixture.open())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not have the input's NAR hash"),
        "{error}"
    );
}

/// A signed input installed through the registry, as a cached output is,
/// with the client that trusts its key.
fn signed_input(
    fixture: &Fixture,
    registry: &jdix_store::gc::Registry,
) -> (LocalObject, jdix_store::Client) {
    use base64::prelude::*;
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::Digest;
    let path = format!("{STORE}{SIGNED}");
    // A NAR of one regular file.
    let mut nar = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        "signed-data\n",
        ")",
    ] {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    let nix32 = |bytes: &[u8]| crate::derivation::store::nix32(&sha2::Sha256::digest(bytes).into());
    // With its `sha256:` prefix.
    let hash = nix32(&nar);
    let signer = SigningKey::from_bytes(&[9; 32]);
    let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
    let client = jdix_store::Client::new(&format!("test:{public}")).unwrap();
    let signature = signer.sign(format!("1;{path};{hash};{};", nar.len()).as_bytes());
    let info = format!(
        "StorePath: {path}\nReferences: \nNarHash: {hash}\nNarSize: {size}\n\
         FileSize: {size}\nFileHash: {hash}\nCompression: none\n\
         URL: nar/{}.nar\nSig: test:{}\n",
        &hash[7..],
        BASE64_STANDARD.encode(signature.to_bytes()),
        size = nar.len(),
    );
    let fetch = |key: &str| -> io::Result<&[u8]> {
        Ok(if key.starts_with("nar/") {
            &nar
        } else {
            info.as_bytes()
        })
    };
    drop(registry.install(&client, &path, fetch).unwrap());
    let object = LocalObject {
        store_path: path,
        nar_hash: hash,
        path: fixture.root.join("unused"),
        references: BTreeSet::new(),
    };
    (object, client)
}

#[test]
fn a_signed_input_used_in_place_survives_reclaim_while_the_build_runs() {
    let fixture = Fixture::new();
    let registry = jdix_store::gc::Registry::initialize(&fixture.store).unwrap();
    let (input, client) = signed_input(&fixture, &registry);
    let reclaim = |now| registry.reclaim(&client, now, 10, 10, || Ok(vec![]));
    // Unrooted, its grace period starts.
    assert_eq!(reclaim(1).unwrap().objects, 0);
    // The builder waits, before it writes anything, while GC runs long
    // past the grace period.
    let signals = temp_dir();
    let mut plan = fixture.plan(
        r#"touch "$signals/started"; while [ ! -e "$signals/go" ]; do sleep 0.05; done
           mkdir -p "$out" && cat "$input" > "$out/ran""#,
    );
    plan.env.insert(
        "input".into(),
        fixture.store.join(SIGNED).display().to_string(),
    );
    plan.env
        .insert("signals".into(), signals.path().display().to_string());
    plan.closure.insert(input.store_path.clone(), input.clone());
    let (built, reclaimed) = std::thread::scope(|scope| {
        let gc = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !signals.path().join("started").exists() {
                assert!(Instant::now() < deadline, "the builder never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            let reclaimed = reclaim(100).map(|reclaimed| reclaimed.objects);
            fs::write(signals.path().join("go"), "").unwrap();
            reclaimed
        });
        let built = plan.execute_unsandboxed_in(&|| fixture.open());
        (built, gc.join().unwrap())
    });
    assert_eq!(reclaimed.unwrap(), 0);
    let built = built.unwrap();
    assert_eq!(
        fs::read_to_string(built.outputs["out"].object.path.join("ran")).unwrap(),
        "signed-data\n"
    );
    // Once the build is done, nothing keeps it.
    assert_eq!(reclaim(200).unwrap().objects, 0);
    assert_eq!(reclaim(211).unwrap().objects, 1);
    assert!(fixture.store.join(SIGNED).symlink_metadata().is_err());
}

#[test]
fn an_unrecorded_input_recorded_mid_build_survives_reclaim() {
    let fixture = Fixture::new();
    let input = private_input(&fixture);
    // Publish before the GC registry exists so the store entry starts with
    // neither a local record nor a signed proof.
    crate::closure::publish_in_system_store(vec![input.clone()], &fixture.open().unwrap()).unwrap();
    let registry = jdix_store::gc::Registry::initialize(&fixture.store).unwrap();
    // Leave a stale `.local` record for a different inode (0) with a different
    // reference list: `Registry::local` still returns `None`, and leasing the
    // unrecorded entry must ignore the stale record rather than conflict with it.
    let local_dir = fixture.store.join(".mise-pkg-roots-v1/local-v1");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&local_dir)
        .unwrap();
    let stale_record = format!(
        "mise-pkg local v1\n{}\n{}\n1\n0\n{STORE}{OTHER}\n",
        input.store_path, input.nar_hash
    );
    let stale_path = local_dir.join(format!("{}.local", &INPUT[..32]));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stale_path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, stale_record.as_bytes()))
        .unwrap();
    assert_eq!(registry.local(&input.store_path).unwrap(), None);
    assert_eq!(registry.signed(&input.store_path).unwrap(), None);

    // Also publish an unrelated recorded local output and a declared dependency
    // so we can prove mid-build `Registry::reclaim` succeeds (reclaiming the
    // unrelated output) while retaining both `input` and a newly declared
    // reference added by a mid-build warm import.
    let other_fixture = Fixture::new();
    let mut dep = private_input(&other_fixture);
    dep.store_path = format!("{STORE}{OTHER}");
    let garbage_fixture = Fixture::new();
    let mut garbage = private_input(&garbage_fixture);
    garbage.store_path = format!("{STORE}{OUT}-unused");
    crate::closure::publish_in_system_store(
        vec![dep.clone(), garbage.clone()],
        &fixture.open().unwrap(),
    )
    .unwrap();

    let client = jdix_store::Client::default();
    let reclaim = |now| registry.reclaim(&client, now, 10, 10, || Ok(vec![]));

    let signals = temp_dir();
    let mut plan = fixture.plan(
        r#"touch "$signals/started"; while [ ! -e "$signals/go" ]; do sleep 0.05; done
           mkdir -p "$out" && "$input/bin/tool" > "$out/ran""#,
    );
    plan.env.insert(
        "input".into(),
        fixture.store.join(INPUT).display().to_string(),
    );
    plan.env
        .insert("signals".into(), signals.path().display().to_string());
    plan.closure.insert(input.store_path.clone(), input.clone());
    let (built, reclaimed) = std::thread::scope(|scope| {
        let gc = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !signals.path().join("started").exists() {
                assert!(Instant::now() < deadline, "the builder never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            // A concurrent warm import records the existing entry mid-build
            // WITH an extra declared reference (`dep`), replacing the stale
            // `.local` record. GC then runs past grace: it must succeed without
            // failing closed, collect `garbage` (1 object), and keep both
            // `input` and `dep`.
            let mut recorded_with_dep = input.clone();
            recorded_with_dep.references.insert(dep.store_path.clone());
            crate::closure::publish_in_system_store(
                vec![recorded_with_dep],
                &fixture.open().unwrap(),
            )
            .unwrap();
            assert!(registry.local(&input.store_path).unwrap().is_some());
            assert_eq!(reclaim(1).unwrap().objects, 0);
            let reclaimed = reclaim(100).map(|reclaimed| reclaimed.objects);
            fs::write(signals.path().join("go"), "").unwrap();
            reclaimed
        });
        let built = plan.execute_unsandboxed_in(&|| fixture.open());
        (built, gc.join().unwrap())
    });
    assert_eq!(reclaimed.unwrap(), 1);
    assert!(!fixture.store.join(format!("{OUT}-unused")).exists());
    assert!(fixture.store.join(INPUT).exists());
    assert!(fixture.store.join(OTHER).exists());
    let built = built.unwrap();
    assert_eq!(
        fs::read_to_string(built.outputs["out"].object.path.join("ran")).unwrap(),
        "from-input\n"
    );
    // Once the build finishes and releases its lease, GC can reclaim `input`
    // and `dep` after grace.
    assert_eq!(reclaim(200).unwrap().objects, 0);
    assert_eq!(reclaim(211).unwrap().objects, 2);
    assert!(fixture.store.join(INPUT).symlink_metadata().is_err());
    assert!(fixture.store.join(OTHER).symlink_metadata().is_err());
}

#[test]
fn a_process_that_only_opens_a_claim_is_left_alone() {
    let setsid = Path::new("/usr/bin/setsid");
    if !setsid.exists() {
        eprintln!("skipping: no {}", setsid.display());
        return;
    }
    let fixture = Fixture::new();
    let pids = fixture.root.join("pids");
    let marker = fixture
        .root
        .join("nix/.mise-pkg-state-store/claims-v1")
        .join(OUT);
    // Like a store operation checking claims, this process opens the
    // claim's marker on its own, outside the builder's group, after closing
    // every lock the builder passed down. It holds no lock through it.
    let script = r#"/usr/bin/setsid sh -c 'exec 3>&- 4>&-; exec 9<"$MARKER"; exec sleep 60' &
echo $! > "$PIDS"
i=0
while ! ls -l /proc/$(cat "$PIDS")/fd 2>/dev/null | grep -q ' 9 -> .*claims-v1'; do
  i=$((i + 1))
  if [ $i -ge 500 ]; then
    echo "the helper never opened the claim's marker" >&2
    kill $(cat "$PIDS") 2>/dev/null
    exit 1
  fi
  sleep 0.01
done
mkdir -p "$out""#;
    let mut plan = fixture.plan(script);
    plan.env.insert("PIDS".into(), pids.display().to_string());
    plan.env
        .insert("MARKER".into(), marker.display().to_string());
    plan.execute_unsandboxed_in(&|| fixture.open()).unwrap();
    let pid: u32 = fs::read_to_string(&pids).unwrap().trim().parse().unwrap();
    let alive = !dead(pid);
    let _ = rustix::process::kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::KILL);
    assert!(alive, "the build killed {pid}, which held no lock");
}

#[test]
fn an_interrupted_build_is_cleared_by_the_next_one() {
    let fixture = Fixture::new();
    let directory = fixture.builds.join("fixture");
    // What a killed build leaves: its directory with the marker, and its
    // plan lock free.
    fs::create_dir_all(directory.join("build/tmp")).unwrap();
    fs::write(directory.join(LOCK), "").unwrap();
    fs::write(directory.join("build/partial"), "x").unwrap();
    let built = fixture.build(r#"mkdir -p "$out""#).unwrap();
    assert!(built.outputs["out"].object.path.exists());
    assert!(!directory.join("build").exists());
    // A finished build keeps no marker, so it is never taken for one.
    assert!(!directory.join(LOCK).exists());
    let error = fixture.build(r#"mkdir -p "$out""#).unwrap_err();
    assert!(matches!(error, BuildError::Occupied(_)), "{error}");
}

#[test]
fn a_build_directory_in_use_is_left_alone() {
    let fixture = Fixture::new();
    let directory = fixture.builds.join("fixture");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join(LOCK), "").unwrap();
    fs::write(directory.join("mine"), "x").unwrap();
    // Another build holds the plan's lock.
    let held = Held::lock(&fixture.builds.join(".fixture.lock"));
    let error = fixture.build(r#"mkdir -p "$out""#).unwrap_err();
    assert!(matches!(error, BuildError::Occupied(_)), "{error}");
    assert!(directory.join("mine").exists());
    assert_eq!(fixture.claims(), 0);
    // A directory without the marker holds a finished build's outputs.
    drop(held);
    fs::remove_file(directory.join(LOCK)).unwrap();
    let error = fixture.build(r#"mkdir -p "$out""#).unwrap_err();
    assert!(matches!(error, BuildError::Occupied(_)), "{error}");
    assert!(directory.join("mine").exists());
}

#[test]
fn deep_inputs_copy_with_few_descriptors() {
    if !crate::test_support::with_descriptor_limit(64) {
        return;
    }
    let tmp = temp_dir();
    let mut dir = tmp.path().join("out");
    for _ in 0..200 {
        dir.push("d");
    }
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("f"), "x").unwrap();
    copy_input(&tmp.path().join("out"), &tmp.path().join("input"), 0).unwrap();
}

#[test]
fn input_claims_stay_out_of_the_builder() {
    let fixture = Fixture::new();
    let input = private_input(&fixture);
    // The build directory's lock at 3, the one output's claim at 4, nothing
    // for the input.
    let script = r#"[ -e /proc/$$/fd/4 ] || exit 1
[ -e /proc/$$/fd/5 ] && exit 2
mkdir -p "$out""#;
    fixture.build_with(script, &input).unwrap();
}

#[test]
fn a_different_object_in_the_store_fails_the_build_and_stays() {
    let fixture = Fixture::new();
    let input = private_input(&fixture);
    // Something else is already at the input's store path: the build checks
    // it in place, imports nothing, and leaves it alone.
    let other = fixture.store.join(INPUT);
    fs::create_dir(&other).unwrap();
    fs::write(other.join("data"), "other").unwrap();
    let error = fixture.build_with(r#"mkdir "$out""#, &input).unwrap_err();
    assert!(error.to_string().contains("NAR hash"), "{error}");
    assert_eq!(fs::read_to_string(other.join("data")).unwrap(), "other");
    assert!(fixture.store.join(OUT).symlink_metadata().is_err());
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn survivors_are_counted_by_the_locks_they_share() {
    let flock = Path::new("/usr/bin/flock");
    if !flock.exists() {
        eprintln!("skipping: no {}", flock.display());
        return;
    }
    let dir = temp_dir();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    fs::write(&a, "").unwrap();
    fs::write(&b, "").unwrap();
    let marker = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.dev(), meta.ino())
    };
    let markers = [marker(&a), marker(&b)];
    let held = |script: &str| {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(&a)
            .arg(&b)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The script says when its locks are taken.
        let mut line = String::new();
        io::BufRead::read_line(
            &mut io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let found = classify(child.id(), None, &markers, 0, soon()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        found
    };
    // Both files open, one locked: it shares one lock.
    let one = r#"exec 3>"$1" 4>"$2"; /usr/bin/flock 3; echo ready; exec sleep 30"#;
    assert_eq!(held(one), Some((false, 1)));
    let both =
        r#"exec 3>"$1" 4>"$2"; /usr/bin/flock 3; /usr/bin/flock 4; echo ready; exec sleep 30"#;
    assert_eq!(held(both), Some((false, 2)));
    // Open but unlocked: not the builder's.
    let none = r#"exec 3>"$1" 4>"$2"; echo ready; exec sleep 30"#;
    assert_eq!(held(none), None);
}

#[test]
fn a_sealed_output_directory_reaches_the_audit() {
    let fixture = Fixture::new();
    let built = fixture
        .build(r#"mkdir -p "$out" && echo x > "$out/x" && chmod 555 "$out""#)
        .unwrap();
    assert!(built.outputs["out"].object.path.join("x").exists());
    assert_eq!(fixture.claims(), 0);
    // Not even its owner can list it.
    let fixture = Fixture::new();
    let built = fixture
        .build(r#"mkdir -p "$out" && echo x > "$out/x" && chmod 111 "$out""#)
        .unwrap();
    assert!(built.outputs["out"].object.path.join("x").exists());
}

#[test]
fn a_reservation_left_unpublished_is_cleared() {
    let fixture = Fixture::new();
    // What builds killed before publishing leave: one after writing the
    // marker, one before.
    let marked = fixture.builds.join(".fixture.reserve-abc123");
    fs::create_dir(&marked).unwrap();
    fs::write(marked.join(LOCK), "").unwrap();
    let bare = fixture.builds.join(".fixture.reserve-def456");
    fs::create_dir(&bare).unwrap();
    // While another build holds the plan's lock, they may be its own.
    let held = Held::lock(&fixture.builds.join(".fixture.lock"));
    let error = fixture.build(r#"mkdir -p "$out""#).unwrap_err();
    assert!(matches!(error, BuildError::Occupied(_)), "{error}");
    assert!(marked.exists() && bare.exists());
    drop(held);
    fixture.build(r#"mkdir -p "$out""#).unwrap();
    let leftovers: Vec<_> = fs::read_dir(&fixture.builds)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".reserve-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn an_output_whose_claim_was_replaced_stays_in_the_store() {
    let fixture = Fixture::new();
    // The builder swaps in a new claims directory, so the build's claim no
    // longer covers its output's name: something else may be there.
    let swap = r#"mkdir -p "$out" && echo x > "$out/x" &&
        claims="$(dirname "$(dirname "$out")")/.mise-pkg-state-store/claims-v1" &&
        mv "$claims" "$claims.old" && mkdir "$claims""#;
    let error = fixture.build(swap).unwrap_err();
    assert!(error.to_string().contains("no longer covers"), "{error}");
    assert!(fixture.store.join(OUT).join("x").exists());
    assert!(!fixture.builds.join("fixture").join(OUT).exists());
}

#[test]
fn only_a_process_that_may_be_the_builders_counts() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let subreaper = Subreaper::hold().unwrap();
    // A builder in its own group, as builds run, whose child leaves the
    // session.
    let mut builder = std::process::Command::new("/bin/sh")
        .args(["-c", "/usr/bin/setsid /bin/sleep 30 & echo $!; wait"])
        .process_group(0)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    io::BufReader::new(builder.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let escaped: u32 = line.trim().parse().unwrap();
    let group = builder.id().to_string();
    let grouped = |pid| process_stat(pid).unwrap().group == group;
    for _ in 0..500 {
        if !grouped(escaped) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let left = !grouped(escaped);
    let since = process_stat(builder.id()).unwrap().start;
    let counted = [
        // In the builder's group.
        may_be_builders(builder.id(), Some(&group), since),
        // Out of its group and session, but below it.
        may_be_builders(escaped, Some(&group), since),
    ];
    // Below neither the builder nor this process, although in this session:
    // this process's parent, unless this test is init itself.
    let parent = process_stat(std::process::id()).unwrap().parent;
    let other = parent != 0 && may_be_builders(parent, Some(&group), 0);
    drop(subreaper);
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(escaped as i32).unwrap(),
        rustix::process::Signal::KILL,
    );
    let _ = builder.kill();
    builder.wait().unwrap();
    assert!(left, "the child never left the group");
    assert_eq!(counted, [true, true]);
    assert!(!other);
}

/// A process of the parent and start time given, in a made-up /proc.
fn made_up(parent: u32, start: u64) -> ProcessStat {
    ProcessStat {
        command: "made up".into(),
        dead: false,
        main_exited: false,
        exiting: false,
        threads: 1,
        parent,
        group: "1".into(),
        start,
    }
}

#[test]
fn only_younger_processes_below_the_builder_or_this_one_may_descend_from_it() {
    const ME: u32 = 100;
    const BUILDER: u32 = 200;
    let table: std::collections::HashMap<u32, ProcessStat> = [
        (1, made_up(0, 1)),
        (2, made_up(0, 1)),
        (50, made_up(1, 10)),
        (ME, made_up(50, 20)),
        (BUILDER, made_up(ME, 1000)),
        // The builder's child and grandchild, and one it left behind.
        (201, made_up(BUILDER, 1000)),
        (202, made_up(201, 1001)),
        (203, made_up(ME, 1002)),
        // Started next to this process by the same shell, before and after.
        (300, made_up(50, 900)),
        (301, made_up(50, 1003)),
        (302, made_up(301, 1004)),
        // Below a helper this process started before the builder.
        (400, made_up(ME, 999)),
        (401, made_up(400, 1005)),
        // From init, from the kernel, and from outside the PID namespace.
        (500, made_up(1, 1006)),
        (501, made_up(2, 1007)),
        (502, made_up(0, 1008)),
        // Its parent can't be read.
        (600, made_up(601, 1009)),
    ]
    .into();
    let descends = |pid| {
        may_descend(pid, ME, Some(BUILDER), 1000, &mut |pid| {
            table.get(&pid).cloned()
        })
    };
    for pid in [201, 202, 203, 600, 999] {
        assert!(descends(pid), "{pid}");
    }
    for pid in [300, 301, 302, 400, 401, 500, 501, 502] {
        assert!(!descends(pid), "{pid}");
    }
}

#[test]
fn a_parent_that_exits_during_the_walk_hides_no_descendant() {
    const ME: u32 = 100;
    // 202's parent exits just after 202 was read. Its ID goes to a process
    // of another login, while 202 is adopted by this process.
    for reused in [true, false] {
        let mut reads = 0;
        let found = may_descend(202, ME, None, 1000, &mut |pid| {
            reads += 1;
            match pid {
                202 if reads == 1 => Some(made_up(201, 1001)),
                202 => Some(made_up(ME, 1001)),
                201 if reused => Some(made_up(1, 1001)),
                1 => Some(made_up(0, 1)),
                _ => None,
            }
        });
        assert!(found, "reused: {reused}");
    }
}

/// A program that waits like `sleep`, and whose descriptors nobody but root
/// can read: the kernel makes a process non-dumpable if its user can't read
/// the program, as it does for a setuid one. None if this user may read the
/// descriptors anyway.
fn unreadable_sleep(dir: &Path) -> Option<PathBuf> {
    // Some systems have one program for many commands, which goes by its name.
    fs::create_dir_all(dir).unwrap();
    let program = dir.join("sleep");
    fs::write(&program, fs::read("/bin/sleep").unwrap()).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o111)).unwrap();
    // Another thread that starts a program may still hold the file open
    // for writing.
    let mut child = loop {
        match std::process::Command::new(&program).arg("30").spawn() {
            Ok(child) => break child,
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    let unreadable = fs::read_dir(format!("/proc/{}/fd", child.id())).is_err();
    child.kill().unwrap();
    child.wait().unwrap();
    if !unreadable {
        eprintln!("skipping: this user can read every process's descriptors");
    }
    unreadable.then_some(program)
}

/// Set in the copy of this test binary that builds, to the fixture's root.
const BUILDS_ROOT: &str = "JDIX_TEST_UNSANDBOXED_BUILDS_ROOT";

/// Something like `sudo` starts in the same terminal during a build: in the
/// session of the process that builds, but not below it.
#[test]
fn an_unreadable_process_in_the_same_session_does_not_fail_the_build() {
    let script = r#"echo > "$out.started"
        while [ ! -e "$out.go" ]; do sleep 0.02; done
        rm "$out.started" "$out.go"; mkdir "$out""#;
    if let Some(root) = std::env::var_os(BUILDS_ROOT) {
        Fixture::reopen(Path::new(&root)).build(script).unwrap();
        return;
    }
    let fixture = Fixture::new();
    let Some(sleep) = unreadable_sleep(&fixture.root.join("bin")) else {
        return;
    };
    let test = module_path!().split_once("::").unwrap().1;
    let build = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("{test}::an_unreadable_process_in_the_same_session_does_not_fail_the_build"),
            "--exact",
            "--test-threads=1",
        ])
        .env(BUILDS_ROOT, &fixture.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut build = Kill(Some(build), None);
    let started = Instant::now();
    while !fixture.store.join(format!("{OUT}.started")).exists() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the builder never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _other = Kill(
        Some(
            std::process::Command::new(sleep)
                .arg("120")
                .spawn()
                .unwrap(),
        ),
        None,
    );
    fs::write(fixture.store.join(format!("{OUT}.go")), "").unwrap();
    let result = build.0.take().unwrap().wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn an_unreadable_process_of_the_builder_is_waited_for() {
    use std::os::unix::process::CommandExt;
    let setsid = Path::new("/usr/bin/setsid");
    if !setsid.exists() {
        eprintln!("skipping: no {}", setsid.display());
        return;
    }
    let fixture = Fixture::new();
    let Some(sleep) = unreadable_sleep(&fixture.root.join("bin")) else {
        return;
    };
    // It leaves the builder's group, so nothing kills it.
    let mut plan = fixture.plan(
        r#"/usr/bin/setsid "$QUIET" 1 & echo $! > "$PID"
        while (: < "/proc/$!/environ") 2> /dev/null; do sleep 0.01; done
        mkdir "$out""#,
    );
    let pid = fixture.root.join("pid");
    plan.env.insert("QUIET".into(), sleep.display().to_string());
    plan.env.insert("PID".into(), pid.display().to_string());
    plan.execute_unsandboxed_in(&|| fixture.open()).unwrap();
    let pid = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
    assert!(dead(pid), "the build did not wait for {pid}");
    assert_eq!(fixture.claims(), 0);
    // While it runs, it counts, and the error names it.
    let subreaper = Subreaper::hold().unwrap();
    let mut child = Kill(
        Some(
            std::process::Command::new(sleep)
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        ),
        None,
    );
    let pid = child.0.as_ref().unwrap().id();
    let error = classify(pid, None, &[], 0, soon())
        .err()
        .map(|e| e.to_string());
    let _ = child.0.as_mut().unwrap().kill();
    drop(child);
    drop(subreaper);
    let error = error.expect("an unreadable process below this one was left out");
    assert!(
        error.starts_with(&format!("process {pid} (sleep) ")),
        "{error}"
    );
}

#[test]
fn what_an_exited_builder_leaves_is_still_found() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let subreaper = Subreaper::hold().unwrap();
    // A builder that starts a child out of its session, then exits.
    let mut builder = std::process::Command::new("/bin/sh")
        .args(["-c", "/usr/bin/setsid /bin/sleep 30 & echo $!"])
        .process_group(0)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    io::BufReader::new(builder.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let left: u32 = line.trim().parse().unwrap();
    builder.wait().unwrap();
    let me = std::process::id();
    let group = builder.id().to_string();
    let mut adopted = false;
    for _ in 0..500 {
        let stat = process_stat(left).unwrap();
        if stat.parent == me && stat.group != group {
            adopted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // With the builder gone, nothing but this process links them.
    let found = may_be_builders(left, None, 0);
    let pid = rustix::process::Pid::from_raw(left as i32).unwrap();
    let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
    rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::KILL).unwrap();
    let mut killed = vec![(left, pidfd)];
    for _ in 0..500 {
        reap(&mut killed);
        if killed.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(subreaper);
    assert!(adopted, "the builder's child was not reparented here");
    assert!(found);
    assert!(killed.is_empty(), "the adopted child was not reaped");
    assert!(process_stat(left).is_none_or(|stat| stat.parent != me));
}

#[test]
fn reports_builder_output_to_progress() {
    use jdix_core::progress::{Event, Outcome, Recorder, outcomes};

    let fixture = Fixture::new();
    let (built, events) = Recorder::record(|| {
        fixture
            .build(r#"echo compiling; echo linking >&2; mkdir -p "$out" && echo ok > "$out/ok""#)
            .unwrap()
    });
    assert!(built.outputs.contains_key("out"));
    let logs: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::Log { line, .. } => Some(line.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(logs, ["compiling", "linking"]);
    assert_eq!(
        outcomes(&events),
        [("building out".to_owned(), Outcome::Done)]
    );
}

/// A lock on a file, held by a `flock` child. Held in a process of its own
/// rather than this one: a process another test forks shares this one's
/// descriptors until it execs, which could keep a lock dropped here alive
/// for a moment.
struct Held(std::process::Child);

impl Held {
    fn lock(path: &Path) -> Self {
        use std::io::BufRead;
        let mut child = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"exec 9>"$1" && /usr/bin/flock -n 9 && echo ready && exec sleep 30"#,
                "sh",
            ])
            .arg(path)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        Self(child)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A Python program whose main thread exits while another thread runs on.
/// Its arguments are what that thread does, the file it writes to, and the
/// file that tells its process ID once the main thread is gone.
const MAIN_THREAD_EXITS: &str = r#"
import ctypes, os, platform, sys, threading, time
libc = ctypes.CDLL(None, use_errno=True)
mode, log, ready = sys.argv[1:]
main = "/proc/self/task/%d/stat" % os.getpid()
def note(text):
    with open(log, "a") as f:
        f.write(text)
def run():
    if mode == "private":
        # A copy of the descriptors for this thread alone (CLONE_FILES).
        assert libc.unshare(0x400) == 0
        copied.set()
        closed.wait()
    else:
        while open(main).read().rpartition(")")[2].split()[0] != "Z":
            time.sleep(0.01)
    with open(ready + ".tmp", "w") as f:
        f.write(str(os.getpid()))
    os.rename(ready + ".tmp", ready)
    if mode == "ends":
        time.sleep(1)
        note("end")
    else:
        for _ in range(3000):
            note("x")
            time.sleep(0.01)
    os._exit(0)
copied, closed = threading.Event(), threading.Event()
if mode == "ends":
    libc.prctl(4, 0, 0, 0, 0)  # PR_SET_DUMPABLE: nobody may read its descriptors.
threading.Thread(target=run).start()
if mode == "private":
    copied.wait()
    os.closerange(3, 10)
    closed.set()
    time.sleep(60)
# End this thread alone.
libc.syscall({"x86_64": 60, "aarch64": 93}[platform.machine()], 0)
"#;

const PYTHON: &str = "/usr/bin/python3";

/// Build with a process that left the builder's group and runs
/// [MAIN_THREAD_EXITS], and return its ID and what it wrote by the end of
/// the build. None without Python.
fn build_next_to_an_exited_main_thread(mode: &str) -> Option<(u32, PathBuf, Fixture)> {
    for program in [PYTHON, "/usr/bin/setsid"] {
        if !Path::new(program).exists() {
            eprintln!("skipping: no {program}");
            return None;
        }
    }
    let fixture = Fixture::new();
    let (log, ready) = (fixture.root.join("log"), fixture.root.join("ready"));
    let mut plan = fixture.plan(
        r#"/usr/bin/setsid "$PYTHON" -c "$PROGRAM" "$MODE" "$LOG" "$READY" &
        while [ ! -e "$READY" ]; do sleep 0.01; done
        mkdir "$out""#,
    );
    for (key, value) in [
        ("PYTHON", PYTHON),
        ("PROGRAM", MAIN_THREAD_EXITS),
        ("MODE", mode),
        ("LOG", log.to_str().unwrap()),
        ("READY", ready.to_str().unwrap()),
    ] {
        plan.env.insert(key.into(), value.into());
    }
    plan.execute_unsandboxed_in(&|| fixture.open()).unwrap();
    let pid = fs::read_to_string(ready).unwrap().parse().unwrap();
    Some((pid, log, fixture))
}

#[test]
fn a_process_whose_main_thread_exited_does_not_outlive_the_build() {
    let Some((pid, log, fixture)) = build_next_to_an_exited_main_thread("writes") else {
        return;
    };
    let size = || fs::metadata(&log).map_or(0, |meta| meta.len());
    let before = size();
    assert!(dead(pid), "{pid} still runs after the build");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(size(), before, "{pid} still writes after the build");
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn a_process_whose_main_thread_exited_is_waited_for() {
    // Its descriptors can't be read, so the build can only wait for it.
    let Some((pid, log, fixture)) = build_next_to_an_exited_main_thread("ends") else {
        return;
    };
    assert!(dead(pid), "the build did not wait for {pid}");
    // Root can read them, and kills it instead.
    if !rustix::process::geteuid().is_root() {
        assert_eq!(fs::read_to_string(log).unwrap(), "end");
    }
    assert_eq!(fixture.claims(), 0);
}

#[test]
fn a_thread_with_its_own_descriptors_is_found() {
    if !Path::new(PYTHON).exists() {
        eprintln!("skipping: no {PYTHON}");
        return;
    }
    let dir = temp_dir();
    let (log, ready) = (dir.path().join("log"), dir.path().join("ready"));
    let lock = fs::File::create(dir.path().join("lock")).unwrap();
    lock.lock().unwrap();
    let meta = lock.metadata().unwrap();
    let mut command = std::process::Command::new(PYTHON);
    command
        .args(["-c", MAIN_THREAD_EXITS, "private"])
        .args([&log, &ready]);
    command
        .fd_mappings(vec![FdMapping {
            parent_fd: lock.into(),
            child_fd: 3,
        }])
        .unwrap();
    let subreaper = Subreaper::hold().unwrap();
    let child = Kill(Some(command.spawn().unwrap()), None);
    let started = Instant::now();
    while !ready.exists() {
        assert!(started.elapsed() < Duration::from_secs(60), "never ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = child.0.as_ref().unwrap().id();
    let found = classify(pid, None, &[(meta.dev(), meta.ino())], 0, soon()).unwrap();
    drop(child);
    drop(subreaper);
    assert_eq!(found, Some((false, 1)));
}

#[test]
fn only_looking_again_has_a_time_limit() {
    let past = Instant::now() - Duration::from_millis(1);
    let error = builder_processes(None, &[], 0, Some(past)).err().unwrap();
    assert!(error.to_string().contains("took too long"), "{error}");
    // The first search has none.
    assert!(builder_processes(None, &[], u64::MAX, None).is_ok());
}

#[test]
fn a_zombie_does_not_hold_up_the_build() {
    let fixture = Fixture::new();
    let go = fixture.root.join("go");
    let ready = fixture.root.join("ready");
    let mut plan =
        fixture.plan(r#"echo > "$READY"; while [ ! -e "$GO" ]; do sleep 0.01; done; mkdir "$out""#);
    plan.env.insert("GO".into(), go.display().to_string());
    plan.env.insert("READY".into(), ready.display().to_string());
    std::thread::scope(|scope| {
        let zombie = scope.spawn(|| {
            while !ready.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            // It started during the build and stays unreaped below this
            // process.
            let child = std::process::Command::new("/bin/true").spawn().unwrap();
            while !process_stat(child.id()).unwrap().dead {
                std::thread::sleep(Duration::from_millis(1));
            }
            fs::write(&go, "").unwrap();
            (child, Instant::now())
        });
        let built = plan.execute_unsandboxed_in(&|| fixture.open());
        let (mut child, started) = zombie.join().unwrap();
        let elapsed = started.elapsed();
        let group = process_stat(child.id()).unwrap().group;
        let found = classify(child.id(), Some(&group), &[], 0, soon()).unwrap();
        child.wait().unwrap();
        built.unwrap();
        assert_eq!(found, None);
        assert!(elapsed < Duration::from_secs(8), "waited {elapsed:?}");
    });
    assert_eq!(fixture.claims(), 0);
}
