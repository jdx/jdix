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
    let mut fixture = Fixture::new();
    let root = fixture._tmp.path().canonicalize().unwrap();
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
        nar_from_files([
            ("bash", bash.as_slice(), true),
            ("chmod", chmod.as_slice(), true),
        ])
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

mod snapshot;
