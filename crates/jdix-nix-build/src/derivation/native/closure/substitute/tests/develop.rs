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
    let bash = crate::sandbox::signed_copy("/bin/bash");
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
    let (fixture, _) = stage(
        "set -eu\nexport answer=40 PATH=\"$nativeBuildInputs\"\n\
         export LEAKED=\"$PWD/lib\"\nlocal_only=1\nphaseFunction() { :; }\n",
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
    assert_eq!(env.hook.as_deref(), Some("exit 77"));
    assert_eq!(fixture.prefix.read_dir().unwrap().count(), 0);
    assert_eq!(
        plan.capture_env_reused(Path::new(inputs), &fixture.prefix)
            .unwrap(),
        env
    );
}
