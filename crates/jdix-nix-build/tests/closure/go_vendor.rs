use super::*;
use command_fds::{CommandFdExt, FdMapping};
use jdix_nix_build::{CachedProgram, GoVendorLimits, LocalFlake, PublicGoProxy};
use jdix_store::source::{nar_from_files, nar_hash};
use std::{process::Command, time::Duration};

#[path = "go_vendor/generalized.rs"]
mod generalized;
#[path = "go_vendor/recorded.rs"]
mod recorded;

const MODULES: &[u8] = b"example.org/module\n";

fn fixture() -> (LocalFlake, FlakeClosure, String, Vec<u8>) {
    select("default", "")
}

fn select(attribute: &str, sums: &str) -> (LocalFlake, FlakeClosure, String, Vec<u8>) {
    let output = nar_from_files([("modules.txt", MODULES, false)]).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let arch = if std::env::consts::ARCH == "aarch64" {
        "arm64"
    } else {
        "amd64"
    };
    let flake = r#"{
      outputs = { self }: let
          go = derivation { name = "go-fixture"; system = "SYSTEM"; builder = "/unused"; };
          goModules = derivation {
            name = "example-go-modules";
            system = "SYSTEM";
            builder = "/unused";
            src = ./.;
            outputHash = "HASH";
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
            nativeBuildInputs = [ go ];
            modRoot = "./";
            CGO_ENABLED = "0";
            GOOS = "linux";
            GOARCH = "__ARCH__";
            buildPhase = "go mod vendor";
          };
          boot = derivation { name = "boot"; system = "SYSTEM"; builder = "/unused"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; system = "SYSTEM"; inherit shell; builder = shell; };
        in {
          packages.SYSTEM.default = goModules;
          packages.SYSTEM.package = derivation {
            name = "example"; system = "SYSTEM";
            inherit goModules stdenv;
            src = ./.;
            builder = shell;
            args = [ "-ec" ''
              IFS= read -r module < "$goModules/modules.txt"
              echo "$module" > "$out"
            '' ];
          };
        };
    }"#
    .replace("SYSTEM", &system)
    .replace("__ARCH__", arch)
    .replace("HASH", &nar_hash(&output));
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    fs::write(dir.path().join("go.sum"), sums).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let sources = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();
    let closure = root.closure(&sources, &system, attribute).unwrap();
    let toolchain = closure
        .derivations
        .values()
        .find(|node| node.json["name"] == "go-fixture")
        .unwrap()
        .outputs["out"]
        .clone();
    (root, closure, toolchain, output)
}

fn proxy() -> jdix_nix_build::GoProxyInput {
    PublicGoProxy::new([])
        .unwrap()
        .prepare_offline::<io::Empty>("", Default::default(), |_| panic!("no module inputs"))
        .unwrap()
}

fn tool(dirs: &Dirs, path: &str, program: &[u8], shell: Option<&[u8]>) -> CachedProgram {
    let mut cache = FakeCache::new();
    let refs = if let Some(shell) = shell {
        populate(&mut cache, shell, &[BUSYBOX]);
        &[BUSYBOX][..]
    } else {
        &[]
    };
    cache.add(
        path,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("go", Node::File(program.to_vec(), true))]),
        )]),
        refs,
    );
    CachedProgram::stage_recorded(
        path,
        Some(Path::new("bin/go")),
        &dirs.store,
        &[&cache.client()],
        |_, key| cache.fetch(key),
    )
    .unwrap()
    .unwrap()
    .0
}

#[test]
fn rejects_a_toolchain_outside_the_declared_vendor_inputs() {
    let (root, closure, _, _) = fixture();
    let dirs = Dirs::new();
    let tool = tool(&dirs, TOOL, b"not executed", None);
    let result = root.vendor_go_modules_trusted(
        &closure,
        &closure.drv_path,
        &tool,
        &proxy(),
        (&dirs.store, &dirs.builds),
        GoVendorLimits::default(),
    );
    assert!(
        matches!(&result, Err(BuildError::Invalid(message)) if
        message.contains("not a declared input")),
        "{:?}",
        result.err()
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn runs_the_vetted_vendor_command_and_checks_the_fixed_output() {
    const CHILD: &str = "MISE_PKG_TEST_GO_VENDOR_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let sentinel = fs::File::open("/dev/null").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "go_vendor::runs_the_vetted_vendor_command_and_checks_the_fixed_output",
            ])
            .env(CHILD, "1")
            .fd_mappings(vec![FdMapping {
                parent_fd: sentinel.into(),
                child_fd: 117,
            }])
            .unwrap()
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    assert!(Path::new("/proc/self/fd/117").exists());
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let (root, closure, go, expected) = fixture();
    let dirs = Dirs::new();
    let output = closure.outputs()["out"].clone();
    let script = format!(
        r#"#!{BUSYBOX}/bin/sh
set -eu
test "$1 $2 $3 $4" = 'mod vendor -o /output/vendor'
test "$PWD" = /project
test "$GOPROXY" = file:///proxy
test "$GOVCS" = '*:off'
test "$GOTOOLCHAIN" = local
test -z "${{MISE_PKG_TEST_STATIC_SH+x}}"
test -z "${{MISE_PKG_TEST_GO_VENDOR_CHILD+x}}"
test ! -e /usr/bin
test ! -e /etc/shadow
test -f /project/flake.nix
test ! -e /proc/self/fd/117
test ! -e /proc/self/fd/3
test ! -e /proc/self/fd/4
# Each file fits individually. Together they exceed the 1 MiB output mount.
printf '%786432s' x >/output/a
if (printf '%786432s' x >/output/b) 2>/dev/null; then exit 35; fi
: >/output/a
test "$(ulimit -t)" -eq 45
test "$(ulimit -c)" -eq 0
if ( : > /project/flake.nix ) 2>/dev/null; then exit 33; fi
if ( : > /proxy/file ) 2>/dev/null; then exit 34; fi
{BUSYBOX}/bin/mkdir "$4"
printf 'example.org/module\n' > "$4/modules.txt"
"#
    );
    let tool = tool(&dirs, &go, script.as_bytes(), Some(&shell));
    let proxy = proxy();
    let work = tempfile::tempdir().unwrap();
    let limits = GoVendorLimits {
        work_bytes: (1 << 20) + 1,
        ..GoVendorLimits::default()
    };
    let rejected = root.vendor_go_modules_trusted(
        &closure,
        &closure.drv_path,
        &tool,
        &proxy,
        (&dirs.store, work.path()),
        GoVendorLimits {
            work_bytes: 1,
            ..limits
        },
    );
    assert!(matches!(rejected, Err(BuildError::Invalid(message)) if message.contains("tmpfs")));
    assert!(!dirs.store.join(base(&output)).exists());
    assert_eq!(work.path().read_dir().unwrap().count(), 0);
    let result = root
        .vendor_go_modules_trusted(
            &closure,
            &closure.drv_path,
            &tool,
            &proxy,
            (&dirs.store, work.path()),
            limits,
        )
        .unwrap();
    assert_eq!(result.store_path, output);
    assert_eq!(result.nar, expected);
    assert_eq!(work.path().read_dir().unwrap().count(), 0);

    let wrong = script.replace("example.org/module", "example.org/changed");
    let slow = format!("#!{BUSYBOX}/bin/sh\nwhile :; do :; done\n");
    for (script, limits, expected_error) in [
        (wrong, limits, io::ErrorKind::InvalidData),
        (
            slow,
            GoVendorLimits {
                wall_time: Duration::from_millis(100),
                ..limits
            },
            io::ErrorKind::TimedOut,
        ),
    ] {
        let dirs = Dirs::new();
        let tool = self::tool(&dirs, &go, script.as_bytes(), Some(&shell));
        let error = root.vendor_go_modules_trusted(
            &closure,
            &closure.drv_path,
            &tool,
            &proxy,
            (&dirs.store, work.path()),
            limits,
        );
        assert!(matches!(error, Err(BuildError::Io(err)) if err.kind() == expected_error));
        assert!(!dirs.store.join(base(&output)).exists());
        assert_eq!(work.path().read_dir().unwrap().count(), 0);
    }
}
