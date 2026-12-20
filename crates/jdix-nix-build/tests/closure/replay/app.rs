//! A static fixture builder copies a dynamically linked command to a file
//! output and its shared library to a sibling directory output. The loader
//! lives in a third, signed store object. No system directory is mounted.
use super::*;
use jdix_nix_build::{AppProgram, Installable};
use std::path::Path;

const FLAKE: &str = r#"{
  outputs = { self }: let
    system = "x86_64-linux";
    boot = derivation { inherit system; name = "boot"; builder = "/unused"; };
    runtime = derivation { inherit system; name = "runtime"; builder = "/unused"; };
    shell = "${boot}/bin/sh";
    stdenv = derivation { inherit system shell; name = "stdenv"; builder = shell; };
    pkg = derivation {
      inherit system stdenv boot runtime;
      name = "local-app";
      builder = shell;
      outputs = [ "out" "bin" ];
    };
  in {
    apps.x86_64-linux.default = { type = "app"; program = "${pkg.bin}"; };
  };
}"#;

const BUILDER: &str = r#"
#include <stdlib.h>
#include <stdio.h>
#include <sys/stat.h>
static void copy(const char *src, const char *dst) {
    FILE *in = fopen(src, "rb"), *out = fopen(dst, "wb");
    if (!in || !out) exit(2);
    int c;
    while ((c = fgetc(in)) != EOF) if (fputc(c, out) == EOF) exit(3);
    if (ferror(in) || fclose(out) || chmod(dst, 0755)) exit(4);
}
int main(void) {
    char app[512], lib[512], target[512];
    snprintf(app, sizeof app, "%s/app", getenv("boot"));
    snprintf(lib, sizeof lib, "%s/libtest.so", getenv("boot"));
    snprintf(target, sizeof target, "%s/libtest.so", getenv("out"));
    if (mkdir(getenv("out"), 0755)) return 1;
    copy(app, getenv("bin"));
    copy(lib, target);
    return 0;
}
"#;

const APP: &str = r#"
#include <string.h>
#include <stdlib.h>
#include <unistd.h>
extern int answer(void);
int main(int argc, char **argv) {
    if (argc != 4 || strcmp(argv[0], argv[1]) || strcmp(argv[3], "$(exit 99)")) return 1;
    if (!access(argv[2], F_OK) || !access("/usr/bin", F_OK) || !access("/etc/passwd", F_OK)) return 2;
    if (strcmp(getenv("HOME"), "/tmp") || !access(argv[0], W_OK)) return 3;
    return answer();
}
"#;

fn compile(dir: &Path, name: &str, source: &str, args: &[&str]) -> Node {
    fs::write(dir.join("fixture.c"), source).unwrap();
    let status = Command::new("cc")
        .current_dir(dir)
        .args(["fixture.c", "-o", name])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
    Node::File(fs::read(dir.join(name)).unwrap(), true)
}

#[test]
#[ignore = "requires Linux Bubblewrap, cc with static glibc and the system x86-64 loader"]
fn sandboxed_local_app_uses_only_its_original_runtime_closure() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), FLAKE).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let inputs = root.fetch::<io::Empty>(|_| panic!()).unwrap();
    let resolved = root
        .resolve_installable(&inputs, "x86_64-linux", Installable::App(None))
        .unwrap();
    let closure = &resolved.closure;
    let app = AppProgram::new(&resolved).unwrap();
    assert_eq!(app.output(), "bin");
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["boot"].as_str().unwrap();
    let runtime = env["runtime"].as_str().unwrap();
    let out = &closure.outputs()["out"];
    let builder = compile(dir.path(), "sh", BUILDER, &["-static", "-s"]);
    let library = compile(
        dir.path(),
        "libtest.so",
        "int answer(void) { return 37; }",
        &["-shared", "-fPIC"],
    );
    let command = compile(
        dir.path(),
        "app",
        APP,
        &[
            "-L.",
            "-ltest",
            &format!("-Wl,--dynamic-linker,{runtime}/loader,-rpath,{out}:{runtime}"),
        ],
    );
    let mut cache = FakeCache::new();
    cache.add(
        boot,
        Node::Dir(vec![
            ("bin", Node::Dir(vec![("sh", builder)])),
            ("app", command),
            ("libtest.so", library),
        ]),
        &[],
    );
    cache.add(
        runtime,
        Node::Dir(vec![
            (
                "loader",
                Node::File(fs::read("/lib64/ld-linux-x86-64.so.2").unwrap(), true),
            ),
            (
                "libc.so.6",
                Node::File(fs::read("/lib/x86_64-linux-gnu/libc.so.6").unwrap(), true),
            ),
        ]),
        &[],
    );
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[boot]);
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root
        .plan_recorded(
            closure,
            app.output(),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |k| cache.fetch(k),
        )
        .unwrap();
    assert_eq!(plan.plan().builds(), [closure.drv_path.as_str()]);
    let (package, receipt) = plan.realize_trusted().unwrap();
    let program = package.sandboxed_app(&resolved).unwrap();
    let args = [app.store_path(), boot, "$(exit 99)"];
    assert_eq!(program.status_trusted(&args).unwrap().code(), Some(37));

    let path = dir.path().join("receipt");
    let pin = receipt.publish(&path).unwrap();
    assert!(LocalBuildReceipt::open(&path, [0; 32]).is_err());
    let receipt = LocalBuildReceipt::open(&path, pin).unwrap();
    let replay = || {
        receipt.restore_package(
            &root,
            closure,
            app.output(),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
        )
    };
    let mut wrong = resolved.clone();
    wrong.program = Some(out.to_owned());
    assert!(
        matches!(replay().unwrap().sandboxed_app(&wrong), Err(BuildError::Invalid(reason)) if reason.contains("does not match"))
    );
    let mut replaced = resolved.clone();
    replaced.closure.imported_outputs.insert(
        runtime.to_owned(),
        crate::node_nar_hash(&crate::Node::File(b"different".to_vec(), false)),
    );
    assert!(replay().unwrap().sandboxed_app(&replaced).is_err());
    let mut escaped = resolved.clone();
    escaped.program = Some(format!("{}/../other", app.store_path()));
    assert!(replay().unwrap().sandboxed_app(&escaped).is_err());
    let program = replay().unwrap().sandboxed_app(&resolved).unwrap();
    let mut child = program.spawn_trusted(&args).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(37));
    assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);

    let signed = dirs.store.join(base(runtime));
    let hidden = dirs.store.join("withheld");
    fs::rename(&signed, &hidden).unwrap();
    assert!(replay().is_err());
    fs::rename(hidden, signed).unwrap();

    let lib = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(out)).join("libtest.so"))
        .find(|p| p.is_file())
        .unwrap();
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&lib, b"changed").unwrap();
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(replay().is_err());
}
