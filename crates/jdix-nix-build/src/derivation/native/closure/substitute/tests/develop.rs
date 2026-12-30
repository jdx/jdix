use super::*;
use crate::{
    DevShellPlan, DevShellReceipt, Installable, derivation::host_system, dev_shell_inputs,
};

// Long store names leave room for the macOS temporary directory.
const SHELL: &str = r#"{
  outputs = { self }: let
    system = "SYSTEM";
    boot = derivation { name = "boot-SUFFIX"; inherit system; builder = "/never"; };
    shell = "${boot}/bash";
    stdenv = derivation { name = "stdenv-SUFFIX"; inherit system shell; builder = shell; };
    tool = derivation { name = "tool-SUFFIX"; inherit system; builder = shell; };
  in {
    devShells.SYSTEM.default = derivation {
      name = "dev"; inherit system stdenv;
      builder = shell;
      args = [ "-c" "exit 99" ];
      nativeBuildInputs = [ tool ];
      shellHook = "exit 77";
      storeHint = "/nix/store/";
      BIN_DIR = "${builtins.placeholder "out"}/bin";
    };
  };
}"#;

fn stage(setup: &str) -> (Fixture, LocalFlake) {
    stage_with(setup, &[("sh", true)])
}

/// Stage a shell whose Bash directory also holds copies of Bash at the
/// `extra` paths, each executable or not.
fn stage_with(setup: &str, extra: &[(&str, bool)]) -> (Fixture, LocalFlake) {
    stage_bash("/bin/bash", setup, extra)
}

/// [stage_with] with the host's Bash at `bash` as the shell's own.
fn stage_bash(bash: &str, setup: &str, extra: &[(&str, bool)]) -> (Fixture, LocalFlake) {
    let mut fixture = Fixture::new();
    let root = fixture.tmp.path().canonicalize().unwrap();
    let system = host_system();
    let flake = SHELL
        .replace("SYSTEM", &system)
        .replace("SUFFIX", &"x".repeat(100));
    fs::write(root.join("flake.nix"), flake).unwrap();
    let local = LocalFlake::snapshot(&root, |p| p == Path::new("flake.nix")).unwrap();
    let inputs = local.fetch::<io::Empty>(|_| panic!("no inputs")).unwrap();
    let shell = local
        .resolve_installable(&inputs, &system, Installable::DevShell(None))
        .unwrap()
        .closure;
    let output = |name: &str| {
        &shell
            .derivations
            .values()
            .find(|drv| drv.json["name"].as_str().unwrap().starts_with(name))
            .unwrap()
            .outputs["out"]
    };
    let bash = crate::sandbox::signed_copy(bash);
    let chmod = crate::sandbox::signed_copy("/bin/chmod");
    let boot = output("boot-");
    fixture.add_nar(
        boot,
        "",
        nar_from_files(
            [
                ("bash", bash.as_slice(), true),
                ("chmod", chmod.as_slice(), true),
            ]
            .into_iter()
            .chain(
                extra
                    .iter()
                    .map(|&(path, exec)| (path, bash.as_slice(), exec)),
            ),
        )
        .unwrap(),
    );
    let script = format!(
        "#!{boot}/bash\nset -eu\n[[ $HOME == \"$PWD\" && $1 == '$(exit 98)' ]]\n[[ ! -r /etc/hosts && ! -x /bin/sh ]]\necho $((answer + 2))\n"
    );
    fixture.add_nar(
        output("tool-"),
        boot,
        nar_from_files([("tool", script.as_bytes(), true)]).unwrap(),
    );
    let setup = setup.replace("@bash@", boot);
    fixture.add_nar(
        output("stdenv-"),
        boot,
        nar_from_files([("setup", setup.as_bytes(), false)]).unwrap(),
    );
    fixture.closure = shell;
    (fixture, local)
}

#[test]
fn signed_shell_relocates_setup_environment_and_child_in_seatbelt() {
    // Give this test its own process with inheritable descriptors. Never open
    // them in the shared test runner, where other tests spawn concurrently.
    if std::env::var_os("MISE_TEST_SEATBELT_CHILD").is_none() {
        let output = std::process::Command::new("/bin/bash")
            .env_clear()
            .env("MISE_TEST_SEATBELT_CHILD", "1")
            .env("TMPDIR", std::env::temp_dir())
            .args([
                "--noprofile",
                "--norc",
                "-c",
                r#"exec 9>/dev/null 117>/dev/null || exit 1; exec "$@""#,
                "launcher",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }

    let (fixture, local) = stage(
        r#"
set -eu
[[ -z ${shellHook+x} && -z ${USER+x} && $IN_NIX_SHELL == pure ]]
[[ $stdenv == "$NIX_STORE"/* && $nativeBuildInputs == "$NIX_STORE"/* ]]
[[ $builder == @bash@/bash && -x $builder ]]
[[ $storeHint == /nix/store/ ]]
[[ $TMPDIR == "$PWD" && $NIX_BUILD_TOP == "$PWD" ]]
[[ $BIN_DIR == "$out/bin" && $out == "$PWD/out" ]]
[[ ! -r /etc/hosts && ! -e /bin/bash ]]
# Probe the deliberately open descriptors of the test launcher.
if (: >&9) 2>/dev/null; then exit 93; fi
if (: >&117) 2>/dev/null; then exit 94; fi
if (echo changed > "$stdenv/setup") 2>/dev/null; then exit 91; fi
if (echo escaped > "$NIX_STORE/escape") 2>/dev/null; then exit 92; fi
[[ ! -e marker ]]
echo private > marker
# Cleanup must handle a populated read-only command directory.
@bash@/chmod 0555 "$PWD"
set -- ignored
cd "$stdenv"
export answer=40 PATH="$nativeBuildInputs"
"#,
    );
    let (plan, receipt) = local
        .dev_shell_recorded(&fixture.closure, &fixture.client, &fixture.store, |key| {
            fixture.fetch(key)
        })
        .unwrap();
    let bytes = serde_json::to_vec(&receipt).unwrap();
    let saved: DevShellReceipt = serde_json::from_slice(&bytes).unwrap();
    let replay = |client: &Client| saved.replay(&local, &fixture.closure, client, &fixture.store);
    let run = |plan: DevShellPlan| {
        assert_eq!(plan.shell_hook(), Some("exit 77"));
        let output = plan
            .run_relocated_trusted(&fixture.prefix, &["tool", "$(exit 98)"])
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"42\n");
        assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
    };
    run(plan);
    run(replay(&fixture.client).unwrap());
    assert!(replay(&Client::default()).is_err());

    // Change the setup contents without changing length or final mode.
    let root = &fixture.closure.derivations[&fixture.closure.drv_path];
    let stdenv = root.json["env"]["stdenv"].as_str().unwrap();
    let setup = fixture
        .store
        .join(stdenv.strip_prefix(STORE).unwrap())
        .join("setup");
    let mut data = fs::read(&setup).unwrap();
    data[0] ^= 1;
    let mode = setup.metadata().unwrap().permissions();
    fs::set_permissions(&setup, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&setup, data).unwrap();
    fs::set_permissions(&setup, mode).unwrap();
    assert!(replay(&fixture.client).is_err());
}

#[test]
fn rejects_bad_command_and_setup_cannot_exit_early_with_success() {
    let (fixture, _) = stage("exit 0");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    assert!(matches!(
        plan.run_relocated_trusted(&fixture.prefix, &["-c"]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        plan.run_relocated_trusted(&fixture.prefix, &["/bin/sh"]),
        Err(BuildError::Invalid(_))
    ));
    let long = fixture.prefix.join("x".repeat(170));
    fs::create_dir(&long).unwrap();
    assert!(matches!(
        plan.run_relocated_trusted(&long, &["tool"]),
        Err(BuildError::Io(err)) if err.kind() == io::ErrorKind::Unsupported
    ));
    fs::remove_dir(long).unwrap();
    let output = plan
        .run_relocated_trusted(&fixture.prefix, &["tool"])
        .unwrap();
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
}

#[test]
fn sh_is_the_shells_own_bash_after_the_setup_path() {
    let run = |setup: &str, argv: &[&str]| {
        let (fixture, _) = stage(setup);
        let objects = dev_shell_inputs(
            &fixture.closure,
            &fixture.client,
            &fixture.store,
            &BTreeMap::new(),
            |key| fixture.fetch(key),
        )
        .unwrap();
        DevShellPlan::new(&fixture.closure, &objects)
            .unwrap()
            .run_relocated_trusted(&fixture.prefix, argv)
            .unwrap()
    };
    // A shell without a stdenv can leave PATH empty or unusable.
    for path in ["", "/path-not-set"] {
        let output = run(
            &format!("export PATH='{path}'\n"),
            &["sh", "-c", "[[ ! -r /bin/sh ]] && echo \"$PATH\""],
        );
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let own = stdout.strip_prefix(path).unwrap().trim_end();
        // An empty PATH gets no separator: an empty entry means the
        // working directory.
        let own = if path.is_empty() {
            own
        } else {
            own.strip_prefix(':').unwrap()
        };
        assert!(own.starts_with('/') && !own.contains(':'), "{stdout}");
        assert!(!own.starts_with("/bin"), "{stdout}");
    }
    // Setup can also remove it, make unset variables an error, and unset or
    // change what Bash says about itself.
    for setup in [
        "set -u\nunset PATH\n",
        "unset BASH PATH\nset -u\n",
        "BASH=/elsewhere/bash\nunset PATH\n",
        "BASH=\nunset PATH\nset -u\n",
    ] {
        let output = run(setup, &["sh", "-c", "echo \"$PATH\""]);
        assert!(output.status.success(), "{setup}: {output:?}");
        let own = String::from_utf8(output.stdout).unwrap();
        assert!(own.starts_with('/') && !own.contains(':'), "{setup}: {own}");
    }
    // A program of the shell with that name comes first.
    let output = run(
        "printf '#!%s\\necho setup\\n' \"$BASH\" > \"$PWD/sh\"\n\
         @bash@/chmod 0755 \"$PWD/sh\"\nexport PATH=\"$PWD\"\n",
        &["sh"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"setup\n");
    // A readonly PATH stays as it is, and its programs still run.
    let output = run(
        "export PATH=@bash@\nreadonly PATH\n",
        &["sh", "-c", "echo \"$PATH\""],
    );
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(':'), "{stdout}");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn a_bash_directory_without_a_usable_sh_or_with_a_colon_stays_off_path() {
    let run = |extra: &[(&str, bool)], dir: &str| {
        let (fixture, _) = stage_with("export PATH=@bash@\n", extra);
        let objects = dev_shell_inputs(
            &fixture.closure,
            &fixture.client,
            &fixture.store,
            &BTreeMap::new(),
            |key| fixture.fetch(key),
        )
        .unwrap();
        let scratch = fixture.prefix.join(dir);
        fs::create_dir(&scratch).unwrap();
        DevShellPlan::new(&fixture.closure, &objects)
            .unwrap()
            .run_relocated_trusted(&scratch, &["bash", "-c", "echo \"$PATH\""])
    };
    // No sh, one that cannot run, and a directory of that name.
    for extra in [&[][..], &[("sh", false)], &[("sh/tool", true)]] {
        let output = run(extra, "a").unwrap();
        assert!(output.status.success(), "{extra:?}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.starts_with('/') && !stdout.contains(':'),
            "{extra:?}: {stdout}"
        );
    }
    // PATH would split this directory into others.
    let error = run(&[("sh", true)], "a:b").unwrap_err();
    assert!(error.to_string().contains("unsafe characters"), "{error}");
}

// Every entry below a directory: its path, inode, mode and file bytes.
fn tree_state(dir: &Path) -> Vec<(PathBuf, u64, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    let mut entries = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().unwrap();
        let bytes = if meta.is_file() {
            fs::read(&path).unwrap()
        } else {
            Vec::new()
        };
        if meta.is_dir() {
            pending.extend(path.read_dir().unwrap().map(|e| e.unwrap().path()));
        }
        entries.push((path, meta.ino(), meta.mode(), bytes));
    }
    entries.sort();
    entries
}

#[test]
fn reused_inputs_are_relocated_once_then_verified_unchanged() {
    let (fixture, _) = stage("set -eu\nexport answer=40 PATH=\"$nativeBuildInputs\"\n");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let run = || plan.run_reused_trusted(&inputs, &fixture.prefix, &["tool", "$(exit 98)"]);
    let check = |output: std::process::Output| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"42\n");
        assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
    };
    check(run().unwrap());
    let relocated = tree_state(&inputs);
    assert!(relocated.len() > 4);
    check(run().unwrap());
    assert_eq!(tree_state(&inputs), relocated);

    // Scratch and inputs never nest.
    assert!(matches!(
        plan.run_reused_trusted(&inputs, &inputs, &["tool"]),
        Err(BuildError::Invalid(_))
    ));

    // An edit fails verification and is left in place.
    let (tool, _, mode, bytes) = relocated
        .iter()
        .find(|(path, ..)| path.ends_with("tool"))
        .unwrap();
    let mut changed = bytes.clone();
    *changed.last_mut().unwrap() ^= 1;
    fs::set_permissions(tool, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(tool, &changed).unwrap();
    fs::set_permissions(tool, fs::Permissions::from_mode(*mode)).unwrap();
    let edited = tree_state(&inputs);
    assert!(matches!(
        run(),
        Err(BuildError::Io(err)) if err.kind() == io::ErrorKind::InvalidData
    ));
    assert_eq!(tree_state(&inputs), edited);
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);

    // Removing the relocation starts over.
    for entry in inputs.read_dir().unwrap() {
        jdix_relocate::remove_tree(&entry.unwrap().path()).unwrap();
    }
    check(run().unwrap());
    let again = tree_state(&inputs);
    let contents = |state: &[(PathBuf, u64, u32, Vec<u8>)]| {
        state
            .iter()
            .map(|(p, _, m, b)| (p.clone(), *m, b.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(contents(&again), contents(&relocated));
}

mod snapshot;

#[test]
fn the_setup_of_a_shell_gets_no_terminal() {
    use crate::test_support::terminal;
    let Some(shown) = terminal::rerun() else {
        let (fixture, _) = stage(terminal::PROBE);
        let objects = dev_shell_inputs(
            &fixture.closure,
            &fixture.client,
            &fixture.store,
            &BTreeMap::new(),
            |key| fixture.fetch(key),
        )
        .unwrap();
        let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
        let output = plan.capture_setup(&fixture.prefix).unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    };
    terminal::check(&shown, 1);
}

#[test]
fn environment_capture_refuses_an_old_bash_and_inputs_relocate_for_the_host() {
    let (fixture, _) = stage("set -eu\nexport answer=40 PATH=\"$nativeBuildInputs\"\n");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let parent = fixture.prefix.parent().unwrap();
    let inputs = parent.join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    // The fixture's shell is macOS's own Bash 3.2, which lacks `${name@a}`.
    // stdenv's Bash is newer. Capture fails closed after relocating.
    let result = plan.environment_reused_trusted(&inputs, &fixture.prefix);
    assert!(
        matches!(&result, Err(BuildError::Failed(status)) if status.code() == Some(125)),
        "{result:?}"
    );
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
    assert!(inputs.read_dir().unwrap().next().is_some());

    let host = parent.join("h");
    fs::DirBuilder::new().mode(0o700).create(&host).unwrap();
    let report = plan.relocate_inputs(&host, &host).unwrap();
    report.verify_at(&host).unwrap();
    let mut relocated: Vec<_> = report
        .objects
        .iter()
        .map(|object| object.source.store_path.as_str())
        .collect();
    relocated.sort();
    let mut expected: Vec<_> = plan.inputs().map(|o| o.store_path.as_str()).collect();
    expected.sort();
    assert_eq!(relocated, expected);
}

#[test]
fn reused_inputs_capture_the_setup_environment_as_data() {
    let (mut fixture, _) = stage(
        "set -eu\nexport answer=40 PATH=\"$nativeBuildInputs\"\n\
         export LEAKED=\"$PWD/lib\"\nlocal_only=1\nphaseFunction() { :; }\n",
    );
    let root = fixture.closure.drv_path.clone();
    let env = &mut fixture.closure.derivations.get_mut(&root).unwrap().json["env"];
    let tool = env["nativeBuildInputs"].as_str().unwrap().to_owned();
    let hook = |tool: &str| format!("PATH={tool}/bin:$PATH # '{tool}'\ncat \"{tool}\"/x");
    env["shellHook"] = hook(&tool).into();
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let env = plan.capture_env_reused(&inputs, &fixture.prefix).unwrap();
    let inputs = inputs.to_str().unwrap();
    // Store paths name the reused inputs, which stay on the host.
    assert!(env.variables["PATH"].starts_with(inputs), "{env:?}");
    assert!(env.variables["stdenv"].starts_with(inputs), "{env:?}");
    assert_eq!(env.variables["answer"], "40");
    assert_eq!(env.variables["storeHint"], "/nix/store/");
    for name in ["LEAKED", "BIN_DIR", "out", "HOME", "TMPDIR"] {
        assert!(!env.variables.contains_key(name), "{name}: {env:?}");
    }
    assert!(env.dropped.iter().any(|name| name == "LEAKED"));
    assert!(!env.variables.contains_key("local_only"));
    assert!(env.functions.contains("phaseFunction"), "{env:?}");
    // The hook runs on the host too, so it names the same directory.
    assert_eq!(env.hook, Some(hook(&env.variables["nativeBuildInputs"])));
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
    assert_eq!(
        plan.capture_env_reused(Path::new(inputs), &fixture.prefix)
            .unwrap(),
        env
    );
}

/// What a cache signed is in a directory that other shells use too.
#[test]
fn a_capture_finds_its_inputs_in_two_directories() {
    let (fixture, _) = stage("set -eu\nexport PATH=\"$nativeBuildInputs\" STORE=\"$NIX_STORE\"\n");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    // Names in the shared directory need a short path.
    let temp = TempDir::from(
        tempfile::Builder::new()
            .prefix("s")
            .rand_bytes(5)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/private/tmp")
            .unwrap(),
    );
    let root = temp.path().to_owned();
    let private = |name: &str| {
        let dir = root.join(name);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    };
    let (share, state, stage) = (private("s"), private("m"), private("t"));
    assert!(plan.shared_objects_by_closure(&share).is_err());
    let plan = plan.with_signed(&objects);
    let shared = plan.shared_objects_by_closure(&share).unwrap();
    let wanted = shared
        .objects()
        .map(|(o, _)| o.store_path.clone())
        .collect();
    shared.relocate(&wanted, &stage).unwrap();
    for (_, path) in shared.objects() {
        let staged = stage.join(path.file_name().unwrap());
        jdix_core::sealed::rename_path_noreplace(&staged, path).unwrap();
    }
    assert!(shared.check(&state, false).unwrap().is_empty());
    let inputs = private("i");
    // The directory for the build is apart from both, and the inputs from the originals.
    let original = plan.inputs().next().unwrap().path.clone();
    for (inputs, scratch) in [
        (&inputs, &inputs),
        (&inputs, &share),
        (&original, &fixture.prefix),
    ] {
        assert!(matches!(
            plan.capture_env_beside(&shared, inputs, &root, scratch),
            Err(BuildError::Invalid(_))
        ));
        assert_eq!(share.read_dir().unwrap().count(), shared.objects().count());
    }
    assert_eq!(inputs.read_dir().unwrap().count(), 0);
    let capture = || plan.capture_env_beside(&shared, &inputs, &root, &fixture.prefix);
    let env = capture().unwrap();
    assert_eq!(env.variables["STORE"], root.to_str().unwrap());
    assert!(Path::new(&env.variables["PATH"]).starts_with(&share));
    assert_eq!(inputs.read_dir().unwrap().count(), 0);
    assert_eq!(capture().unwrap(), env);
}

#[test]
fn a_capture_tells_a_failed_setup_from_what_failed_before_it() {
    let (fixture, _) = stage("echo broken >&2; exit 81");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let error = plan
        .capture_env_reused(&inputs, &fixture.prefix)
        .unwrap_err();
    assert!(error.to_string().contains("81): broken"), "{error}");
    assert!(error.may_have_started_setup(), "{error}");
    let error = plan.capture_env_reused(&inputs, &inputs).unwrap_err();
    assert!(!error.may_have_started_setup(), "{error}");
}

/// The Linux tests have the same for every way to run setup.
#[test]
fn a_capture_has_a_limit() {
    let (mut fixture, _) =
        stage("if [[ -n ${SIZE-} ]]; then printf -v BIG '%*s' \"$SIZE\" ''; export BIG; fi\n");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let mut capture = |size: usize| {
        let drv_path = fixture.closure.drv_path.clone();
        let root = fixture.closure.derivations.get_mut(&drv_path).unwrap();
        root.json["env"]["SIZE"] = size.to_string().into();
        let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
        plan.capture_env_reused(&inputs, &fixture.prefix)
    };
    capture(63 << 20).unwrap();
    let error = capture(64 << 20).unwrap_err();
    assert!(error.may_have_started_setup());
    assert!(
        error.to_string().contains("leaves more than 64 MiB"),
        "{error}"
    );
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
}

/// An attribute that every check for reuse refuses stands in for the label that macOS gives
/// the files of a downloaded terminal.
#[test]
fn inputs_that_can_not_be_reused_still_give_an_environment() {
    let (fixture, _) = stage("set -eu\nexport answer=40 PATH=\"$nativeBuildInputs\"\n");
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let flags = rustix::fs::XattrFlags::empty();
    rustix::fs::setxattr(&inputs, "user.label", b"x", flags).unwrap();
    assert!(matches!(
        plan.capture_env_reused(&inputs, &fixture.prefix),
        Err(BuildError::Io(_))
    ));
    assert_eq!(inputs.read_dir().unwrap().count(), 0);
    let env = plan
        .capture_env_relocated(&inputs, &fixture.prefix)
        .unwrap();
    assert!(
        env.variables["PATH"].starts_with(inputs.to_str().unwrap()),
        "{env:?}"
    );
    assert_eq!(env.variables["answer"], "40");
    let relocated = tree_state(&inputs);
    assert!(relocated.len() > 4);
    // Nothing takes them for another capture.
    assert!(matches!(
        plan.capture_env_reused(&inputs, &fixture.prefix),
        Err(BuildError::Io(_))
    ));
    assert!(matches!(
        plan.capture_env_relocated(&inputs, &fixture.prefix),
        Err(BuildError::Invalid(_))
    ));
    assert_eq!(tree_state(&inputs), relocated);
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
}

/// macOS has only Bash 3.2, which a capture refuses, and its
/// sandbox hides the libraries of a package manager's Bash.
#[test]
#[ignore = "requires MISE_PKG_TEST_BASH pointing to a trusted Bash 4.4 or later that links only macOS's own libraries"]
fn captures_the_environment_setup_left_without_running_the_hook() {
    use crate::{DevEnvironment, ShellVariable};
    let bash = std::env::var("MISE_PKG_TEST_BASH").expect("MISE_PKG_TEST_BASH");
    let (fixture, _) = stage_bash(
        &bash,
        r#"
# Setup sees the hook as data, and may extend it.
[[ $shellHook == "exit 77" && $HOME == /homeless-shelter ]]
shellHook+="; echo from-setup"
[[ ! -r /etc/hosts && $PWD == "$NIX_BUILD_TOP" ]]
export PATH="$nativeBuildInputs"
export LEAKED="-I$PWD/include"
plain=$'two\nlines \\ $PATH'
declare -a list=('a b' '' "$PWD/x")
declare -a none=()
declare -A map=([@]=at ['a b']="$out")
eval "greet() { cd $PWD; }"
trap 'echo debug-trap' DEBUG
echo setup-diagnostic
"#,
        &[("sh", true)],
    );
    let objects = dev_shell_inputs(
        &fixture.closure,
        &fixture.client,
        &fixture.store,
        &BTreeMap::new(),
        |key| fixture.fetch(key),
    )
    .unwrap();
    let plan = DevShellPlan::new(&fixture.closure, &objects).unwrap();
    let inputs = fixture.prefix.parent().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let capture = || -> (DevEnvironment, String) {
        let environment = plan
            .environment_reused_trusted(&inputs, &fixture.prefix)
            .unwrap();
        // Nothing is left of the directory that the values name.
        assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
        let out = &environment.outputs["out"];
        let root = &fixture.closure.derivations[&fixture.closure.drv_path];
        assert_eq!(environment.outputs.len(), 1);
        assert_eq!(out.store_path, root.outputs["out"]);
        let build = out.path.strip_suffix("/out").unwrap().to_owned();
        assert!(Path::new(&build).starts_with(&fixture.prefix), "{build}");

        let variables = &environment.variables;
        let exported = |value: &str| ShellVariable::Exported(value.into());
        for name in ["HOME", "PWD", "NIX_BUILD_TOP", "TMPDIR", "TEMP"] {
            assert_eq!(variables[name], exported(&build), "{name}");
        }
        assert_eq!(variables["out"], exported(&out.path));
        assert_eq!(variables["BIN_DIR"], exported(&format!("{}/bin", out.path)));
        assert_eq!(variables["LEAKED"], exported(&format!("-I{build}/include")));
        assert_eq!(variables["shellHook"], exported("exit 77; echo from-setup"));
        assert_eq!(variables["IN_NIX_SHELL"], exported("pure"));
        assert_eq!(variables["storeHint"], exported("/nix/store/"));
        // The inputs already have their paths on the host.
        for name in ["PATH", "stdenv", "NIX_STORE"] {
            let ShellVariable::Exported(path) = &variables[name] else {
                panic!("{name}: {:?}", variables[name]);
            };
            assert!(Path::new(path).starts_with(&inputs), "{name}: {path}");
            assert!(Path::new(path).is_dir(), "{name}: {path}");
        }
        assert_eq!(
            variables["plain"],
            ShellVariable::Var("two\nlines \\ $PATH".into())
        );
        assert_eq!(
            variables["list"],
            ShellVariable::Array(vec!["a b".into(), "".into(), format!("{build}/x")])
        );
        assert_eq!(variables["none"], ShellVariable::Array(vec![]));
        assert_eq!(
            variables["map"],
            ShellVariable::Associative(BTreeMap::from([
                ("@".into(), "at".into()),
                ("a b".into(), out.path.clone()),
            ]))
        );
        for internal in ["RANDOM", "BASHPID", "mise_dev_argv", "mise_capture_fd"] {
            assert!(!variables.contains_key(internal), "{internal}");
        }
        assert_eq!(
            environment.functions,
            BTreeMap::from([("greet".into(), format!("{{ \n    cd {build}\n}}"))])
        );
        (environment, build)
    };
    let (_, first) = capture();
    // The second one reuses the inputs, in another directory.
    let (_, second) = capture();
    assert_ne!(first, second);
}
