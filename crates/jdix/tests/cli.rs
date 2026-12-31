//! End-to-end tests of the `jdix` binary against a synthetic flake and a
//! signed `file://` binary cache. Offline, without Nix, and without running
//! any builder: every package is substituted.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod builders;
mod checks;
mod documentation;
mod evaluations;
// Only a debug build can leave what an earlier version does.
#[cfg(debug_assertions)]
mod fhs;
mod go_proxy;
#[cfg(target_os = "linux")]
mod gpu;
mod ifd;
mod inputs;
#[cfg(target_os = "macos")]
mod interrupt;
mod large;
mod many;
mod mcp;
mod offline;
mod pinned;
mod rebuilds;
mod records;
mod shared_files;
mod sharing;
mod shells;
#[cfg(target_os = "macos")]
#[path = "../../jdix-nix-build/tests/support/signed.rs"]
mod signed;
mod support;
mod trust;
mod untracked;
mod used;
mod waiting;

#[cfg(target_os = "macos")]
use signed::signed_copy;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use support::{
    Fixture, HELLO, Node, UNTRUSTED, assert_failure, assert_success, fail_tree, hello_tree, stderr,
    stdout, system,
};

/// Build `attr` without a link and return the one realised path.
fn build_path(fx: &Fixture, attr: &str) -> PathBuf {
    let out = fx
        .shim()
        .args(["build", attr, "--no-link", "--print-out-paths"])
        .output()
        .unwrap();
    assert_success(&out);
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    PathBuf::from(lines[0])
}

fn run_hello(path: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(path.join("bin/hello"))
        .args(args)
        .env_clear()
        .output()
        .unwrap();
    assert_success(&out);
    stdout(&out)
}

#[test]
fn version_names_the_program() {
    let fx = Fixture::new();
    let out = fx.jdix().arg("--version").output().unwrap();
    assert_success(&out);
    assert_eq!(
        stdout(&out),
        format!("jdix {} (Nix 2.36 compatible)\n", env!("CARGO_PKG_VERSION"))
    );
    for out in [
        fx.nix().arg("--version").output().unwrap(),
        fx.shim().arg("--version").output().unwrap(),
    ] {
        assert_success(&out);
        assert_eq!(stdout(&out), "nix (Nix) 2.36.1\n");
    }
}

/// Release builds are profiled on this workload, so it must keep evaluating.
/// The expected paths are the ones that Nix 2.36.1 computes for it.
#[test]
fn pgo_training_workload_evaluates_like_nix() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/pgo/train.sh");
    let out = std::process::Command::new(script)
        .arg(env!("CARGO_BIN_EXE_jdix"))
        .output()
        .unwrap();
    assert_success(&out);
    let expected = [
        "fszh3nayfi4ikjymwsli3630x5hw6rzr-all-1",
        "zir7ngfzp78s1s5gpx2j1vfhjmlzjrny-system-1",
        "3dk7da552mfqaffcnwqzd5f4m1ffyzl2-all-1",
        "rs335hd6r0jk8hvw8q6pjj1q8s9c7gfa-system-1",
        "xp2yg1bxhhrig00dm0ri1laljs7w8dy2-all-1",
        "48088wdgslww8rmnlvz74wqjk4lw2lp5-system-1",
    ]
    .map(|name| format!("/nix/store/{name}.drv\n"));
    assert_eq!(stdout(&out), expected.concat());
}

#[test]
fn usage_errors() {
    let fx = Fixture::new();
    let out = fx.shim().args(["build", "--frobnicate"]).output().unwrap();
    assert_failure(
        &out,
        1,
        "error: unrecognised flag '--frobnicate'\nTry 'nix --help' for more information.\n",
    );
    let out = fx.nix().args(["build", "--frobnicate"]).output().unwrap();
    assert_failure(
        &out,
        1,
        "error: unrecognised flag '--frobnicate'\nTry 'nix --help' for more information.\n",
    );
    let out = fx
        .shim()
        .args(["flake", "lock", "--impure", "."])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        "error: jdix does not support '--impure' for this command yet: only evaluating commands read the environment\n",
    );
    let out = fx.shim().arg("frobnicate").output().unwrap();
    assert_failure(
        &out,
        1,
        "error: 'frobnicate' is not a recognised command\nTry 'nix --help' for more information.\n",
    );
}

#[test]
fn eval_values() {
    let fx = Fixture::new();
    let eval = |args: &[&str]| {
        let out = fx.shim().arg("eval").args(args).output().unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), "");
        stdout(&out)
    };
    assert_eq!(eval(&[".#number"]), "42\n");
    assert_eq!(eval(&[".#greeting"]), "\"hi\"\n");
    assert_eq!(eval(&["--raw", ".#greeting"]), "hi");
    assert_eq!(
        eval(&["--json", ".#set"]),
        "{\"a\":1,\"b\":[true,null,\"x\"]}\n"
    );
    assert_eq!(eval(&["--expr", "1 + 1"]), "2\n");
    let lazy = r#"{ outPath = "ok"; ignored = throw "unused"; }"#;
    assert_eq!(eval(&["--json", "--expr", lazy]), "\"ok\"\n");
    assert_eq!(eval(&["--raw", "--expr", lazy]), "ok");
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("plain.nix"), "{ a = 1; }").unwrap();
    fs::write(dir.path().join("main.nix"), "import ./plain.nix").unwrap();
    let file = |name: &str| dir.path().join(name).display().to_string();
    assert_eq!(eval(&["-f", &file("plain.nix"), "a"]), "1\n");
    assert_eq!(eval(&["-f", &file("main.nix")]), "{ a = 1; }\n");
    assert_eq!(eval(&["-f", &file("main.nix"), "a"]), "1\n");

    // Subdirectory imports (default.nix), sibling relative imports, readFile, and real paths.
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/val.nix"), "7").unwrap();
    fs::write(
        dir.path().join("sub/default.nix"),
        "{ v = import ./val.nix; text = builtins.readFile ../data.txt; }",
    )
    .unwrap();
    fs::write(dir.path().join("data.txt"), "hello").unwrap();
    fs::write(dir.path().join("sub-main.nix"), "import ./sub").unwrap();
    assert_eq!(
        eval(&["-f", &file("sub-main.nix")]),
        "{ text = \"hello\"; v = 7; }\n"
    );
    fs::write(dir.path().join("path.nix"), "./plain.nix").unwrap();
    let real_plain = fs::canonicalize(dir.path().join("plain.nix")).unwrap();
    assert_eq!(
        eval(&["-f", &file("path.nix")]),
        format!("{}\n", real_plain.display())
    );
    let real_dir = fs::canonicalize(dir.path()).unwrap();

    // Interpolated relative import, dirOf returning a path, and path concatenation.
    fs::write(
        dir.path().join("interp.nix"),
        "let name = \"val\"; in import ./sub/${name}.nix",
    )
    .unwrap();
    assert_eq!(eval(&["-f", &file("interp.nix")]), "7\n");
    fs::write(
        dir.path().join("dirof.nix"),
        "{ isPath = builtins.isPath (builtins.dirOf ./sub/val.nix); imported = (import (builtins.dirOf ./sub/val.nix)).v; }",
    )
    .unwrap();
    assert_eq!(
        eval(&["-f", &file("dirof.nix")]),
        "{ imported = 7; isPath = true; }\n"
    );
    fs::write(
        dir.path().join("concat.nix"),
        "import (./sub + \"/val.nix\")",
    )
    .unwrap();
    assert_eq!(eval(&["-f", &file("concat.nix")]), "7\n");

    // Archive-independent builtins remain available in local mode.
    fs::write(
        dir.path().join("builtins.nix"),
        "{ ctx = builtins.getContext \"x\"; has = builtins.hasContext \"x\"; ph = builtins.isString (builtins.placeholder \"out\"); pos = (builtins.unsafeGetAttrPos \"a\" { a = 1; }).line; tf = builtins.isFunction builtins.toFile; w = builtins.warn \"msg\" 42; }",
    )
    .unwrap();
    assert_eq!(
        eval(&["-f", &file("builtins.nix")]),
        "{ ctx = { }; has = false; ph = true; pos = 1; tf = true; w = 42; }\n"
    );

    // Ordinary string coercion / interpolation of local paths.
    fs::write(
        dir.path().join("coerce.nix"),
        "{ interp = \"${./plain.nix}\"; root = \"${./.}\"; }",
    )
    .unwrap();
    assert_eq!(
        eval(&["-f", &file("coerce.nix")]),
        format!(
            "{{ interp = \"{}\"; root = \"{}\"; }}\n",
            real_plain.display(),
            real_dir.display()
        )
    );

    // Relative paths cannot escape the file's directory via `..` or symlinks.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.nix"), "\"nope\"").unwrap();
    fs::write(
        dir.path().join("escape.nix"),
        format!(
            "import ../{}/secret.nix",
            outside.path().file_name().unwrap().to_str().unwrap()
        ),
    )
    .unwrap();
    let out = fx
        .shim()
        .args(["eval", "-f", &file("escape.nix")])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            outside.path().join("secret.nix"),
            dir.path().join("link.nix"),
        )
        .unwrap();
        fs::write(dir.path().join("symlink.nix"), "import ./link.nix").unwrap();
        let out = fx
            .shim()
            .args(["eval", "-f", &file("symlink.nix")])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
    }

    // --expr remains independent of any directory.
    let out = fx
        .shim()
        .args(["eval", "--expr", "import ./plain.nix"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let drv = eval(&["--raw", ".#hello.drvPath"]);
    assert!(
        drv.starts_with("/nix/store/") && drv.ends_with(".drv"),
        "{drv}"
    );
}

#[test]
fn build_and_run_name_missing_attributes() {
    let fx = Fixture::new();
    let sys = system();
    let url = fx.flake_url();
    let out = fx.shim().args(["build", ".#nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!(
            "error: flake '{url}' does not provide attribute 'packages.{sys}.nope', \
             'legacyPackages.{sys}.nope' or 'nope'\n"
        )
    );
    let out = fx.shim().args(["run", ".#nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!(
            "error: flake '{url}' does not provide attribute 'apps.{sys}.nope', \
             'packages.{sys}.nope', 'legacyPackages.{sys}.nope' or 'nope'\n"
        )
    );
}

/// Run `command` in a flake with these outputs. The last line of its message.
fn suggestion(outputs: &str, command: &[&str]) -> Option<String> {
    let fx = Fixture::new();
    let (this, other) = match system().contains("darwin") {
        true => (system(), "x86_64-linux".to_owned()),
        false => (system(), "aarch64-darwin".to_owned()),
    };
    let outputs = outputs.replace("@THIS@", &this).replace("@OTHER@", &other);
    let flake = format!(
        r#"{{ outputs = {{ self }}: let
          tool = derivation {{ name = "tool"; system = "{this}"; builder = "/none"; }};
          pkgs = {{ hello = tool; helm = tool; "a.b" = tool; inner.jq = tool; }};
          each = f: builtins.listToAttrs (map (name: {{ inherit name; value = f name; }})
            [ "{other}" ]);
          stop = throw "evaluated for a suggestion";
        in {{ {outputs} }}; }}"#
    );
    fs::write(fx.flake.join("flake.nix"), flake).unwrap();
    let command: Vec<_> = (command.iter())
        .map(|word| word.replace("@THIS@", &this))
        .collect();
    let out = fx.jdix().args(&command).output().unwrap();
    assert_eq!(
        (out.status.code(), stdout(&out)),
        (Some(1), String::new()),
        "{command:?}"
    );
    let text = stderr(&out);
    assert!(!text.contains("evaluated for a suggestion"), "{text}");
    let last = text.lines().last()?.strip_prefix("  ")?.trim_start();
    Some(last.replace(&other, "OTHER").replace(&this, "THIS"))
}

#[test]
fn a_wrong_name_gets_a_suggestion() {
    let here = "packages.@THIS@ = pkgs // { broken = stop; };";
    let both = "packages.@THIS@ = pkgs; packages.@OTHER@ = { mac-only = stop; };
        devShells.@THIS@ = { ci = tool; };";
    let made = "packages = each (_: stop);";
    let cases: &[(&str, &[&str], Option<&str>)] = &[
        (
            here,
            &["build", ".#helo"],
            Some("did you mean hello or helm?"),
        ),
        (here, &["build", ".#helllo"], Some("did you mean hello?")),
        (
            here,
            &["build", "--json", ".#helllo"],
            Some("did you mean hello?"),
        ),
        (here, &["eval", ".#helllo"], Some("did you mean hello?")),
        (here, &["run", ".#helllo"], Some("did you mean hello?")),
        (here, &["build", ".#brokn"], Some("did you mean broken?")),
        (
            here,
            &["build", ".#inner.jqq"],
            Some("did you mean inner.jq?"),
        ),
        (
            here,
            &["build", ".#inne.jq"],
            Some("did you mean inner.jq?"),
        ),
        (here, &["build", ".#\"a.c\""], Some("did you mean \"a.b\"?")),
        (
            here,
            &["build", ".#package.@THIS@.hello"],
            Some("did you mean packages.THIS.hello?"),
        ),
        (here, &["build", ".#unrelated"], None),
        (both, &["develop", ".#cj"], None),
        (both, &["develop", ".#helllo"], Some("did you mean hello?")),
        (
            both,
            &["build", ".#mac-only"],
            Some("mac-only exists only for OTHER"),
        ),
        // Another one could have it too, but isn't evaluated.
        (
            "packages.@OTHER@ = { mac-only = stop; }; packages.riscv64-linux = stop;",
            &["build", ".#mac-only"],
            Some("mac-only exists for OTHER"),
        ),
        // Neither can one that jdix doesn't know be ruled out.
        (
            "packages.@OTHER@.hi1 = stop; packages.aarch64_be-linux.hi1 = stop;",
            &["build", ".#hi1"],
            Some("hi1 exists for OTHER"),
        ),
        (
            "packages.@OTHER@.zz = stop; packages.x86_64-solaris.hi1 = stop;",
            &["build", ".#hi1"],
            None,
        ),
        // The groups have different systems.
        (
            "packages.@OTHER@.zz = stop; legacyPackages.riscv64-linux.yy = stop;",
            &["build", ".#hi1"],
            None,
        ),
        // That is no system.
        ("packages.foo-bar = { x = stop; };", &["build", ".#x"], None),
        ("packages.foo-bar = stop;", &["build", ".#x"], None),
        (
            "packages.@OTHER@.default = stop;",
            &["build"],
            Some("the default exists only for OTHER"),
        ),
        // Not evaluated for the other system, so only the systems are known.
        (
            made,
            &["build", ".#hello"],
            Some("the flake has packages only for OTHER"),
        ),
        // A name in the flake itself.
        (
            "packages.@THIS@.default = pkgs.helllo;",
            &["build"],
            Some("did you mean hello?"),
        ),
        (
            "packages.@THIS@.default = with pkgs; helllo;",
            &["build"],
            Some("did you mean hello?"),
        ),
        (
            "packages.@THIS@.default = let mytool = tool; in with pkgs; mytol;",
            &["build"],
            Some("did you mean mytool?"),
        ),
        (
            "packages.@THIS@.default = with pkgs; ({ mytool }: mytol) { mytool = stop; };",
            &["build"],
            Some("did you mean mytool?"),
        ),
        (
            "packages.@THIS@ = { inherit (pkgs) helllo; };",
            &["build", ".#helllo"],
            Some("did you mean hello?"),
        ),
        (
            "packages.@THIS@.default = (pkgs // { ${builtins.fromJSON ''\"hell\\u001bo\"''} = 1; }).hellxo;",
            &["build"],
            Some("did you mean hello?"),
        ),
    ];
    for (outputs, command, expected) in cases {
        let found = suggestion(outputs, command);
        assert_eq!(found.as_deref(), *expected, "{outputs} {command:?}");
    }
}

#[test]
fn eval_missing_attribute() {
    let fx = Fixture::new();
    let out = fx.shim().args(["eval", ".#nope"]).output().unwrap();
    let sys = system();
    assert_failure(
        &out,
        1,
        &format!(
            "error: flake '{}' does not provide attribute 'packages.{sys}.nope', 'legacyPackages.{sys}.nope' or 'nope'\n",
            fx.flake_url()
        ),
    );
}

#[test]
fn build_substitutes_and_reuses_the_realised_path() {
    substitutes_and_reuses(&Fixture::cached());
}

/// The other tests run in memory if they can, so this one covers a file system
/// that people have their store on.
#[test]
fn build_works_on_the_disk() {
    substitutes_and_reuses(&Fixture::on_disk().with_packages());
}

fn substitutes_and_reuses(fx: &Fixture) {
    let path = build_path(fx, ".#hello");
    let root = fx.canonical_root();
    assert!(
        path.starts_with(&root),
        "{} not under {}",
        path.display(),
        root.display()
    );
    let logical = fx.out_path("hello");
    // The relocated path keeps the logical path's length.
    assert_eq!(path.as_os_str().len(), logical.len());
    assert_eq!(run_hello(&path, &["a", "b"]), format!("{HELLO} a b\n"));
    assert_eq!(build_path(fx, ".#hello"), path);
    assert_eq!(fx.prefixes().len(), 1);
    // The default package is the same output.
    assert_eq!(build_path(fx, "."), path);
}

#[test]
fn build_links_result_and_prints_json() {
    let fx = Fixture::cached();
    let out = fx.shim().args(["build", ".#hello"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "");
    let link = fx.flake.join("result");
    let target = fs::read_link(&link).unwrap();
    assert!(
        target.starts_with(fx.canonical_root()),
        "{}",
        target.display()
    );
    assert_eq!(run_hello(&link, &[]), format!("{HELLO}\n"));

    let out = fx
        .shim()
        .args(["build", ".#hello", "--json", "--no-link"])
        .output()
        .unwrap();
    assert_success(&out);
    let drv = fx.eval_raw(".#hello.drvPath");
    assert_eq!(
        stdout(&out),
        format!(
            "[{{\"drvPath\":\"{drv}\",\"outputs\":{{\"out\":\"{}\"}}}}]\n",
            target.display()
        )
    );

    // An out link elsewhere points at the same path.
    let other = fx.base.join("elsewhere");
    let out = fx
        .shim()
        .args(["build", ".#hello", "--out-link"])
        .arg(&other)
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(fs::read_link(&other).unwrap(), target);
}

/// `run` keeps the whole package, not only the program that it starts.
#[test]
fn a_store_path_is_the_package_after_run() {
    let fx = Fixture::cached();
    assert_success(&fx.jdix().args(["run", ".#hello"]).output().unwrap());
    let logical = fx.out_path("hello");
    let find = || {
        let shell = fx.shim().args(["shell", &logical, "-c", "hello"]).output();
        assert_eq!(stdout(&shell.unwrap()).trim(), HELLO);
        let built = fx.jdix().args(["build", &logical]).output().unwrap();
        let path = PathBuf::from(stdout(&built).trim());
        assert!(path.join("bin/hello").is_file(), "{}", path.display());
        path
    };
    let path = find();
    // As jdix 1.6.0 and earlier wrote it.
    let marker = path.ancestors().nth(2).unwrap().join("marker.json");
    let text = fs::read_to_string(&marker).unwrap();
    let mut old: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(old["path"], path.to_str().unwrap());
    old["path"] = path.join("bin/hello").to_str().unwrap().into();
    fs::write(&marker, old.to_string()).unwrap();
    assert_eq!(find(), path);
}

#[test]
fn run_passes_arguments_and_exit_status() {
    let fx = Fixture::cached();
    let out = fx
        .shim()
        .args(["run", ".#hello", "--", "arg", "--flag"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{HELLO} arg --flag\n"));

    // `fail` has no app: its program is `bin/<pname>`.
    let out = fx.shim().args(["run", ".#fail"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stderr(&out), "failing\n");
}

#[test]
fn shell_puts_packages_on_path() {
    let fx = Fixture::cached();
    let out = fx
        .shim()
        .args(["shell", ".#hello", "-c", "hello", "x"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{HELLO} x\n"));

    let out = fx
        .shim()
        .args(["shell", ".#hello", ".#fail", "-c", "fail"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));

    let out = fx
        .shim()
        .args(["shell", ".#hello", "-c", "does-not-exist"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        "error: unable to execute 'does-not-exist': No such file or directory\n",
    );
}

#[test]
fn gc_keeps_linked_outputs_and_deletes_the_rest() {
    let fx = Fixture::cached();
    let out = fx.shim().args(["build", ".#hello"]).output().unwrap();
    assert_success(&out);
    let link = fx.flake.join("result");
    let target = fs::read_link(&link).unwrap();
    let prefixes = fx.prefixes();
    assert_eq!(prefixes.len(), 1);

    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "0 store paths deleted, 0.0 KiB freed\n");
    assert_eq!(fx.prefixes(), prefixes);
    assert_eq!(run_hello(&link, &[]), format!("{HELLO}\n"));

    fs::remove_file(&link).unwrap();
    // A dry run changes nothing, not even the record of the removed link.
    let records = || fs::read_dir(fx.root.join("roots")).unwrap().count();
    assert_eq!(records(), 1);
    let out = fx
        .shim()
        .args(["store", "gc", "--dry-run"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stdout(&out),
        format!("{}\n1 store paths would be deleted\n", fx.out_path("hello"))
    );
    assert_eq!(records(), 1);
    assert_eq!(fx.prefixes(), prefixes);
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert_eq!(records(), 0);
    let text = stdout(&out);
    assert!(
        text.starts_with("1 store paths deleted, ") && text.ends_with(" freed\n"),
        "{text}"
    );
    assert!(
        stderr(&out).contains(&format!("deleting '{}'", fx.out_path("hello"))),
        "{}",
        stderr(&out)
    );
    assert!(fx.prefixes().is_empty());
    assert!(!target.exists());

    // The saved receipt replays into a fresh prefix.
    let path = build_path(&fx, ".#hello");
    assert_eq!(run_hello(&path, &[]), format!("{HELLO}\n"));

    // A receipt that no longer replays is set aside, and the output is
    // substituted afresh.
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert!(fx.prefixes().is_empty());
    let runtime = fx.root.join("runtime");
    fs::rename(runtime.join("store"), fx.base.join("old-runtime-store")).unwrap();
    let path = build_path(&fx, ".#hello");
    assert_eq!(run_hello(&path, &[]), format!("{HELLO}\n"));
}

#[test]
fn gc_leaves_prefixes_in_use() {
    let fx = Fixture::cached();
    build_path(&fx, ".#hello");
    let prefixes = fx.prefixes();
    assert_eq!(prefixes.len(), 1);

    // A process that uses the prefix, such as a program jdix ran, holds a
    // shared lock on it.
    let held = fs::File::open(&prefixes[0]).unwrap();
    let held = jdix_core::FileLock::shared(held).unwrap();
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "0 store paths deleted, 0.0 KiB freed\n");
    assert_eq!(fx.prefixes(), prefixes);

    drop(held);
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert!(stdout(&out).starts_with("1 store paths deleted, "));
    assert!(fx.prefixes().is_empty());

    // A program jdix starts keeps the prefixes it uses until it exits.
    build_path(&fx, ".#hello");
    let out = fx
        .shim()
        .args(["shell", ".#hello", "-c", "sh", "-c", "\"$0\" nix store gc"])
        .arg(env!("CARGO_BIN_EXE_jdix"))
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "0 store paths deleted, 0.0 KiB freed\n");
    assert_eq!(fx.prefixes().len(), 1);

    // Its helper lets go once the program has exited.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let out = fx.shim().args(["store", "gc"]).output().unwrap();
        assert_success(&out);
        if stdout(&out).starts_with("1 store paths deleted, ") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{}", stdout(&out));
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(fx.prefixes().is_empty());
}

#[test]
fn wipe_history_needs_the_profile_directory() {
    let fx = Fixture::new();
    let profile = fx.base.join("missing-dir/flake-profile");
    let out = fx
        .shim()
        .args(["profile", "wipe-history", "--profile"])
        .arg(&profile)
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        &format!(
            "error: opening lock file \"{}.lock\": No such file or directory\n",
            profile.display()
        ),
    );
}

/// As upstream: with no generation links there is nothing to remove, so a
/// missing or dangling profile succeeds and no lock file is left.
#[test]
fn wipe_history_without_generations_succeeds() {
    let fx = Fixture::new();
    let dir = fx.base.join("profiles");
    fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink("/nowhere", dir.join("dangling")).unwrap();
    for name in ["missing", "dangling"] {
        let out = fx
            .shim()
            .args(["profile", "wipe-history", "--profile"])
            .arg(dir.join(name))
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), "");
    }
    let mut left: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["dangling"]);
}

#[test]
fn wipe_history_keeps_every_link_without_a_current_generation() {
    let fx = Fixture::new();
    let dir = fx.base.join("profiles");
    fs::create_dir(&dir).unwrap();
    let profile = dir.join("flake-profile");
    fs::write(dir.join("flake-profile.lock"), "").unwrap();
    for n in 1..=2 {
        std::os::unix::fs::symlink("/nowhere", dir.join(format!("flake-profile-{n}-link")))
            .unwrap();
    }
    let wipe = || {
        fx.shim()
            .args(["profile", "wipe-history", "--profile"])
            .arg(&profile)
            .output()
            .unwrap()
    };
    let links = || {
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with("-link"))
            .collect();
        names.sort();
        names
    };
    // No profile link, then one that names no generation.
    let out = wipe();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("reading profile link"),
        "{}",
        stderr(&out)
    );
    std::os::unix::fs::symlink("elsewhere", &profile).unwrap();
    let out = wipe();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(links(), ["flake-profile-1-link", "flake-profile-2-link"]);

    fs::remove_file(&profile).unwrap();
    std::os::unix::fs::symlink("flake-profile-2-link", &profile).unwrap();
    assert_success(&wipe());
    assert_eq!(links(), ["flake-profile-2-link"]);
}

#[cfg(target_os = "linux")]
fn is_static_elf(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return false;
    }
    let phoff = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes(bytes[54..56].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(bytes[56..58].try_into().unwrap()) as usize;
    if phentsize < 4 || phnum == 0 {
        return false;
    }
    for i in 0..phnum {
        let Some(off) = phoff.checked_add(i * phentsize) else {
            return false;
        };
        let Some(ptype) = bytes.get(off..off + 4) else {
            return false;
        };
        if u32::from_le_bytes(ptype.try_into().unwrap()) == 3 {
            // PT_INTERP: dynamically linked.
            return false;
        }
    }
    true
}

fn sandbox_shell() -> Option<Vec<u8>> {
    let reason = match jdix_nix_build::check_sandbox() {
        Ok(jdix_nix_build::SandboxCheck::Verified) => None,
        Ok(other) => Some(format!("{other:?}")),
        Err(err) => Some(err.to_string()),
    };
    if let Some(reason) = reason {
        support::skipped(&format!("no build sandbox: {reason}"));
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        Some(signed_copy("/bin/dash"))
    }
    #[cfg(target_os = "linux")]
    {
        let candidates = [
            std::env::var_os("MISE_PKG_TEST_STATIC_SH").map(PathBuf::from),
            Some(PathBuf::from("/usr/bin/busybox")),
            Some(PathBuf::from("/bin/busybox")),
        ];
        for path in candidates.into_iter().flatten() {
            if let Ok(bytes) = fs::read(&path)
                && is_static_elf(&bytes)
            {
                return Some(bytes);
            }
        }
        support::skipped("no static BusyBox");
        None
    }
}

#[test]
fn offline_cache_miss_fails_closed() {
    let fx = Fixture::new();
    more_packages(&fx);
    let drv = fx.eval_raw(".#src.drvPath");
    let expected = format!(
        "these 1 paths will be fetched by pinned hash:\n  {drv}\n\
         error: fetching https://example.invalid/src: cannot download 'https://example.invalid/src' in offline mode\n"
    );
    let out = fx
        .shim()
        .args(["build", ".#src", "--offline", "--no-link"])
        .output()
        .unwrap();
    assert_failure(&out, 1, &expected);
    assert!(fx.prefixes().is_empty());

    // A substituter directory that does not exist is a miss too.
    fs::remove_dir(&fx.cache).unwrap();
    let out = fx
        .shim()
        .args(["build", ".#src", "--offline", "--no-link"])
        .output()
        .unwrap();
    assert_failure(&out, 1, &expected);

    // Offline, a network substituter is a miss rather than a failed download.
    let out = fx
        .shim()
        .args(["build", ".#src", "--offline", "--no-link"])
        .args(["--option", "substituters", "https://cache.invalid"])
        .output()
        .unwrap();
    assert_failure(&out, 1, &expected);
}

#[test]
fn offline_local_build_succeeds_with_cached_sources_and_fails_on_uncached() {
    let Some(shell_bytes) = sandbox_shell() else {
        return;
    };
    let fx = Fixture::new();
    let body = b"cached-offline-body\n";
    let body_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(body))
    };
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen(
            "      fail = mk",
            &format!(
                r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      cachedSrc = derivation {{
        name = "cached-src";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/cached" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{body_hash}";
      }};
      uncachedSrc = derivation {{
        name = "uncached-src";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/missing" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{body_hash}";
      }};
      local = derivation {{
        name = "local-${{hello.name}}";
        inherit system stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" "IFS= read -r line < \"$1\"; printf '%s\\n' \"$line\" > \"$out\"" "_" "${{cachedSrc}}" ];
      }};
      needsUncached = derivation {{
        name = "needs-uncached-${{hello.name}}";
        inherit system stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" "IFS= read -r line < \"$1\"; printf '%s\\n' \"$line\" > \"$out\"" "_" "${{uncachedSrc}}" ];
      }};
      fail = mk"#
            ),
            1,
        )
        .replacen(
            "inherit hello fail;",
            "inherit hello fail sh stdenv cachedSrc uncachedSrc local needsUncached;",
            1,
        );
    fs::write(&path, text).unwrap();

    fx.publish(
        "sh",
        &support::Node::Dir(vec![(
            "bin",
            support::Node::Dir(vec![("sh", support::Node::File(shell_bytes, true))]),
        )]),
        &fx.trusted,
    );
    fx.publish("stdenv", &support::Node::Dir(vec![]), &fx.trusted);
    fx.publish(
        "cachedSrc",
        &support::Node::File(body.to_vec(), false),
        &fx.trusted,
    );

    // Offline cache miss on `.#local` builds locally using the cached builder
    // and fixed-output source, while treating the remote substituter as a miss.
    let substituters = format!("https://cache.invalid file://{}", fx.cache.display());
    let out = fx
        .shim()
        .args([
            "build",
            ".#local",
            "--offline",
            "--no-link",
            "--print-out-paths",
        ])
        .args(["--option", "substituters", &substituters])
        .output()
        .unwrap();
    assert_success(&out);
    let built_path = PathBuf::from(stdout(&out).trim());
    assert_eq!(fs::read(&built_path).unwrap(), body);

    // An uncached fixed-output dependency fails closed naming the missing URL.
    let out = fx
        .shim()
        .args(["build", ".#needsUncached", "--offline", "--no-link"])
        .args(["--option", "substituters", &substituters])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains(
            "error: fetching https://example.invalid/missing: cannot download 'https://example.invalid/missing' in offline mode"
        ),
        "{err}"
    );
}

#[test]
fn untrusted_signature_fails_closed() {
    let fx = Fixture::new();
    let untrusted = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    fx.publish("hello", &hello_tree(), &untrusted);
    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link", "--print-out-paths"])
        .output()
        .unwrap();
    // A signature from an unknown key is never a miss that a local build
    // could answer.
    assert_failure(
        &out,
        1,
        &format!(
            "error: binary cache: {}: no valid trusted signature\n",
            fx.out_path("hello")
        ),
    );
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn tampered_nar_fails_closed() {
    let fx = Fixture::new();
    fx.publish("fail", &fail_tree(), &fx.trusted);
    // Swap in other contents under the signed NAR's name.
    let nar = fs::read_dir(fx.cache.join("nar"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&nar).unwrap();
    let at = bytes.windows(6).position(|w| w == b"exit 3").unwrap();
    bytes[at + 5] = b'0';
    fs::write(&nar, bytes).unwrap();
    let out = fx
        .shim()
        .args(["build", ".#fail", "--no-link"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        &format!(
            "error: binary cache: private store {}: SHA-256 mismatch\n",
            fx.out_path("fail")
        ),
    );
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn dry_run_reports_what_would_be_built() {
    let fx = Fixture::new();
    let drv = fx.eval_raw(".#hello.drvPath");
    let logical = fx.out_path("hello");
    let out = fx
        .shim()
        .args(["build", ".#hello", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        format!("this derivation will be built:\n  {drv}\n")
    );
    let json = format!("[{{\"drvPath\":\"{drv}\",\"outputs\":{{\"out\":\"{logical}\"}}}}]\n");
    assert_eq!(stdout(&out), json);

    fx.publish("hello", &hello_tree(), &fx.trusted);
    let out = fx
        .shim()
        .args(["build", ".#hello", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!((stderr(&out).as_str(), stdout(&out)), ("", json.clone()));
    // A dry run realises nothing.
    assert!(fx.prefixes().is_empty());

    // A store path is checked as a build would check it.
    let out = fx
        .shim()
        .args(["build", &logical, "--dry-run"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        &format!(
            "error: path '{logical}' is not valid in jdix's store; build it from its flake first\n"
        ),
    );
    let path = build_path(&fx, ".#hello");
    let out = fx
        .shim()
        .args(["build", &logical, "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stdout(&out),
        format!(
            "[{{\"drvPath\":\"\",\"outputs\":{{\"out\":\"{}\"}}}}]\n",
            path.display()
        )
    );

    // A build would reuse the realised output, or replay its receipt once
    // collected, without the cache's narinfo.
    for entry in fs::read_dir(&fx.cache).unwrap() {
        let entry = entry.unwrap().path();
        if entry.extension().is_some_and(|e| e == "narinfo") {
            fs::remove_file(entry).unwrap();
        }
    }
    let dry_run = || {
        let out = fx
            .shim()
            .args(["build", ".#hello", "--dry-run", "--json"])
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!((stderr(&out).as_str(), stdout(&out)), ("", json.clone()));
    };
    dry_run();
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert!(fx.prefixes().is_empty());
    dry_run();
}

#[test]
fn several_installables_keep_their_order() {
    let fx = Fixture::cached();
    more_packages(&fx);
    let build = |args: &[&str]| fx.shim().arg("build").args(args).output().unwrap();
    let (hello, fail) = (build_path(&fx, ".#hello"), build_path(&fx, ".#fail"));

    let out = build(&[
        ".#fail",
        ".#hello",
        ".#fail",
        "--no-link",
        "--print-out-paths",
    ]);
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    assert_eq!(
        stdout(&out),
        format!(
            "{}\n{}\n{}\n",
            fail.display(),
            hello.display(),
            fail.display()
        )
    );

    // Failures to evaluate, parse, open and look up, between two builds.
    let missing = "/nix/store/00000000000000000000000000000000-absent";
    let system = system();
    let nope = |name: &str| {
        format!(
            "error: flake '{}' does not provide attribute 'packages.{system}.{name}', \
             'legacyPackages.{system}.{name}' or '{name}'\n",
            fx.flake_url()
        )
    };
    let absent = format!(
        "error: path '{missing}' is not valid in jdix's store; build it from its flake first\n"
    );
    let mixed = [
        ".#hello",
        ".#nope",
        missing,
        ".#gone",
        ".#fail",
        "--no-link",
        "--print-out-paths",
    ];
    let out = build(&[&mixed[..], &["--keep-going"]].concat());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!("{}{absent}{}", nope("nope"), nope("gone"))
    );
    assert_eq!(
        stdout(&out),
        format!("{}\n{}\n", hello.display(), fail.display())
    );
    // Without it, only the first failure is reported.
    assert_failure(&build(&mixed), 1, &nope("nope"));

    // A dry run stops at the first failure and lists in order.
    assert_failure(
        &build(&[".#src", ".#gone", ".#nope", "--dry-run", "--keep-going"]),
        1,
        &nope("gone"),
    );
    let drv = |name: &str| fx.eval_raw(&format!(".#{name}.drvPath"));
    let out = build(&[
        ".#src",
        ".#hello",
        ".#multi",
        ".#src",
        "--dry-run",
        "--json",
    ]);
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        format!(
            "these 2 derivations will be built:\n  {}\n  {}\n",
            drv("src"),
            drv("multi")
        )
    );
    let text = stdout(&out);
    let at = |name: &str| text.find(&drv(name)).unwrap();
    assert!(
        at("src") < at("hello") && at("hello") < at("multi"),
        "{text}"
    );
    assert!(text.rfind(&drv("src")).unwrap() > at("multi"), "{text}");
}

/// NixOS systems recurse past the evaluator's standard limits.
#[test]
fn every_command_evaluates_deep_recursion() {
    const LIMIT: &str = "exceeds evaluator limits";
    let fx = Fixture::new();
    let path = fx.flake.join("flake.nix");
    let deep = r#"(let f = n: if n == 0 then "" else f (n - 1) + ""; in f 1000)"#;
    let text = fs::read_to_string(&path).unwrap().replacen(
        "number = 42;",
        &format!(
            r#"number = 42;
      nested = {deep};
      packages.${{system}} = {{ inherit hello fail; default = hello;
        deep = mk "deep${{{deep}}}" {{ }}; }};
      devShells.${{system}}.default = builtins.seq {deep} (throw "past the deep value");
      endless = let f = n: 1 + f n; in f 0;"#
        ),
        1,
    );
    let start = text.find("      packages.${system} = {\n").unwrap();
    let end = start + text[start..].find("};\n").unwrap() + 3;
    fs::write(&path, format!("{}{}", &text[..start], &text[end..])).unwrap();

    assert_eq!(fx.eval_raw(".#nested"), "");
    let file = fx.base.join("deep.nix");
    fs::write(&file, deep).unwrap();
    for args in [
        &["eval", "--raw", "--expr", deep][..],
        &["eval", "--raw", "-f", file.to_str().unwrap()],
        &["build", ".#deep", ".#hello", "--dry-run"],
    ] {
        assert_success(&fx.shim().args(args).output().unwrap());
    }
    // A shell needs a build, which not every machine can run. This one stops
    // right after the recursion.
    let out = fx
        .shim()
        .args(["print-dev-env", "--offline"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("past the deep value"), "{err}");

    // Recursion without an end still stops.
    let out = fx.shim().args(["eval", ".#endless"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(LIMIT), "{}", stderr(&out));
}

/// Several evaluations at once need several stacks. Where a limit on address
/// space has no room for them, they run one after another.
#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn evaluations_that_do_not_fit_at_once_take_turns() {
    let fx = Fixture::new();
    let flake = r#"{ outputs = { self }: { packages.@SYSTEM@ = builtins.listToAttrs (map (n: {
        name = "p${toString n}";
        value = derivation {
            name = "p${toString n}";
            system = "@SYSTEM@";
            builder = "/bin/sh";
            sum = builtins.foldl' (a: b: a + b) n (builtins.genList (x: x) 20000);
        };
    }) (builtins.genList (n: n) 8)); }; }"#;
    let flake = flake.replace("@SYSTEM@", &support::system());
    fs::write(fx.flake.join("flake.nix"), flake).unwrap();
    // Two stacks of 1,280 MiB, and the program.
    let limit = format!("ulimit -v {} && exec \"$@\"", 3600 << 10);
    let out = fx
        .command("/bin/sh")
        .args(["-c", &limit, "sh", env!("CARGO_BIN_EXE_jdix")])
        .args(["build", "--dry-run"])
        .args((0..8).map(|n| format!(".#p{n}")))
        .output()
        .unwrap();
    assert_success(&out);
    assert!(stderr(&out).contains("-p7.drv"), "{}", stderr(&out));
}

/// Evaluation reserves a large stack. A host can refuse that.
#[cfg(target_os = "linux")]
#[test]
fn too_little_address_space_for_evaluation_is_named() {
    let fx = Fixture::new();
    // Enough for the program, but not for the stack beside it.
    let stack_mib = if cfg!(debug_assertions) { 1280 } else { 160 };
    let out = fx
        .command("/bin/sh")
        .arg("-c")
        .arg(format!("ulimit -v {} && exec \"$@\"", stack_mib << 10))
        .args(["sh", env!("CARGO_BIN_EXE_jdix"), "eval", "--expr", "1"])
        .output()
        .unwrap();
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("cannot start a thread for evaluation"),
        "{err}"
    );
    assert!(err.contains("ulimit -v"), "{err}");
}

#[test]
fn empty_key_and_substituter_lists() {
    let fx = Fixture::cached();
    let drv = fx.eval_raw(".#hello.drvPath");
    // No trusted key: evaluation works, and every signature is refused.
    let out = fx
        .shim()
        .args(["eval", "--raw", ".#greeting"])
        .args(["--option", "trusted-public-keys", ""])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "hi");
    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link"])
        .args(["--option", "trusted-public-keys", ""])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        &format!(
            "error: binary cache: {}: no valid trusted signature\n",
            fx.out_path("hello")
        ),
    );
    // No substituter: every narinfo is a miss, so the output is built rather
    // than substituted from the cache.
    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link", "--offline"])
        .args(["--option", "substituters", ""])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        !stderr(&out).contains("binary cache"),
        "expected a local build attempt, got: {}",
        stderr(&out)
    );
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
    let out = fx
        .shim()
        .args(["build", ".#hello", "--dry-run"])
        .args(["--option", "substituters", ""])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        format!("this derivation will be built:\n  {drv}\n")
    );
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn a_failing_substituter_passes_to_the_next() {
    if rustix::process::geteuid().is_root() {
        support::skipped("root can read everything");
        return;
    }
    let fx = Fixture::cached();
    // An unreadable cache fails with an error other than a miss.
    let bad = fx.base.join("unreadable-cache");
    fs::create_dir(&bad).unwrap();
    fs::set_permissions(&bad, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let both = format!("file://{} file://{}", bad.display(), fx.cache.display());
    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link", "--print-out-paths"])
        .args(["--option", "substituters", &both])
        .output()
        .unwrap();
    assert_success(&out);
    // Alone, its failure is the error: never a miss that builds.
    let only = format!("file://{}", bad.display());
    let out = fx
        .shim()
        .args(["build", ".#fail", "--no-link", "--offline"])
        .args(["--option", "substituters", &only])
        .output()
        .unwrap();
    fs::set_permissions(&bad, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = stderr(&out);
    assert!(text.contains("Permission denied"), "{text}");
    assert!(!text.contains("offline mode"), "{text}");
}

/// Add `multi`, with outputs `out` and `dev`, and the fixed-output `src`
/// to the fixture's flake. The names are long for the reason given in [support].
fn more_packages(fx: &Fixture) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen(
            "      fail = mk",
            r#"      multi = mk "multi-${hello.name}" { outputs = [ "out" "dev" ]; };
      src = derivation {
        name = "${hello.name}-src";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/src" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
      };
      fail = mk"#,
            1,
        )
        .replacen("inherit hello fail;", "inherit hello fail multi src;", 1);
    assert!(text.contains("multi src;"), "{text}");
    fs::write(&path, text).unwrap();
}

#[test]
fn links_are_named_by_output() {
    let fx = Fixture::new();
    more_packages(&fx);
    fx.publish("multi", &hello_tree(), &fx.trusted);
    fx.publish("multi.dev", &fail_tree(), &fx.trusted);
    let out_path = build_path(&fx, ".#multi^out");
    let dev_path = build_path(&fx, ".#multi^dev");
    let result = fx.flake.join("result");
    let result_dev = fx.flake.join("result-dev");

    // Only `out` goes without a suffix, whatever the outputs' order.
    let out = fx.shim().args(["build", ".#multi^dev"]).output().unwrap();
    assert_success(&out);
    assert_eq!(fs::read_link(&result_dev).unwrap(), dev_path);
    assert!(result.symlink_metadata().is_err());
    fs::remove_file(&result_dev).unwrap();
    let out = fx.shim().args(["build", ".#multi^*"]).output().unwrap();
    assert_success(&out);
    assert_eq!(fs::read_link(&result).unwrap(), out_path);
    assert_eq!(fs::read_link(&result_dev).unwrap(), dev_path);
}

#[test]
fn a_fixed_output_root_comes_from_the_cache_first() {
    let build = |fx: &Fixture, args: &[&str]| {
        let mut jdix = fx.jdix();
        jdix.args(["build", ".#src"]).args(args).output().unwrap()
    };
    let file = |text: &[u8]| Node::File(text.to_vec(), false);
    for args in [&["--no-build"][..], &["--offline"], &[]] {
        let fx = Fixture::new();
        more_packages(&fx);
        fx.publish("src", &file(b""), &fx.trusted);
        // The second build finds what the first one left.
        for _ in 0..2 {
            let out = build(&fx, args);
            assert_success(&out);
            let path = stdout(&out);
            assert_eq!(fs::read(path.trim_end()).unwrap(), b"", "{path}");
            assert!(
                !stderr(&out).contains("will be fetched"),
                "{}",
                stderr(&out)
            );
        }
    }
}

/// Nothing that is wrong with a cache stops a fixed output that its source has. The pinned
/// hash protects the result.
#[test]
fn a_fixed_output_root_is_fetched_if_its_cache_entry_cannot_be_used() {
    let untrusted = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    let other = |fx: &Fixture| fx.publish("src", &Node::File(b"other".into(), false), &fx.trusted);
    let unsigned = |fx: &Fixture| fx.publish("src", &Node::File(vec![], false), &untrusted);
    // The entry is there, but its archive is not.
    let incomplete = |fx: &Fixture| {
        fx.publish("src", &Node::File(vec![], false), &fx.trusted);
        fs::remove_dir_all(fx.cache.join("nar")).unwrap();
    };
    let unreachable = |_: &Fixture| {};
    type Publish<'a> = &'a dyn Fn(&Fixture);
    let cases: [(Publish, &str, Option<&str>); 4] = [
        (&other, "hash mismatch, expected sha256-", None),
        (&unsigned, "signature", None),
        (&incomplete, "", None),
        (&unreachable, "", Some("https://cache.invalid")),
    ];
    for (publish, reason, cache) in cases {
        for (source, no_build, code) in [
            (&b""[..], false, 0),
            // This is a download and no build.
            (b"", true, 0),
            (b"wrong", false, 1),
        ] {
            let fx = Fixture::new();
            more_packages(&fx);
            publish(&fx);
            let ca = fx.base.join("ca.pem");
            let files = [("/src".to_owned(), source.to_vec())];
            let (proxy, _) = inputs::serve_as(&["example.invalid"], files.into(), &ca);
            for run in 0..2 {
                let mut jdix = fx.jdix();
                jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
                if let Some(cache) = cache {
                    jdix.env("NIX_CONFIG", format!("substituters = {cache}"));
                }
                jdix.args(["build", ".#src"]);
                if no_build {
                    jdix.arg("--no-build");
                }
                let out = jdix.output().unwrap();
                let log = stderr(&out);
                assert_eq!(out.status.code(), Some(code), "{log}");
                let warnings: Vec<_> = log
                    .lines()
                    .filter(|line| line.contains("-src from the binary cache: "))
                    .collect();
                // What the first run got comes before any cache.
                if run == 1 && code == 0 {
                    assert!(warnings.is_empty(), "{log}");
                } else {
                    assert_eq!(warnings.len(), 1, "{log}");
                    assert!(warnings[0].contains(reason), "{log}");
                }
                if code == 0 {
                    let path = stdout(&out);
                    assert_eq!(fs::read(path.trim_end()).unwrap(), b"", "{path}");
                }
                // The entry leaves nothing behind.
                assert!(signed_objects(&fx, "-src").is_empty(), "{log}");
            }
        }
    }
}

/// What the shared store and the metadata kept for offline use have of the store paths that
/// end with `name`.
fn signed_objects(fx: &Fixture, name: &str) -> Vec<PathBuf> {
    let runtime = fx.root.join("runtime");
    let entries = |dir: &str| fs::read_dir(runtime.join(dir)).into_iter().flatten();
    let stored = entries("store").filter(|entry| {
        let entry = entry.as_ref().unwrap().file_name();
        entry.to_str().unwrap().ends_with(name)
    });
    let kept = entries("narinfos").filter(|entry| {
        let text = fs::read_to_string(entry.as_ref().unwrap().path()).unwrap();
        text.lines().next().unwrap().ends_with(name)
    });
    stored
        .chain(kept)
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// Packages `local`, which needs the download `src`, and `outer`, which needs `local`. The
/// cache has `entry` for `src`.
fn add_dependency(fx: &Fixture, shell: &[u8], entry: &[u8]) {
    let tree = |body: &[u8]| Node::File(body.to_vec(), true);
    let hash = support::nix32(&<sha2::Sha256 as sha2::Digest>::digest(support::nar(
        &tree(b"right\n"),
    )));
    let directory = |name, node| Node::Dir(vec![(name, node)]);
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let packages = format!(
        r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      src = derivation {{
        name = "${{hello.name}}-src";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/src" ];
        executable = true;
        outputHashMode = "recursive";
        outputHashAlgo = "sha256";
        outputHash = "{hash}";
      }};
      local = derivation {{
        name = "local-${{hello.name}}";
        inherit system stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" "IFS= read -r line < \"$1\"; printf '%s\\n' \"$line\" > \"$out\"" "_" "${{src}}" ];
      }};
      outer = derivation {{
        name = "outer-${{hello.name}}";
        inherit system stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" "IFS= read -r line < \"$1\"; printf '%s\\n' \"$line\" > \"$out\"" "_" "${{local}}" ];
      }};
      fail = mk"#
    );
    let text = text.replacen("      fail = mk", &packages, 1).replacen(
        "inherit hello fail;",
        "inherit hello fail sh stdenv src local outer;",
        1,
    );
    fs::write(&path, text).unwrap();
    let program = directory("bin", directory("sh", tree(shell)));
    fx.publish("sh", &program, &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    fx.publish("src", &tree(entry), &fx.trusted);
}

/// The pin of an archive can be compared with the signed metadata. So a wrong entry for
/// something that a build needs is not downloaded either, and its source is.
#[test]
fn a_dependency_is_fetched_if_its_cache_entry_is_not_what_it_pins() {
    let Some(shell) = sandbox_shell() else {
        return;
    };
    // The caches can also have a package that refers to the entry. It is built then, whether
    // it is what the command asks for or something else needs it.
    let users = [(false, "local"), (true, "local"), (true, "outer")];
    for (entry, warnings) in [(&b"right\n"[..], 0), (b"wrong\n", 1)] {
        for (source, (user, target)) in [true, false]
            .into_iter()
            .flat_map(|source| users.map(|user| (source, user)))
        {
            let fx = Fixture::new();
            add_dependency(&fx, &shell, entry);
            if user {
                let paths = ["local", "src"].map(|name| fx.eval_raw(&format!(".#{name}.outPath")));
                let local = Node::File(format!("{}\n", paths[1]).into_bytes(), false);
                let references = [paths[1].as_str()];
                let name = support::KEY_NAME;
                support::publish_with(&fx.cache, &paths[0], &references, &local, &fx.trusted, name);
            }
            let ca = fx.base.join("ca.pem");
            let files = source.then(|| ("/src".to_owned(), b"right\n".to_vec()));
            let (proxy, requests) =
                inputs::serve_as(&["example.invalid"], files.into_iter().collect(), &ca);
            let mut jdix = fx.jdix();
            jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
            let out = jdix
                .args(["build", &format!(".#{target}")])
                .output()
                .unwrap();
            let log = stderr(&out);
            let built = warnings == 0 || source;
            assert_eq!(out.status.code(), Some(i32::from(!built)), "{log}");
            let warned = log.matches("-src from the binary cache: ").count();
            assert_eq!(warned, warnings, "{log}");
            let refused = log.matches("-directories from the binary cache: ").count();
            assert_eq!(refused, usize::from(user) * warnings, "{log}");
            assert_eq!(requests.lock().unwrap().is_empty(), warnings == 0, "{log}");
            if warnings == 1 {
                assert!(log.contains("but its metadata has sha256-"), "{log}");
                assert!(signed_objects(&fx, "-src").is_empty(), "{log}");
            }
            if built {
                let got = fs::read_to_string(stdout(&out).trim_end()).unwrap();
                // Relocation gives a path another root.
                let cached = user && warnings == 0;
                assert_eq!(got == "right\n", !cached, "{got}");
            }
        }
    }
}

/// The store can have the right output from before. A wrong entry leaves it and its metadata
/// alone, so that it can still be used offline.
#[test]
fn a_wrong_cache_entry_does_not_replace_the_metadata_of_the_right_one() {
    let Some(shell) = sandbox_shell() else {
        return;
    };
    let fx = Fixture::new();
    add_dependency(&fx, &shell, b"right\n");
    let src = fx.eval_raw(".#src.outPath");
    let build = |source: bool| {
        // Another derivation of `local`, with the same `src`.
        let path = fx.flake.join("flake.nix");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replacen("\"local-", "\"local-a", 1)).unwrap();
        let ca = fx.base.join("ca.pem");
        let files = source.then(|| ("/src".to_owned(), b"right\n".to_vec()));
        let files = files.into_iter().collect();
        let (proxy, _) = inputs::serve_as(&["example.invalid"], files, &ca);
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        let out = jdix.args(["build", ".#local"]).output().unwrap();
        assert_success(&out);
        assert_eq!(fs::read(stdout(&out).trim_end()).unwrap(), b"right\n");
        stderr(&out)
    };
    build(false);
    let kept = signed_objects(&fx, "-src");
    assert_eq!(kept.len(), 2, "{kept:?}");
    let narinfo = || {
        let name = format!("{}.narinfo", &src["/nix/store/".len()..][..32]);
        fs::read(fx.root.join("runtime/narinfos").join(name)).unwrap()
    };
    let right = narinfo();
    fx.publish("src", &Node::File(b"wrong\n".to_vec(), true), &fx.trusted);
    let log = build(true);
    assert!(log.contains("-src from the binary cache: "), "{log}");
    assert_eq!(narinfo(), right);
}

/// The same for another package that only the refused one refers to, of which the cache has
/// another build by now. Nothing about that one is wrong but that it isn't installed.
#[test]
fn the_metadata_of_a_package_that_is_not_installed_is_not_kept() {
    let Some(shell) = sandbox_shell() else {
        return;
    };
    let fx = Fixture::new();
    add_dependency(&fx, &shell, b"wrong\n");
    let build = |target: &str| {
        let ca = fx.base.join("ca.pem");
        let files = [("/src".to_owned(), b"right\n".to_vec())];
        let (proxy, _) = inputs::serve_as(&["example.invalid"], files.into(), &ca);
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        let out = jdix.args(["build", target]).output().unwrap();
        assert_success(&out);
        stderr(&out)
    };
    let [other, src, local] = ["hello", "src", "local"].map(|name| fx.out_path(name));
    fx.publish(
        "hello",
        &Node::File(b"one build\n".to_vec(), false),
        &fx.trusted,
    );
    build(".#hello");
    let name = format!("{}.narinfo", &other["/nix/store/".len()..][..32]);
    let kept = fx.root.join("runtime/narinfos").join(name);
    let right = fs::read(&kept).unwrap();

    let file = |text: &str| Node::File(text.as_bytes().to_vec(), false);
    let publish = |path: &str, references: &[&str], tree: &Node| {
        support::publish_with(
            &fx.cache,
            path,
            references,
            tree,
            &fx.trusted,
            support::KEY_NAME,
        );
    };
    publish(&other, &[], &file("another build\n"));
    let mut references = [other.as_str(), src.as_str()];
    references.sort_unstable();
    publish(&local, &references, &file(&references.join("\n")));
    let log = build(".#outer");
    assert!(
        log.contains("-directories from the binary cache: "),
        "{log}"
    );
    assert!(fs::read(&kept).unwrap() == right);
}

/// Over the network, too, the archive of a refused dependency is not asked for.
#[test]
fn the_archive_of_a_refused_dependency_is_not_requested() {
    let Some(shell) = sandbox_shell() else {
        return;
    };
    for (entry, requested) in [(&b"right\n"[..], true), (b"wrong\n", false)] {
        let fx = Fixture::new();
        add_dependency(&fx, &shell, entry);
        let src = fx.out_path("src");
        let narinfo = format!("{}.narinfo", &src["/nix/store/".len()..][..32]);
        let text = fs::read_to_string(fx.cache.join(&narinfo)).unwrap();
        let archive = text.lines().find_map(|line| line.strip_prefix("URL: "));
        let archive = format!("/{}", archive.unwrap());
        let mut files = ifd::cache_files(&fx);
        files.insert("/src".to_owned(), b"right\n".to_vec());
        let ca = fx.base.join("ca.pem");
        let hosts = ["example.invalid", "cache.invalid"];
        let (proxy, requests) = inputs::serve_as(&hosts, files, &ca);
        let public = support::base64(fx.trusted.verifying_key().as_bytes());
        let config = format!(
            "substituters = https://cache.invalid\ntrusted-public-keys = {}:{public}",
            support::KEY_NAME
        );
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .env("NIX_CONFIG", config);
        let out = jdix.args(["build", ".#local"]).output().unwrap();
        assert_success(&out);
        assert_eq!(fs::read(stdout(&out).trim_end()).unwrap(), b"right\n");
        let requests = requests.lock().unwrap();
        let asked = |path: &str| requests.iter().any(|request| request == path);
        assert!(asked(&format!("/{narinfo}")), "{requests:?}");
        assert_eq!(asked(&archive), requested, "{requests:?}");
        assert_eq!(asked("/src"), !requested, "{requests:?}");
    }
}

/// `count` more downloads, `s0` and so on, whose contents are their own names.
fn add_downloads(fx: &Fixture, count: usize) -> Vec<String> {
    let names: Vec<_> = (0..count).map(|i| format!("s{i}")).collect();
    let path = fx.flake.join("flake.nix");
    let defs: String = names
        .iter()
        .map(|name| {
            format!(
                r#"      {name} = derivation {{
        name = "${{hello.name}}-{name}";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/{name}" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = builtins.hashString "sha256" "{name}";
      }};
"#
            )
        })
        .collect();
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen("      fail = mk", &format!("{defs}      fail = mk"), 1)
        .replacen(
            "inherit hello fail;",
            &format!("inherit hello fail {};", names.join(" ")),
            1,
        );
    fs::write(&path, text).unwrap();
    names
}

/// A cache is only a shortcut for a download, so one that fails is asked once in a
/// command, and not at all for what is finished.
#[test]
fn a_failing_cache_is_asked_once_for_all_downloads() {
    let fx = Fixture::new();
    let names = add_downloads(&fx, 3);
    let ca = fx.base.join("ca.pem");
    let mut files: BTreeMap<_, _> = names
        .iter()
        .map(|name| (format!("/{name}"), name.clone().into_bytes()))
        .collect();
    let mut narinfos = Vec::new();
    for name in &names {
        let path = fx.eval_raw(&format!(".#{name}.outPath"));
        narinfos.push(format!("/{}.narinfo", &path["/nix/store/".len()..][..32]));
        files.insert(narinfos.last().unwrap().clone(), b"status: 503".to_vec());
    }
    let hosts = ["example.invalid", "cache.invalid"];
    let (proxy, requests) = inputs::serve_as(&hosts, files, &ca);
    for (asked, warnings) in [(1, 1), (0, 0), (0, 0)] {
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .env("NIX_CONFIG", "substituters = https://cache.invalid")
            .arg("build")
            .args(names.iter().map(|name| format!(".#{name}")));
        let out = jdix.output().unwrap();
        assert_success(&out);
        for (path, name) in stdout(&out).lines().zip(&names) {
            assert_eq!(&fs::read_to_string(path).unwrap(), name);
        }
        let log = stderr(&out);
        let warned = log.matches("from the binary cache: https://cache.invalid: HTTP status 503");
        assert_eq!(warned.count(), warnings, "{log}");
        let requests = std::mem::take(&mut *requests.lock().unwrap());
        let found = requests.iter().filter(|path| narinfos.contains(path));
        assert_eq!(found.count(), asked, "{requests:?}");
        // An edit of something else changes nothing for the downloads. Before the second
        // run there is none.
        if asked == 0 {
            let flake = fx.flake.join("flake.nix");
            let text = fs::read_to_string(&flake).unwrap();
            fs::write(&flake, format!("# edited\n{text}")).unwrap();
        }
    }
}

/// If the source fails as well, the caches get their usual attempts.
#[test]
fn a_failing_cache_is_asked_again_if_the_source_fails() {
    for recovers in [true, false] {
        let fx = Fixture::new();
        let names = add_downloads(&fx, 1);
        fx.publish("s0", &Node::File(b"s0".to_vec(), false), &fx.trusted);
        let path = fx.eval_raw(".#s0.outPath");
        let narinfo = format!("{}.narinfo", &path["/nix/store/".len()..][..32]);
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(fx.cache.join("nar")).unwrap() {
            let entry = entry.unwrap();
            let name = format!("/nar/{}", entry.file_name().to_string_lossy());
            files.insert(name, fs::read(entry.path()).unwrap());
        }
        let text = match recovers {
            true => [b"once: ", &fs::read(fx.cache.join(&narinfo)).unwrap()[..]].concat(),
            false => b"status: 503".to_vec(),
        };
        files.insert(format!("/{narinfo}"), text);
        let ca = fx.base.join("ca.pem");
        let hosts = ["example.invalid", "cache.invalid"];
        let (proxy, requests) = inputs::serve_as(&hosts, files, &ca);
        let conf = fs::read_to_string(fx.config.join("nix.conf")).unwrap_or_default();
        let public = support::base64(fx.trusted.verifying_key().as_bytes());
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .env(
                "NIX_CONFIG",
                format!(
                    "{conf}\nsubstituters = https://cache.invalid\ntrusted-public-keys = {}:{public}",
                    support::KEY_NAME
                ),
            )
            .args(["build", &format!(".#{}", names[0])]);
        let out = jdix.output().unwrap();
        let log = stderr(&out);
        let asked = requests.lock().unwrap();
        let asked = asked.iter().filter(|path| path.contains(&narinfo)).count();
        if recovers {
            assert_success(&out);
            assert_eq!(fs::read(stdout(&out).trim_end()).unwrap(), b"s0");
            assert_eq!(asked, 2, "{log}");
        } else {
            assert_eq!(out.status.code(), Some(1), "{log}");
            let error = log.lines().find(|line| line.starts_with("error: "));
            let error = error.unwrap();
            assert!(error.contains("https://example.invalid/s0"), "{log}");
            assert!(
                error.contains("the binary cache can't be used either: "),
                "{log}"
            );
            assert_eq!(asked, 1 + 5, "{log}");
        }
    }
}

/// Change every file below `dir` that has the contents `was`, and count them.
fn damage_download(dir: &Path, was: &[u8]) -> usize {
    let mut found = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found += damage_download(&entry.path(), was);
        } else if kind.is_file() && fs::read(entry.path()).unwrap() == was {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_file(entry.path()).unwrap();
            fs::write(entry.path(), "damaged").unwrap();
            found += 1;
        }
    }
    found
}

/// The caches are given up if they fail for one download. Another one that they were not
/// asked for yet, as there was an earlier download of it, still gets a request.
#[test]
fn a_damaged_download_can_come_from_a_cache_after_another_one_failed() {
    for reads in [false, true] {
        let fx = Fixture::new();
        add_downloads(&fx, 2);
        let flake = fx.flake.join("flake.nix");
        let text = fs::read_to_string(&flake).unwrap();
        let text = text
            .replacen(
                "      fail = mk",
                "      user = mk \"user-${hello.name}-${builtins.readFile s1}\" { };\n      fail = mk",
                1,
            )
            .replacen("inherit hello fail ", "inherit hello user fail ", 1);
        fs::write(&flake, text).unwrap();
        let ca = fx.base.join("ca.pem");
        let mut files = BTreeMap::from([("/s1".to_owned(), b"s1".to_vec())]);
        let hosts = ["example.invalid", "cache.invalid"];
        let target = if reads { ".#user" } else { ".#s1" };
        let first = if reads { "eval" } else { "build" };
        let (proxy, _) = inputs::serve_as(&hosts, files.clone(), &ca);
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        let attr = if reads { ".#user.outPath" } else { ".#s1" };
        assert_success(&jdix.args([first, attr]).output().unwrap());
        if reads {
            fx.publish("user", &Node::File(b"user".to_vec(), false), &fx.trusted);
        }
        fx.publish("s1", &Node::File(b"s1".to_vec(), false), &fx.trusted);
        let s0 = fx.out_path("s0");
        assert!(damage_download(&fx.root.join("local"), b"s1") > 0);

        let narinfo = format!("/{}.narinfo", &s0["/nix/store/".len()..][..32]);
        files.clear();
        files.insert(narinfo, b"status: 503".to_vec());
        let (proxy, _) = inputs::serve_as(&hosts, files, &ca);
        let public = support::base64(fx.trusted.verifying_key().as_bytes());
        let config = format!(
            "substituters = https://cache.invalid file://{}\ntrusted-public-keys = {}:{public}",
            fx.cache.display(),
            support::KEY_NAME
        );
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .env("NIX_CONFIG", config);
        let out = jdix
            .args(["build", "--keep-going", ".#s0", target])
            .output()
            .unwrap();
        let log = stderr(&out);
        // The first one has no source and no cache.
        assert_eq!(out.status.code(), Some(1), "{log}");
        assert!(log.contains("https://example.invalid/s0"), "{log}");
        let path = stdout(&out);
        assert_eq!(path.lines().count(), 1, "{log}");
        let got = fs::read_to_string(path.trim_end()).unwrap();
        assert_eq!(got, if reads { "user" } else { "s1" });
    }
}

/// The signature makes up for the weak hash, but the contents must match that too.
#[test]
fn a_cached_output_must_match_a_weak_hash() {
    for (algo, hash) in [
        ("sha1", "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
        ("md5", "d41d8cd98f00b204e9800998ecf8427e"),
    ] {
        for (text, code) in [(&b""[..], 0), (b"other", 1)] {
            let fx = Fixture::new();
            more_packages(&fx);
            let path = fx.flake.join("flake.nix");
            let flake = fs::read_to_string(&path).unwrap();
            let flake = flake
                .replace(
                    r#"outputHashAlgo = "sha256""#,
                    &format!(r#"outputHashAlgo = "{algo}""#),
                )
                .replace(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    hash,
                );
            fs::write(&path, flake).unwrap();
            fx.publish("src", &Node::File(text.to_vec(), false), &fx.trusted);
            let out = fx.jdix().args(["build", ".#src"]).output().unwrap();
            let log = stderr(&out);
            assert_eq!(out.status.code(), Some(code), "{algo}: {log}");
            assert_eq!(log.contains("hash mismatch, expected"), code == 1, "{log}");
        }
    }
}

/// However the store keeps the object, a signed entry with the pinned contents is used.
/// Nothing else has them here.
#[test]
fn a_cached_output_is_used_whatever_its_root_is() {
    let file = |executable| Node::File(b"pinned".to_vec(), executable);
    let alone = Node::Dir(vec![("file", file(false))]);
    let cases = [
        ("flat", file(false), true),
        ("recursive", file(false), true),
        ("recursive", file(true), true),
        ("recursive", alone, true),
        ("recursive", Node::Dir(vec![]), true),
        // A flat hash says nothing about these.
        ("flat", file(true), false),
        ("flat", Node::Dir(vec![("file", file(false))]), false),
    ];
    for (mode, tree, found) in cases {
        let fx = Fixture::new();
        more_packages(&fx);
        let hash = match mode {
            "flat" => <sha2::Sha256 as sha2::Digest>::digest(b"pinned"),
            _ => <sha2::Sha256 as sha2::Digest>::digest(support::nar(&tree)),
        };
        let path = fx.flake.join("flake.nix");
        let flake = fs::read_to_string(&path).unwrap();
        let flake = flake
            .replacen(r#""flat""#, &format!(r#""{mode}""#), 1)
            .replacen(
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                &support::nix32(&hash),
                1,
            );
        fs::write(&path, flake).unwrap();
        fx.publish("src", &tree, &fx.trusted);
        for run in ["new", "again", "in the store"] {
            if run == "in the store" {
                // Without its relocated copy, the signed object is used again.
                let prefixes = fx.prefixes();
                assert_eq!(prefixes.is_empty(), !found, "{mode}: {prefixes:?}");
                for prefix in prefixes {
                    let mut chmod = std::process::Command::new("chmod");
                    assert!(
                        chmod
                            .args(["-R", "u+w"])
                            .arg(&prefix)
                            .status()
                            .unwrap()
                            .success()
                    );
                    fs::remove_dir_all(&prefix).unwrap();
                }
            }
            let out = fx
                .jdix()
                .args(["build", "--offline", ".#src"])
                .output()
                .unwrap();
            let log = stderr(&out);
            assert_eq!(out.status.success(), found, "{mode} {run}: {log}");
            let warned = log.contains("-src from the binary cache: ");
            assert_eq!(warned, !found, "{mode} {run}: {log}");
        }
    }
}

/// One that its own builder downloads, as for npm or pnpm.
#[test]
fn a_fixed_output_with_its_own_builder_comes_from_the_cache_first() {
    let tree = |text: &str| Node::Dir(vec![("a", Node::File(text.into(), false))]);
    let hash = support::nix32(&<sha2::Sha256 as sha2::Digest>::digest(support::nar(
        &tree("pinned"),
    )));
    for (text, found) in [("pinned", true), ("other", false)] {
        let fx = Fixture::new();
        more_packages(&fx);
        let path = fx.flake.join("flake.nix");
        let flake = fs::read_to_string(&path).unwrap();
        let flake = flake
            .replacen(
                r#"        __structuredAttrs = true;
        urls = [ "https://example.invalid/src" ];
"#,
                "",
                1,
            )
            .replacen(
                r#"outputHashMode = "flat""#,
                r#"outputHashMode = "recursive""#,
                1,
            )
            .replacen(
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                &hash,
                1,
            );
        assert!(
            flake.contains("recursive") && flake.contains(&hash),
            "{flake}"
        );
        fs::write(&path, flake).unwrap();
        fx.publish("src", &tree(text), &fx.trusted);
        let out = fx
            .jdix()
            .args(["build", "--no-build", ".#src"])
            .output()
            .unwrap();
        assert_eq!(out.status.success(), found, "{}", stderr(&out));
        if !found {
            let log = stderr(&out);
            let error = log.lines().find(|line| line.starts_with("error: "));
            let named = error.is_some_and(|line| line.contains("hash mismatch, expected sha256-"));
            assert!(named, "{log}");
        }
    }
}

#[test]
fn a_fixed_output_root_that_no_cache_has_is_fetched() {
    let fx = Fixture::new();
    more_packages(&fx);
    let drv = fx.eval_raw(".#src.drvPath");
    // Offline, the local fetcher refuses, naming the missing URL.
    let out = fx
        .shim()
        .args(["build", ".#src", "--no-link", "--offline"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        &format!(
            "these 1 paths will be fetched by pinned hash:\n  {drv}\n\
             error: fetching https://example.invalid/src: cannot download 'https://example.invalid/src' in offline mode\n"
        ),
    );
}

/// A flake's cache settings apply only after an explicit trust decision.
/// Publish hello to a second cache and name it, with its key, in the
/// flake's `nixConfig`.
fn other_cache_in_nix_config(fx: &Fixture) {
    let other = fx.base.join("other-cache");
    fs::create_dir(&other).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    fx.publish_to(&other, "hello", &hello_tree(), &key, "other-1");
    let public = support::base64(key.verifying_key().as_bytes());
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap().replacen(
        '{',
        &format!(
            "{{\n  nixConfig = {{\n    extra-substituters = [ \"file://{}\" ];\n    \
             extra-trusted-public-keys = [ \"other-1:{public}\" ];\n    \
             bash-prompt = \"x> \";\n    commit-lock-file-summary = \"s\";\n  }};",
            other.display()
        ),
        1,
    );
    fs::write(&flake, text).unwrap();
}

/// Run each `jdix ...` command of a `a && b` line that jdix printed.
fn run_printed(fx: &Fixture, line: &str) {
    for command in line.trim().split(" && ") {
        let words: Vec<&str> = command.split_whitespace().collect();
        assert_eq!(words[0], "jdix", "{line}");
        let out = fx.jdix().args(&words[1..]).output().unwrap();
        assert_success(&out);
    }
}

#[test]
fn flake_cache_grants_apply_without_the_flag() {
    let fx = Fixture::new();
    other_cache_in_nix_config(&fx);
    let root = fx.flake.display().to_string();

    // A wrong pin names the current one.
    let out = fx
        .jdix()
        .args([
            "trust",
            "--allow",
            &format!("nix-config=sha256:{}", "0".repeat(64)),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let current = err
        .lines()
        .find_map(|line| line.trim().strip_prefix("current: "))
        .unwrap_or_else(|| panic!("{err}"))
        .to_owned();

    // A grant without the project grant does not apply.
    run_printed(&fx, &format!("jdix trust --allow {current}"));
    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link", "--offline"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));

    run_printed(&fx, &format!("jdix trust {root}"));
    let out = fx.jdix().args(["trust", "--show"]).output().unwrap();
    assert_success(&out);
    let shown = stdout(&out);
    assert!(shown.starts_with(&format!("{root}\n")), "{shown}");
    assert!(shown.contains("\n  project  granted "), "{shown}");
    assert!(
        shown.contains(&format!("\n  {current}  granted ")),
        "{shown}"
    );

    let out = fx
        .shim()
        .args([
            "build",
            ".#hello",
            "--no-link",
            "--print-out-paths",
            "--offline",
        ])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        "warning: jdix ignores the flake configuration setting 'commit-lock-file-summary'\n"
    );

    let out = fx.jdix().args(["trust", "--untrust"]).output().unwrap();
    assert_success(&out);
    assert_eq!(
        stdout(&out),
        format!(
            "removed every grant for {root}\nrecorded that {root} is not trusted\nA command that you type there, such as 'jdix dev', trusts it again, and in CI it is trusted for each run. To ignore it for good, run:\n  jdix trust --ignore {root}\n"
        )
    );
}

/// A cache grant for a flake that `dir` selects is pinned to that flake's
/// settings and stored for the source.
#[test]
fn flake_cache_grants_apply_to_the_flake_that_dir_selects() {
    let fx = Fixture::new();
    let top = fs::read(fx.flake.join("flake.nix")).unwrap();
    other_cache_in_nix_config(&fx);
    for source in [fx.flake.clone(), fx.flake.join("N")] {
        let sub = source.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
    }
    fs::write(fx.flake.join("flake.nix"), top).unwrap();
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    for source in [fx.flake.join("N"), fx.flake.clone()] {
        let reference = format!("path:{}?dir=sub", source.display());
        let build = || {
            fx.shim()
                .args(["build", &format!("{reference}#hello"), "--no-link"])
                .arg("--offline")
                .output()
                .unwrap()
        };
        let out = build();
        assert!(
            stderr(&out).contains("ignoring untrusted"),
            "{}",
            stderr(&out)
        );
        let allow = |grant: &str| {
            fx.jdix()
                .args(["trust", "--allow", grant, &reference])
                .output()
                .unwrap()
        };
        let err = stderr(&allow(&format!("nix-config=sha256:{}", "0".repeat(64))));
        let current = err
            .lines()
            .find_map(|line| line.trim().strip_prefix("current: "))
            .unwrap_or_else(|| panic!("{err}"));
        assert_success(&allow("project"));
        assert_success(&allow(current));
        let out = build();
        assert_success(&out);
        assert!(!stderr(&out).contains("untrusted"), "{}", stderr(&out));
        assert!(store.load(&source).unwrap().project().is_some());
        assert!(store.load(&source.join("sub")).unwrap().project().is_none());
        if source != fx.flake {
            assert!(store.load(&fx.flake).unwrap().project().is_none());
        }
    }
}

/// The commands for the caches of a flake that `dir` selects work without
/// showing the password of a cache.
#[test]
fn cache_grants_with_dir_hide_a_password() {
    let fx = Fixture::new();
    let sub = fx.flake.join("sub");
    fs::create_dir(&sub).unwrap();
    let top = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    other_cache_in_nix_config(&fx);
    let text = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let text = text.replacen(
        "extra-substituters = [",
        "extra-substituters = [ \"https://user:SECRET@h.example/c\" \"auto\"",
        1,
    );
    fs::write(sub.join("flake.nix"), text).unwrap();
    fs::write(fx.flake.join("flake.nix"), top).unwrap();
    let reference = format!("path:{}?dir=sub", fx.flake.display());
    let run = |args: &[&str]| {
        let out = fx.jdix().args(args).output().unwrap();
        let text = stdout(&out) + &stderr(&out);
        assert!(!text.contains("SECRET"), "{args:?}: {text}");
        (out.status.success(), text)
    };
    let target = format!("{reference}#hello");
    let build = ["--offline", "ls", &reference];
    let (_, text) = run(&build);
    assert!(text.contains("ignoring"), "{text}");
    let (ok, text) = run(&["trust", "--show", "nix-config", &reference]);
    assert!(text.contains("https://***@h.example/c"), "{ok}: {text}");
    assert!(text.contains("ignoring a cache: "), "{text}");
    let grant = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("current: "))
        .unwrap_or_else(|| panic!("{text}"));
    for grant in ["project", grant] {
        let (ok, text) = run(&["trust", "--allow", grant, &reference]);
        assert!(ok, "{text}");
    }
    let (_, text) = run(&["trust", "--show", &reference]);
    assert!(text.contains("nix-config"), "{text}");
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    assert!(store.load(&fx.flake).unwrap().project().is_some());
    assert!(store.show(&sub).unwrap().is_none());
    let (_, text) = run(&["--offline", "build", &target]);
    // The cache that can't be named is left out, the others are used.
    assert!(text.contains("ignoring a cache of flake"), "{text}");
    assert!(!text.contains("ignoring untrusted"), "{text}");
}

/// Also not the read-only directories of its store.
#[test]
fn a_fixture_leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::cached();
    assert_success(&fx.jdix().args(["run", ".#hello"]).output().unwrap());
    // On the disk a copy will do: jdix would wait for it.
    let disk = Fixture::on_disk();
    let mut copy = std::process::Command::new("cp");
    copy.arg("-Rp").args([&fx.root, &disk.root]);
    assert_success(&copy.output().unwrap());
    for fx in [fx, disk] {
        let base = fx.base.clone();
        let read_only = fs::read_dir(base.join("root/runtime/store"))
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap())
            .any(|meta| meta.is_dir() && meta.permissions().mode() & 0o222 == 0);
        assert!(read_only);
        drop(fx);
        assert!(!base.exists());
    }
}

/// Publish hello to a second cache and name it, with its key, in a
/// `jdix.toml` in `dir`.
fn other_cache_in_jdix_toml(fx: &Fixture, dir: &Path) {
    let other = fx.base.join("other-cache");
    fs::create_dir(&other).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    fx.publish_to(&other, "hello", &hello_tree(), &key, "other-1");
    let public = support::base64(key.verifying_key().as_bytes());
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("jdix.toml"),
        format!(
            "extra-substituters = [\"file://{}\"]\nextra-trusted-public-keys = [\"other-1:{public}\"]\n",
            other.display()
        ),
    )
    .unwrap();
}

/// A build from `dir` ignores the caches of its `jdix.toml` and prints the
/// commands that grant them; after running those, the build uses them.
fn project_caches_need_a_grant_in(fx: &Fixture, dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    other_cache_in_jdix_toml(fx, dir);
    support::private(&[dir, &dir.join("jdix.toml")]);
    let build = || {
        let mut command = fx.jdix();
        command
            .current_dir(dir)
            .args(["--offline", "build", ".#hello"]);
        command.output().unwrap()
    };
    let out = build();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let prefix = format!(
        "warning: ignoring the caches and keys in {}: they need a nix-config grant. Allow them with:\n  ",
        dir.join("jdix.toml").display()
    );
    let line = err
        .strip_prefix(&prefix)
        .and_then(|rest| rest.lines().next())
        .unwrap_or_else(|| panic!("{err}"));
    assert!(line.starts_with("jdix trust "), "{line}");
    assert!(line.ends_with(&format!(" {}", dir.display())), "{line}");
    // Another account's project is named, and that changes nothing else.
    let file = dir.join("jdix.toml");
    let mode = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    let named = format!("other accounts can write to {}", file.display());
    assert!(!err.contains(&named), "{err}");
    mode(0o666);
    let theirs = build();
    assert_eq!(theirs.status.code(), Some(1));
    assert!(stderr(&theirs).contains(&named), "{}", stderr(&theirs));
    mode(0o600);
    run_printed(fx, line);

    let out = build();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
}

#[test]
fn project_caches_need_a_grant() {
    let fx = Fixture::new();
    project_caches_need_a_grant_in(&fx, &fx.flake);
}

/// A `jdix.toml` below the project root: the printed command names its
/// directory, where `jdix trust` finds it, and `--show nix-config` there
/// shows its set.
#[test]
fn project_caches_in_a_subdirectory_need_a_grant() {
    let fx = Fixture::new();
    let sub = fx.flake.join("sub");
    project_caches_need_a_grant_in(&fx, &sub);

    let out = fx
        .jdix()
        .current_dir(&sub)
        .args(["trust", "--show", "nix-config"])
        .output()
        .unwrap();
    assert_success(&out);
    let shown = stdout(&out);
    let current = shown
        .lines()
        .find_map(|line| line.strip_prefix("current: "))
        .unwrap_or_else(|| panic!("{shown}"));
    assert!(current.starts_with("nix-config=sha256:"), "{shown}");
    assert!(
        shown.contains(&format!("\n  {current}  granted ")),
        "{shown}"
    );
    assert!(shown.contains("\n  substituter file://"), "{shown}");

    // A symlink to the directory finds the same jdix.toml.
    std::os::unix::fs::symlink(&sub, fx.base.join("alias")).unwrap();
    let out = fx
        .jdix()
        .current_dir(&fx.base)
        .args(["trust", "--show", "nix-config", "alias"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(
        stdout(&out).contains(&format!("\ncurrent: {current}\n")),
        "{}",
        stdout(&out)
    );

    // Without a kind, the word after --show is the project.
    let out = fx
        .jdix()
        .current_dir(&fx.base)
        .args(["trust", "--show", "flake/sub"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(
        stdout(&out).starts_with(&format!("{}\n", fx.flake.display())),
        "{}",
        stdout(&out)
    );
}

/// A reference means the same flake to `trust` as to the commands that read it,
/// also if a directory has the same name.
#[test]
fn trust_reads_a_reference_as_other_commands_do() {
    let fx = Fixture::new();
    let base = fx.base.join("w");
    let flakes = ["foo", "path:foo", "src", "src/sub", "src?dir=sub"];
    for dir in flakes {
        fs::create_dir_all(base.join(dir)).unwrap();
        let text = format!("{{ outputs = _: {{ v = \"{dir}\"; }}; }}\n");
        fs::write(base.join(dir).join("flake.nix"), text).unwrap();
    }
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    // A grant from before, for a directory with such a name.
    let odd = base.join("src?dir=sub");
    store
        .allow(&odd, jdix_trust::Grant::Project, "test")
        .unwrap();
    let absolute = format!("{}/src?dir=sub", base.display());
    for (cwd, reference, flake, source) in [
        (".", "path:foo", "foo", "foo"),
        (".", "./path:foo", "path:foo", "path:foo"),
        (".", "path:src?dir=sub", "src/sub", "src"),
        (".", "./src?dir=sub", "src/sub", "src"),
        (".", absolute.as_str(), "src/sub", "src"),
        ("src", "?dir=sub", "src/sub", "src"),
        ("src?dir=sub", ".", "src?dir=sub", "src?dir=sub"),
    ] {
        let run = |args: &[&str]| {
            let out = fx
                .jdix()
                .current_dir(base.join(cwd))
                .args(args)
                .output()
                .unwrap();
            assert_success(&out);
            stdout(&out)
        };
        let value = run(&["eval", "--raw", &format!("{reference}#v")]);
        assert_eq!(value, flake, "{reference}");
        if source != "src?dir=sub" {
            run(&["trust", reference]);
        }
        for dir in flakes {
            // The old grant stays, whatever else is granted or removed.
            let expected = dir == source || dir == "src?dir=sub";
            let granted = store.load(&base.join(dir)).unwrap().project().is_some();
            assert_eq!(granted, expected, "{reference}: {dir}");
        }
        run(&["trust", "--untrust", reference]);
        assert!(store.show(&base.join(source)).unwrap().is_none());
    }
    // Without a flake there, `path:` does not mean the project around it.
    fs::create_dir(base.join("src/none")).unwrap();
    for reference in ["path:src/none", "path:src?ref=x", "git+file:///src"] {
        let out = fx
            .jdix()
            .current_dir(&base)
            .args(["trust", reference])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{reference}");
    }
    assert!(store.show(&base.join("src")).unwrap().is_none());
    // If a directory has the name of a failed reference, the error says how to
    // use it.
    let absolute = format!("{}/a?b=c", base.display());
    for (reference, dir) in [
        ("./a?b=c", Some("a?b=c")),
        (absolute.as_str(), Some("a?b=c")),
        ("path:gone", Some("path:gone")),
        ("~x", Some("~x")),
        ("./e?b=c", None),
        ("path:e", None),
        ("missing", None),
    ] {
        if let Some(dir) = dir {
            fs::create_dir_all(base.join(dir)).unwrap();
        }
        let trust = |cwd: &Path, word: &str| {
            fx.jdix()
                .current_dir(cwd)
                .args(["trust", word])
                .output()
                .unwrap()
        };
        let out = trust(&base, reference);
        assert!(!out.status.success(), "{reference}");
        let err = stderr(&out);
        assert_eq!(err.contains("run 'jdix trust .'"), dir.is_some(), "{err}");
        if let Some(dir) = dir {
            assert_success(&trust(&base.join(dir), "."));
            assert!(store.load(&base.join(dir)).unwrap().project().is_some());
        }
    }
}

/// `--untrust` reads no grants, so it can remove a project file this
/// version cannot read even when `jdix.toml` asks for caches.
#[test]
fn untrust_removes_an_unreadable_project_file() {
    let fx = Fixture::new();
    other_cache_in_jdix_toml(&fx, &fx.flake);
    let out = fx.jdix().arg("trust").output().unwrap();
    assert_success(&out);
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    let file = store.project_file(&fx.flake).unwrap();
    fs::write(&file, r#"{"format": 2}"#).unwrap();

    let out = fx.jdix().args(["trust", "--show"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let out = fx.jdix().args(["trust", "--untrust"]).output().unwrap();
    assert_success(&out);
    let first = format!("removed every grant for {}\n", fx.flake.display());
    assert!(stdout(&out).starts_with(&first), "{}", stdout(&out));
    assert!(!file.exists());
}

#[test]
fn trust_records_and_revokes_grants() {
    let fx = Fixture::new();
    let root = fx.flake.display().to_string();
    let trust = |args: &[&str]| {
        let out = fx.jdix().arg("trust").args(args).output().unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let shown = trust(&["--show"]);
    let first = format!("{root} has no grants\n  answer: no answer for the whole project\n");
    assert!(shown.starts_with(&first), "{shown}");
    assert_eq!(
        trust(&["--allow", "project"]),
        format!("allowed project for {root}\n")
    );
    assert_eq!(
        trust(&["--allow", "project"]),
        format!("project was already allowed for {root}\n")
    );
    let said = trust(&[]).starts_with(&format!("trusted {root}\n"));
    assert!(said, "the first line names the project");
    assert_eq!(trust(&[]), format!("{root} was already trusted\n"));
    assert_eq!(
        trust(&["--allow", "env:API_URL"]),
        format!("allowed env:API_URL for {root}\n")
    );
    assert_eq!(
        trust(&["--revoke", "env:api_url"]),
        format!(
            "revoked 1 grant(s) matching env:api_url\n\
             {root} is still trusted; to take that back, run:\n  jdix trust --untrust {root}\n"
        )
    );
    assert_eq!(
        trust(&["--untrust"]),
        format!(
            "removed every grant for {root}\nrecorded that {root} is not trusted\nA command that you type there, such as 'jdix dev', trusts it again, and in CI it is trusted for each run. To ignore it for good, run:\n  jdix trust --ignore {root}\n"
        )
    );
    assert_eq!(
        trust(&["--untrust"]),
        format!("{root} had no grants\n{root} was recorded as not trusted already\n")
    );

    let out = fx
        .jdix()
        .args(["trust", "--allow", "hook"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("needs a terminal"),
        "{}",
        stderr(&out)
    );
    let out = fx
        .jdix()
        .args(["trust", "--untrust", "--show"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn flake_cache_settings_need_trust() {
    let fx = Fixture::new();
    other_cache_in_nix_config(&fx);

    let out = fx
        .shim()
        .args(["build", ".#hello", "--no-link", "--offline"])
        .output()
        .unwrap();
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "warning: jdix ignores the flake configuration setting 'commit-lock-file-summary'\n\
             warning: ignoring untrusted flake configuration setting 'extra-substituters'.\n\
             Pass '--accept-flake-config' to trust it\n\
             warning: ignoring untrusted flake configuration setting 'extra-trusted-public-keys'.\n\
             Pass '--accept-flake-config' to trust it\n"
        ),
        "{err}"
    );
    assert!(fx.prefixes().is_empty());

    let out = fx
        .shim()
        .args([
            "build",
            ".#hello",
            "--no-link",
            "--print-out-paths",
            "--accept-flake-config",
        ])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        "warning: jdix ignores the flake configuration setting 'commit-lock-file-summary'\n"
    );
    let path = PathBuf::from(stdout(&out).trim_end());
    assert_eq!(run_hello(&path, &[]), format!("{HELLO}\n"));
}

#[test]
fn flake_metadata_and_show() {
    let fx = Fixture::new();
    let out = fx
        .shim()
        .args(["flake", "metadata", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    let meta: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(meta["originalUrl"], fx.flake_url());
    assert_eq!(meta["locked"]["type"], "path");
    assert!(
        meta["path"].as_str().unwrap().starts_with("/nix/store/")
            && meta["path"].as_str().unwrap().ends_with("-source")
    );
    assert_eq!(meta["locks"]["root"], "root");

    let out = fx.shim().args(["flake", "metadata"]).output().unwrap();
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.starts_with(&format!("Resolved URL:  {}\n", fx.flake_url())),
        "{text}"
    );
    assert!(text.contains("\nPath:          /nix/store/"), "{text}");

    let sys = system();
    let out = fx
        .shim()
        .args(["flake", "show", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    let show: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(show["packages"][&sys]["hello"]["type"], "derivation");
    assert_eq!(
        show["apps"][&sys]["hello"],
        serde_json::json!({"type": "app"})
    );
    assert_eq!(show["number"], serde_json::json!({"type": "unknown"}));

    let out = fx.shim().args(["flake", "show"]).output().unwrap();
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("├───apps\n│   └───"), "{text}");
    assert!(text.contains("app: no description\n"), "{text}");
}

/// `--json` has `{}` for everything of another system, also for an app, and evaluates
/// nothing of it. Scripts can rely on that until 2.0: see `V2.md`.
#[test]
fn outputs_of_other_systems_are_empty_in_json() {
    let fx = Fixture::new();
    let dir = fx.base.join("systems");
    fs::create_dir(&dir).unwrap();
    let sys = system();
    let nix = format!(
        r#"{{ outputs = _: let
  drv = name: derivation {{ inherit name; system = "{sys}"; builder = "/b"; }};
  app = {{ type = "app"; program = "/x"; }};
  never = throw "evaluated";
in {{
  apps.{sys} = {{
    plain = app;
    text = app // {{ meta.description = "text"; }};
    empty = app // {{ meta.description = ""; }};
  }};
  apps.other = {{ a = never; b = never; }};
  defaultApp.other = never;
  packages.{sys}.p = drv "p";
  packages.other.p = never;
  checks.other.p = never;
  devShells.other.p = never;
  formatter.other = never;
  legacyPackages.other = never;
}}; }}"#
    );
    fs::write(dir.join("flake.nix"), nix).unwrap();
    let run = |args: &[&str]| {
        let out = fx.jdix().current_dir(&dir).args(args).output().unwrap();
        assert_success(&out);
        out
    };
    let out = run(&["ls", "--json"]);
    let shown: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let app = serde_json::json!({ "type": "app" });
    assert_eq!(
        shown,
        serde_json::json!({
            "apps": {
                &sys: {
                    "plain": app,
                    "text": { "type": "app", "description": "text" },
                    "empty": { "type": "app", "description": "" },
                },
                "other": { "a": {}, "b": {} },
            },
            "defaultApp": { "other": {} },
            "packages": {
                &sys: { "p": { "type": "derivation", "name": "p", "description": "" } },
                "other": { "p": {} },
            },
            "checks": { "other": { "p": {} } },
            "devShells": { "other": { "p": {} } },
            "formatter": { "other": {} },
            "legacyPackages": { "other": {} },
        })
    );
    let log = stderr(&out);
    for name in ["apps.other.a", "defaultApp.other", "packages.other.p"] {
        let line = format!("warning: {name} omitted (use '--all-systems' to show)\n");
        assert!(log.contains(&line), "{log}");
    }
    let text = stdout(&run(&["ls"]));
    assert!(
        text.contains("a omitted (use '--all-systems' to show)"),
        "{text}"
    );
    assert!(text.contains("empty: app: no description"), "{text}");
}

/// The text of a flake cannot change what the terminal shows, and JSON has it as it is.
#[test]
fn flake_texts_are_shown_with_control_characters_as_escapes() {
    let fx = Fixture::new();
    let dir = fx.base.join("escapes");
    fs::create_dir(&dir).unwrap();
    let text = "one\n\ttwo\u{1b}[2J\u{202e}";
    let nix = format!(
        "{{ description = \"{text}\"; outputs = _: {{ templates.\"a\u{1b}[2J\".description = \"{text}\"; }}; }}"
    );
    fs::write(dir.join("flake.nix"), nix).unwrap();
    let run = |args: &[&str]| {
        let out = fx.shim().current_dir(&dir).args(args).output().unwrap();
        assert!(
            !(stdout(&out) + &stderr(&out)).contains(['\u{1b}', '\u{202e}'])
                || args.contains(&"--json"),
            "{args:?}: {out:?}"
        );
        out
    };
    let url = format!("path:{}", dir.display());
    let shown = "one\n\ttwo\\u{1b}[2J\\u{202e}\n";

    let out = run(&["flake", "metadata", &url]);
    assert_success(&out);
    let expected = format!("\nDescription:   {shown}Path: ");
    assert!(stdout(&out).contains(&expected), "{}", stdout(&out));
    let out = run(&["flake", "metadata", "--json", &url]);
    let json: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(json["description"], text);

    let out = run(&["flake", "show", &url]);
    assert_success(&out);
    let expected = format!("└───a\\u{{1b}}[2J: template: {shown}");
    assert!(stdout(&out).contains(&expected), "{}", stdout(&out));
    let out = run(&["flake", "show", "--json", &url]);
    let json: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(json["templates"]["a\u{1b}[2J"]["description"], text);

    let out = run(&["eval", "--expr", &format!("throw \"{text}\"")]);
    assert!(!out.status.success());
    let expected = "one\n       \ttwo\\u{1b}[2J\\u{202e}";
    assert!(stderr(&out).contains(expected), "{}", stderr(&out));

    // The lines of a throw keep their tabs in each command.
    let sys = system();
    let nix = format!(
        "{{ outputs = _: let x = throw \"{text}\"; in {{ packages.{sys}.x = x; checks.{sys}.x = x; }}; }}"
    );
    fs::write(dir.join("flake.nix"), nix).unwrap();
    let package = format!("{url}#x");
    for args in [&["build", &package][..], &["check", "--flake", &url]] {
        let out = fx.jdix().args(args).output().unwrap();
        assert!(!out.status.success());
        let text = stderr(&out);
        assert!(
            text.contains("\n           \ttwo\\u{1b}[2J\\u{202e}"),
            "{text:?}"
        );
    }
}

#[test]
fn path_info_reports_verified_metadata() {
    let fx = Fixture::cached();
    let logical = fx.out_path("hello");
    // path-info realises nothing. Not realised yet, the output is not valid.
    let out = fx.shim().args(["path-info", ".#hello"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!("error: path '{logical}' is not valid\n")
    );
    let out = fx.shim().args(["path-info", &logical]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!(
            "don't know how to build these paths:\n  {logical}\nerror: path '{logical}' is not valid\n"
        )
    );

    let realised = build_path(&fx, ".#hello");
    let out = fx.shim().args(["path-info", ".#hello"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{logical}\n"));
    // jdix's own printed path names the same output.
    let out = fx
        .shim()
        .args(["path-info", realised.to_str().unwrap()])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{logical}\n"));
    let out = fx
        .shim()
        .args(["path-info", "--json", "--json-format", "2", ".#hello"])
        .output()
        .unwrap();
    assert_success(&out);
    let info: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let base = &logical["/nix/store/".len()..];
    let entry = &info["info"][base];
    assert_eq!(info["version"], 2);
    assert_eq!(entry["ultimate"], false);
    assert!(entry["narHash"].as_str().unwrap().starts_with("sha256-"));
    assert_eq!(entry["references"], serde_json::json!([]));
    assert!(
        entry["signatures"][0]
            .as_str()
            .unwrap()
            .starts_with("test-1:")
    );

    let out = fx
        .shim()
        .args(["path-info", "-rsS", &logical])
        .output()
        .unwrap();
    assert_success(&out);
    let size = entry["narSize"].as_u64().unwrap();
    assert_eq!(stdout(&out), format!("{logical}\t{size:>11}\t{size:>11}\n"));

    let out = fx
        .shim()
        .args(["path-info", "--json", ".#hello"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(stderr(&out).starts_with("warning: '--json' without '--json-format' is deprecated"));

    // Collected, the output is not valid, though its receipt remains.
    let out = fx.shim().args(["store", "gc"]).output().unwrap();
    assert_success(&out);
    assert!(fx.prefixes().is_empty());
    let out = fx.shim().args(["path-info", ".#hello"]).output().unwrap();
    assert_failure(&out, 1, &format!("error: path '{logical}' is not valid\n"));
}

// The native CLI: the same library code as the shim, with jdix's own output.

#[test]
fn native_build_prints_paths_and_links_only_on_request() {
    let fx = Fixture::cached();
    let out = fx.jdix().args(["build", ".#hello"]).output().unwrap();
    assert_success(&out);
    let path = PathBuf::from(stdout(&out).trim_end());
    assert_eq!(run_hello(&path, &["n"]), format!("{HELLO} n\n"));
    assert!(!fx.flake.join("result").exists(), "no link without -o");

    let link = fx.base.join("hello-link");
    let out = fx
        .jdix()
        .args(["build", ".#hello", "-o"])
        .arg(&link)
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(fs::read_link(&link).unwrap(), path);

    let out = fx
        .jdix()
        .args(["build", ".#hello", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    let json: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(json[0]["outputs"]["out"], path.display().to_string());
}

#[test]
fn native_run_and_x() {
    let fx = Fixture::cached();
    let out = fx
        .jdix()
        .args(["run", ".#hello", "--", "a", "--b"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{HELLO} a --b\n"));

    for verb in ["x", "exec"] {
        let out = fx
            .jdix()
            .args([verb, ".#hello", "--", "hello", "y"])
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(stdout(&out), format!("{HELLO} y\n"));
    }

    let out = fx.jdix().args(["x", ".#hello"]).output().unwrap();
    assert_failure(
        &out,
        1,
        "error: jdix x needs a command after '--'\nTry 'jdix --help' for more information.\n",
    );

    let out = fx
        .jdix()
        .args(["x", "--hook", ".#hello", "--", "hello"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        "error: --hook runs the dev shell's shellHook, so it takes no package references\nTry 'jdix --help' for more information.\n",
    );
}

#[test]
fn run_says_which_program_a_package_lacks() {
    let text = || Node::File(b"text\n".to_vec(), false);
    let none = "the package has no program to run: ";
    let cases = [
        // A library, a package with a program of another name, and a plain file.
        (Node::Dir(vec![("lib", Node::Dir(vec![]))]), none),
        (
            Node::Dir(vec![("bin", Node::Dir(vec![("other", text())]))]),
            none,
        ),
        (text(), none),
        (
            Node::Dir(vec![(
                "bin",
                Node::Dir(vec![("hello", Node::Link("../lib/hello"))]),
            )]),
            "the package's program is a link to a missing file: ",
        ),
    ];
    for (tree, reason) in cases {
        let fx = Fixture::new();
        fx.publish("hello", &tree, &fx.trusted);
        let path = fx.out_path("hello");
        // Also the second time, when the package is there already.
        for _ in 0..2 {
            let out = fx.jdix().args(["run", ".#hello"]).output().unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(stdout(&out), "");
            let error = stderr(&out);
            assert!(
                error.contains(&format!("error: {reason}{path}/bin/hello")),
                "{error}"
            );
            assert!(!error.contains("private build I/O"), "{error}");
        }
    }
}

// nixpkgs' `buildFHSEnv` links `bin` to `/usr/bin`. Such a package has no programs.
#[test]
fn a_bin_folder_that_links_to_usr_bin_stays_out_of_path() {
    let fx = Fixture::new();
    let tree = Node::Dir(vec![("bin", Node::Link("/usr/bin"))]);
    fx.publish("hello", &tree, &fx.trusted);
    fx.publish("fail", &fail_tree(), &fx.trusted);
    let path = |installables: &[&str], old: &str| {
        let mut command = fx.jdix();
        command.arg("x").args(installables).env("PATH", old);
        let out = command
            .args(["--", "/bin/sh", "-c", "echo \"$PATH\""])
            .output();
        let out = out.unwrap();
        assert_success(&out);
        stdout(&out).trim_end().to_owned()
    };
    // Not an empty entry either, which is the current directory.
    assert_eq!(path(&[".#hello"], "/some:/where"), "/some:/where");
    let both = path(&[".#hello", ".#fail"], "/some");
    let (own, rest) = both.split_once(':').unwrap();
    assert!(own.ends_with("/bin") && rest == "/some", "{both}");
    assert!(fs::read_link(own).is_err(), "{both}");
    // `/usr/bin/sh` isn't the package's, so the user's `PATH` decides.
    let own = fx.base.join("own");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("sh"), "#!/bin/sh\necho \"$@\"\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(own.join("sh"), mode).unwrap();
    let mut command = fx.jdix();
    command.args(["x", ".#hello", "--", "sh", "mine"]);
    let out = command.env("PATH", &own).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "mine\n");
    // Nor does `run` start the user's program of that name.
    let out = fx.jdix().args(["run", ".#hello"]).output().unwrap();
    assert!(!out.status.success() && stdout(&out).is_empty());
    let reason = "the package's bin leads to /usr, and jdix starts nothing from there";
    assert!(stderr(&out).contains(reason), "{}", stderr(&out));

    // Without any folder there is no `PATH`: an empty one is the current directory.
    let script = "#!/bin/sh\necho planted\n";
    fs::write(fx.flake.join("planted"), script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(fx.flake.join("planted"), mode).unwrap();
    for old in [None, Some("")] {
        for verb in [&["x"][..], &["nix", "shell"]] {
            let start = |shell: Option<&str>, command: &[&str]| {
                let mut jdix = fx.jdix();
                jdix.args(verb).arg(".#hello").args(command);
                jdix.env_remove("PATH").env_remove("SHELL");
                jdix.envs(old.map(|old| ("PATH", old)));
                jdix.envs(shell.map(|shell| ("SHELL", shell)));
                jdix.output().unwrap()
            };
            let end = if verb[0] == "x" { "--" } else { "-c" };
            let out = start(None, &[end, "planted"]);
            assert_eq!(stdout(&out), "", "{old:?} {verb:?}");
            let reason = "unable to execute 'planted': no package has this program, and PATH";
            assert!(stderr(&out).contains(reason), "{}", stderr(&out));
            let print = &[end, "/usr/bin/env"];
            let out = start(None, print);
            assert_success(&out);
            assert!(!stdout(&out).contains("PATH="), "{}", stdout(&out));
            // The user's shell, which `x` doesn't start.
            if verb[0] == "nix" {
                let out = start(Some("/usr/bin/env"), &[]);
                assert_success(&out);
                assert!(!stdout(&out).contains("PATH="), "{}", stdout(&out));
                let out = start(None, &[]);
                assert!(stderr(&out).contains("unable to execute 'bash': no package"));
            }
        }
    }
}

// The same by way of another folder.
#[test]
fn a_bin_folder_that_leads_to_another_folder_of_usr_stays_out_of_path() {
    for (folder, target) in [
        ("lib", "/usr/lib"),
        ("libexec", "/usr/libexec"),
        ("sbin", "/usr/sbin"),
    ] {
        if !Path::new(target).is_dir() {
            continue;
        }
        let fx = Fixture::new();
        let tree = Node::Dir(vec![
            ("bin", Node::Link(folder)),
            (folder, Node::Link(target)),
        ]);
        fx.publish("hello", &tree, &fx.trusted);
        let mut command = fx.jdix();
        command.env("PATH", "/some:/where");
        command.args(["x", ".#hello", "--", "/bin/sh", "-c", "echo \"$PATH\""]);
        let out = command.output().unwrap();
        assert_success(&out);
        assert_eq!(stdout(&out), "/some:/where\n", "{target}");
    }
}

// A package may link to `/var/lib/cups`. What the host has there isn't the
// package's, so no command that names the package runs it.
#[test]
fn programs_behind_a_system_link_are_not_the_packages() {
    let fx = Fixture::new();
    let tree = Node::Dir(vec![("bin", Node::Link("/var/lib/cups"))]);
    fx.publish("hello", &tree, &fx.trusted);
    let Node::Dir(mut tree) = fail_tree() else {
        unreachable!()
    };
    let Node::Dir(bin) = &mut tree[0].1 else {
        unreachable!()
    };
    let broken = b"#!/no-such-interpreter\n".to_vec();
    bin.insert(0, ("broken", Node::File(broken, true)));
    fx.publish("fail", &Node::Dir(tree), &fx.trusted);
    let out = fx
        .jdix()
        .args(["x", ".#hello", "--", "no-such-program"])
        .output()
        .unwrap();
    assert_failure(
        &out,
        1,
        "error: unable to execute 'no-such-program': No such file or directory\n",
    );
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let host = fx.base.join("cups");
        fs::create_dir(&host).unwrap();
        for name in ["hello", "fail", "broken"] {
            fs::write(host.join(name), "#!/bin/sh\necho the host\n").unwrap();
            fs::set_permissions(host.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Only Bubblewrap can put them at that path without root.
        let bwrap = |program: &str| {
            let mut command = fx.command("/usr/bin/bwrap");
            // With a root of its own: that of the host has no known owner in
            // there, so jdix refuses to keep a store below it.
            command.args(["--unshare-user", "--proc", "/proc", "--dev", "/dev"]);
            for dir in ["/usr", "/etc", "/bin", "/lib", "/lib64"] {
                command.args(["--ro-bind-try", dir, dir]);
            }
            let binary = Path::new(env!("CARGO_BIN_EXE_jdix"));
            command.arg("--ro-bind").args([binary, binary]);
            command.arg("--bind").args([&fx.base, &fx.base]);
            command.arg("--ro-bind").arg(&host);
            command.args(["/var/lib/cups", "--", program]);
            command
        };
        let started = bwrap("/var/lib/cups/hello").output();
        if !started
            .as_ref()
            .is_ok_and(|out| stdout(out) == "the host\n")
        {
            support::skipped(&format!("no Bubblewrap: {started:?}"));
            return;
        }
        for args in [
            &["run", ".#hello"][..],
            &["nix", "run", ".#hello"],
            &["x", ".#hello", "--", "hello"],
            &["x", ".#hello", ".#fail", "--", "fail"],
            &["nix", "shell", ".#hello", "-c", "hello"],
        ] {
            let out = bwrap(env!("CARGO_BIN_EXE_jdix"))
                .args(args)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
            assert_eq!(stdout(&out), "", "{args:?}");
            if args.contains(&"--") {
                let error = stderr(&out);
                let end = "leads to /var/lib/cups/";
                assert!(error.contains(end), "{error}");
            }
        }
        // The package before it has the program.
        let out = bwrap(env!("CARGO_BIN_EXE_jdix"))
            .args(["x", ".#fail", ".#hello", "--", "fail"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        // Also if that one doesn't start.
        let out = bwrap(env!("CARGO_BIN_EXE_jdix"))
            .args(["x", ".#fail", ".#hello", "--", "broken"])
            .output()
            .unwrap();
        assert_failure(
            &out,
            1,
            "error: unable to execute 'broken': No such file or directory\n",
        );
    }
}

#[test]
fn native_deny_flags_refuse_to_run_unrestricted() {
    let fx = Fixture::cached();
    for (verb, flag) in [
        ("run", "--deny-net"),
        ("x", "--deny-all"),
        ("dev", "--deny-write"),
    ] {
        let mut command = fx.jdix();
        command.args([verb, flag, ".#hello", "--", "hello"]);
        let out = command.output().unwrap();
        assert_failure(
            &out,
            1,
            &format!(
                "error: jdix does not support {flag} yet: jdix has no sandbox for the commands it starts, and will not run one unrestricted\n"
            ),
        );
    }
}

#[test]
fn native_eval_info_ls_and_store() {
    let fx = Fixture::cached();
    let out = fx.jdix().args(["eval", ".#number"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "42\n");

    let out = fx.jdix().args(["info", "--json"]).output().unwrap();
    assert_success(&out);
    let info: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(info["locked"].is_object(), "{info}");

    let out = fx.jdix().args(["ls", "--json"]).output().unwrap();
    assert_success(&out);
    let ls: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(ls["packages"][system()]["hello"].is_object(), "{ls}");

    assert_success(&fx.jdix().args(["build", ".#hello"]).output().unwrap());
    // Metadata names identities, so the path is the logical one.
    let out = fx
        .jdix()
        .args(["store", "info", ".#hello"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{}\n", fx.out_path("hello")));

    // Nothing links the output, so it is garbage.
    let out = fx
        .jdix()
        .args(["store", "gc", "--dry-run"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stdout(&out),
        format!("{}\n1 store paths would be deleted\n", fx.out_path("hello"))
    );
}

#[test]
fn native_config_files() {
    let fx = Fixture::cached();
    fs::write(fx.flake.join("jdix.toml"), "offline = true\nbogus = 1\n").unwrap();
    let out = fx.jdix().args(["build", ".#hello"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unknown setting `bogus`"),
        "{}",
        stderr(&out)
    );

    // jdix.toml's offline applies: the cache is a file:// one, so the build
    // still succeeds, but a missing object cannot be fetched.
    fs::write(fx.flake.join("jdix.toml"), "offline = true\n").unwrap();
    let out = fx.jdix().args(["build", ".#hello"]).output().unwrap();
    assert_success(&out);
}

#[test]
fn lock_update_and_prefetch_local_inputs() {
    let fx = Fixture::new();
    let dep = fx.base.join("dep");
    let top = fx.base.join("top");
    fs::create_dir(&dep).unwrap();
    fs::create_dir(&top).unwrap();
    fs::write(
        dep.join("flake.nix"),
        "{ outputs = { self }: { v = 1; }; }\n",
    )
    .unwrap();
    fs::write(
        top.join("flake.nix"),
        format!(
            "{{ inputs.dep.url = \"path:{}\"; outputs = {{ self, dep }}: {{ v = dep.v; }}; }}\n",
            dep.display()
        ),
    )
    .unwrap();

    let out = fx.jdix().current_dir(&top).arg("lock").output().unwrap();
    assert_success(&out);
    assert!(
        stderr(&out).starts_with(&format!(
            "warning: creating lock file \"{}\": \n• Added input 'dep':\n    'path:{}?lastModified=",
            top.join("flake.lock").display(),
            dep.display()
        )),
        "{}",
        stderr(&out)
    );
    let lock: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(top.join("flake.lock")).unwrap()).unwrap();
    assert_eq!(lock["nodes"]["dep"]["locked"]["type"], "path");

    // Nothing changed: no message, and the shim's update agrees.
    let out = fx.jdix().current_dir(&top).arg("lock").output().unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    let out = fx
        .shim()
        .current_dir(&top)
        .args(["flake", "update"])
        .output()
        .unwrap();
    assert_success(&out);

    let out = fx
        .jdix()
        .args(["prefetch", "--json"])
        .arg(&dep)
        .output()
        .unwrap();
    assert_success(&out);
    let prefetched: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        prefetched["hash"], lock["nodes"]["dep"]["locked"]["narHash"],
        "{prefetched}"
    );
}

/// The user's flake at a relative path can name a local path for an input of a
/// downloaded flake, and an update of that input reads it.
#[test]
fn update_reads_a_local_path_that_a_relative_flake_names() {
    let fx = Fixture::new();
    let (lib, top) = (fx.base.join("lib"), fx.base.join("top"));
    fs::create_dir(&lib).unwrap();
    fs::create_dir_all(top.join("sub")).unwrap();
    fs::write(lib.join("flake.nix"), "{ outputs = { self }: { }; }\n").unwrap();
    fs::write(
        top.join("flake.nix"),
        r#"{ inputs.sub = { type = "path"; path = "./sub"; }; outputs = _: { }; }"#,
    )
    .unwrap();
    let forge = serde_json::json!({
        "type": "github", "owner": "o", "repo": "dep",
        "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    });
    let mut dep = forge.clone();
    dep["narHash"] = format!("sha256-{}=", "A".repeat(43)).into();
    let sub = serde_json::json!({ "type": "path", "path": "./sub" });
    let path = serde_json::json!({ "type": "path", "path": lib });
    let mut old = path.clone();
    old["narHash"] = dep["narHash"].clone();
    let lock = serde_json::json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "sub": "sub" } },
        "sub": { "inputs": { "dep": "dep" }, "original": sub, "locked": sub, "parent": [] },
        "dep": { "inputs": { "lib": "lib" }, "original": forge, "locked": dep },
        "lib": { "original": path, "locked": old },
    }})
    .to_string();
    fs::write(top.join("flake.lock"), &lock).unwrap();
    let update = |more: &str| {
        let sub = format!(
            r#"{{ inputs.dep.url = "github:o/dep/{}"; {more} outputs = _: {{ }}; }}"#,
            forge["rev"].as_str().unwrap()
        );
        fs::write(top.join("sub/flake.nix"), sub).unwrap();
        fx.jdix()
            .current_dir(&top)
            .args(["update", "sub/dep/lib"])
            .output()
            .unwrap()
    };

    // Nothing says that the user named the path.
    let out = update("");
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("input 'sub/dep/lib': cannot update the local path"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_to_string(top.join("flake.lock")).unwrap(), lock);

    let out = update(&format!(
        r#"inputs.dep.inputs.lib.url = "path:{}";"#,
        lib.display()
    ));
    assert_success(&out);
    let new: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(top.join("flake.lock")).unwrap()).unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(&lock).unwrap();
    assert_ne!(new["nodes"]["lib"], expected["nodes"]["lib"]);
    expected["nodes"]["lib"] = new["nodes"]["lib"].clone();
    assert_eq!(new, expected);
}

/// A `#` in a project's path is part of the path, not an attribute: the hook
/// shown is the project's own default shell.
#[test]
fn a_hash_in_a_project_path_names_no_attribute() {
    let fx = Fixture::new();
    let shells = |name: &str, message: &str| {
        let system = support::system();
        format!(
            "{{ outputs = {{ self }}: {{ devShells.{system}.{name} = throw \"{message}\"; }}; }}\n"
        )
    };
    let project = fx.base.join("p#q");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(fx.base.join("p")).unwrap();
    fs::write(
        project.join("flake.nix"),
        shells("default", "the project's shell"),
    )
    .unwrap();
    fs::write(
        fx.base.join("p/flake.nix"),
        shells("q", "another flake's shell"),
    )
    .unwrap();
    let out = fx
        .jdix()
        .args(["trust", "--show", "hook"])
        .arg(&project)
        .output()
        .unwrap();
    assert!(
        stderr(&out).contains("the project's shell"),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("another flake"), "{}", stderr(&out));
}

/// A new `flake.lock` gets the mode a plain write would: 0666 less the umask.
#[test]
fn a_new_lock_file_follows_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    let dir = fx.base.join("umask");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("flake.nix"), "{ outputs = { self }: { }; }\n").unwrap();
    let mut cmd = fx.command("/bin/sh");
    cmd.current_dir(&dir)
        .args(["-c", "umask 027 && exec \"$0\" lock"])
        .arg(env!("CARGO_BIN_EXE_jdix"));
    let out = cmd.output().unwrap();
    assert_success(&out);
    let mode = fs::metadata(dir.join("flake.lock"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
}

// `lock` and `update` use the flake that `build` finds, and write its lock.
#[test]
fn lock_and_update_find_the_flake_above() {
    let fx = Fixture::new();
    let base = &fx.base.join("project");
    let dep = fx.base.join("dep");
    fs::create_dir(&dep).unwrap();
    fs::write(dep.join("flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    let text = format!(
        "{{ inputs.dep.url = \"path:{}\"; outputs = _: {{ }}; }}\n",
        dep.display()
    );
    let explicit = format!("path:{}", base.join("r/a/b").display());
    // Where a flake.nix is, whether `r` is a Git repository, the reference
    // from r/a/b, and the directory that gets the lock.
    for (flakes, git, reference, expected) in [
        (&["r"][..], true, None, Some("r")),
        (&["r"], true, Some("."), Some("r")),
        (&["r"], true, Some("../b"), Some("r")),
        (&["r"], false, None, Some("r")),
        (&["r", "r/a"], true, None, Some("r/a")),
        (&["r", "r/a/b"], true, None, Some("r/a/b")),
        (&["."], true, None, None),
        (&["r"], true, Some(explicit.as_str()), None),
        (&["r"], false, Some(explicit.as_str()), None),
    ] {
        for command in ["lock", "update"] {
            let _ = fs::remove_dir_all(base);
            let cwd = base.join("r/a/b");
            fs::create_dir_all(&cwd).unwrap();
            if git {
                let init = fx
                    .command("git")
                    .current_dir(base.join("r"))
                    .args(["init", "-q"])
                    .output()
                    .unwrap();
                assert_success(&init);
            }
            for flake in flakes {
                fs::write(base.join(flake).join("flake.nix"), &text).unwrap();
            }
            if git {
                let add = fx
                    .command("git")
                    .current_dir(base.join("r"))
                    .args(["add", "-A"])
                    .output()
                    .unwrap();
                assert_success(&add);
            }
            let mut run = fx.jdix();
            run.current_dir(&cwd).arg(command);
            if let Some(reference) = reference {
                run.args((command == "update").then_some("--flake"))
                    .arg(reference);
            }
            let out = run.output().unwrap();
            let case = format!("{flakes:?} {git} {command} {reference:?}: {}", stderr(&out));
            assert_eq!(out.status.success(), expected.is_some(), "{case}");
            for dir in [".", "r", "r/a", "r/a/b"] {
                let lock = base.join(dir).join("flake.lock");
                assert_eq!(lock.exists(), expected == Some(dir), "{case}");
            }
            // The output names the file.
            if let Some(expected) = expected {
                let lock = base.canonicalize().unwrap().join(expected);
                let written = format!("lock file \"{}\"", lock.join("flake.lock").display());
                assert!(stderr(&out).contains(&written), "{case}");
            }
        }
    }
}

// `dir` selects the flake for every command, also where a lock is written.
#[test]
fn commands_use_the_flake_that_dir_selects() {
    let fx = Fixture::new();
    let top = fx.base.join("project");
    let dep = fx.base.join("dep");
    fs::create_dir_all(top.join("sub")).unwrap();
    fs::create_dir(&dep).unwrap();
    fs::write(dep.join("flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    for (dir, name) in [("", "top"), ("sub", "sub")] {
        let text = format!(
            "{{ description = \"{name}\"; inputs.dep.url = \"path:{}\"; outputs = _: {{ v = \"{name}\"; }}; }}\n",
            dep.display()
        );
        fs::write(top.join(dir).join("flake.nix"), text).unwrap();
    }
    let run = |args: &[&str]| {
        let out = fx.jdix().current_dir(&top).args(args).output().unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&top)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let check = |reference: &str| {
        for command in ["lock", "update"] {
            let mut args = vec![command];
            if command == "update" {
                args.push("--flake");
            }
            args.push(reference);
            let _ = fs::remove_file(top.join("sub/flake.lock"));
            run(&args);
            assert!(top.join("sub/flake.lock").is_file(), "{args:?}");
            assert!(!top.join("flake.lock").exists(), "{args:?}");
        }
        assert_eq!(run(&["eval", "--raw", &format!("{reference}#v")]), "sub");
        let info: serde_json::Value =
            serde_json::from_str(&run(&["info", "--json", reference])).unwrap();
        assert_eq!(info["description"], "sub", "{info}");
        assert_eq!(info["locked"]["dir"], "sub", "{info}");
        let prefetched: serde_json::Value =
            serde_json::from_str(&run(&["prefetch", "--json", reference])).unwrap();
        assert_eq!(prefetched["locked"]["dir"], "sub", "{prefetched}");
    };
    // Every spelling of `dir` leads to the flake that `lock` finds. As in Nix,
    // the output has it as it was given.
    let spellings = |form: &str| {
        for (dir, recorded) in [
            ("a/../sub", "a/../sub"),
            ("../sub", "../sub"),
            ("/sub/", "/sub/"),
            ("s%75b", "sub"),
            ("a%2F..%2Fsub", "a/../sub"),
        ] {
            let reference = format!("{form}?dir={dir}");
            run(&["lock", &reference]);
            let out: serde_json::Value =
                serde_json::from_str(&run(&["prefetch", "--json", &reference])).unwrap();
            assert_eq!(out["original"]["dir"], recorded, "{out}");
            assert_eq!(out["locked"]["dir"], recorded, "{out}");
        }
        let bad = fx
            .jdix()
            .current_dir(&top)
            .args(["prefetch", &format!("{form}?dir=%zz")])
            .output()
            .unwrap();
        assert!(!bad.status.success());
        assert!(stderr(&bad).contains("percent"), "{}", stderr(&bad));
        for dir in ["", "."] {
            run(&["prefetch", &format!("{form}?dir={dir}")]);
        }
        // A name is decoded once. This one is not `dir`.
        let unknown = format!("{form}?%2564ir=sub");
        let out = fx
            .jdix()
            .current_dir(&top)
            .args(["prefetch", &unknown])
            .output();
        let out = out.unwrap();
        assert!(!out.status.success(), "{unknown}");
        assert!(stderr(&out).contains("%64ir"), "{}", stderr(&out));
    };
    let path = format!("path:{}?dir=sub", top.display());
    check(&path);
    check(".?dir=sub");
    spellings(".");
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
    check(&path);
    check(".?dir=sub");
    check(&format!("git+file://{}?dir=sub", top.display()));
    git(&["add", "-A"]);
    git(&["commit", "-q", "--allow-empty", "-m", "locked"]);
    spellings(&format!("git+file://{}", top.display()));
    spellings(".");

    // A wrong hash stops every command before it reads or writes anything.
    let _ = fs::remove_file(top.join("sub/flake.lock"));
    git(&["add", "-A"]);
    git(&["commit", "-q", "--allow-empty", "-m", "no lock"]);
    let wrong = format!("narHash=sha256-{}=", "A".repeat(43));
    for reference in [
        format!("path:{}?{wrong}&dir=sub", top.display()),
        format!("git+file://{}?dir=sub&{wrong}", top.display()),
        format!(".?dir=sub&{wrong}"),
        format!(".?{wrong}"),
    ] {
        for args in [
            &["lock"][..],
            &["update", "--flake"],
            &["eval"],
            &["info"],
            &["ls"],
            &["build"],
            &["run"],
            &["x"],
            &["env"],
            &["prefetch"],
        ] {
            let out = fx
                .jdix()
                .current_dir(&top)
                .args(args)
                .arg(&reference)
                .args(
                    (args == ["x"])
                        .then_some(["--", "true"])
                        .into_iter()
                        .flatten(),
                )
                .output()
                .unwrap();
            let error = stderr(&out);
            assert!(!out.status.success(), "{args:?} {reference}");
            assert!(
                error.contains("NAR hash mismatch"),
                "{args:?} {reference}: {error}"
            );
        }
    }
    assert!(!top.join("flake.lock").exists() && !top.join("sub/flake.lock").exists());

    // Another revision is refused here too, not replaced by the worktree.
    let url = format!("git+file://{}?ref=main", top.display());
    let out = fx.jdix().args(["lock", &url]).output().unwrap();
    assert!(!out.status.success());
    assert!(!top.join("flake.lock").exists());
}

// The hash of the source at `reference`, from the error for a wrong one.
fn source_hash(fx: &Fixture, reference: &str) -> String {
    let wrong = format!("{reference}?narHash=sha256-{}=", "A".repeat(43));
    let out = fx.jdix().args(["info", &wrong]).output().unwrap();
    let error = stderr(&out);
    let hash = error.split("got '").nth(1).expect(&error);
    hash.split('\'').next().unwrap().replace('+', "%2B")
}

// The hash is the one of the flake above. A plain path names that flake, and with a
// scheme the reference names a directory without one.
#[test]
fn a_lock_with_a_hash_is_written_beside_the_flake_that_was_checked() {
    let fx = Fixture::new();
    let top = fx.base.join("above");
    let child = top.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(top.join("dep")).unwrap();
    fs::write(top.join("dep/flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    fs::write(
        top.join("flake.nix"),
        "{ inputs.dep.url = \"path:./dep\"; outputs = _: { }; }\n",
    )
    .unwrap();
    let run = |args: &[&str], reference: &str| {
        let out = fx.jdix().args(args).arg(reference).output().unwrap();
        (out.status.success(), stderr(&out))
    };
    let check = |form: &str| {
        let hash = source_hash(&fx, &format!("{form}{}", top.display()));
        for args in [&["lock"][..], &["update", "--flake"]] {
            let reference = format!("{form}{}?narHash={hash}", child.display());
            let (fine, error) = run(args, &reference);
            assert_eq!(fine, form.is_empty(), "{args:?} {reference}: {error}");
            assert!(!child.join("flake.lock").exists(), "{args:?} {reference}");
            let lock = top.join("flake.lock");
            assert_eq!(lock.exists(), fine, "{args:?} {reference}");
            if fine {
                fs::remove_file(lock).unwrap();
            } else {
                assert!(error.contains("flake.nix"), "{args:?} {reference}: {error}");
            }
        }
    };
    check("path:");
    check("");
    let git = |args: &[&str]| {
        let mut command = fx.command("git");
        assert_success(&command.current_dir(&top).args(args).output().unwrap());
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    check("git+file://");
    check("");
}

// Git leaves out the new lock, so the second run has the same hash.
#[test]
fn a_lock_with_a_hash_can_be_repeated_before_the_first_commit() {
    let fx = Fixture::new();
    let dir = fx.base.join("unborn");
    fs::create_dir_all(dir.join("dep")).unwrap();
    fs::write(dir.join("dep/flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    fs::write(
        dir.join("flake.nix"),
        "{ inputs.dep.url = \"path:./dep\"; outputs = _: { }; }\n",
    )
    .unwrap();
    for args in [&["init", "-q"][..], &["add", "-A"]] {
        let mut command = fx.command("git");
        assert_success(&command.current_dir(&dir).args(args).output().unwrap());
    }
    for form in ["", "git+file://"] {
        let _ = fs::remove_file(dir.join("flake.lock"));
        let reference = format!("{form}{}", dir.display());
        let pinned = format!("{reference}?narHash={}", source_hash(&fx, &reference));
        let mut texts = Vec::new();
        for args in [&["lock"][..], &["lock"], &["update", "--flake"]] {
            assert_success(&fx.jdix().args(args).arg(&pinned).output().unwrap());
            texts.push(fs::read_to_string(dir.join("flake.lock")).unwrap());
        }
        assert!(texts.iter().all(|text| *text == texts[0]));
    }
}

#[test]
fn lock_commands_warn_about_a_lock_that_git_does_not_track() {
    let fx = Fixture::new();
    for sub in ["", "sub", "it's"] {
        let root = fx.base.join(format!("untracked-{sub}"));
        let dir = root.join(sub);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("flake.nix"), "{ outputs = { self }: { }; }\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &fx.base)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        let lock = dir.canonicalize().unwrap().join("flake.lock");
        // The command that a warning prints, if there is one.
        let command = |args: &[&str]| {
            let out = fx.jdix().current_dir(&dir).args(args).output().unwrap();
            assert_success(&out);
            let text = String::from_utf8(out.stderr).unwrap();
            let line = text.lines().find(|line| line.contains("does not track"))?;
            assert!(line.contains(&lock.display().to_string()), "{line}");
            Some(line.split_once("; run: ").unwrap().1.to_owned())
        };
        let warns = |args: &[&str]| command(args).is_some();
        // Outside a repository, every file is part of the source.
        assert!(!warns(&["lock"]));
        fs::remove_file(&lock).unwrap();
        git(&["init", "-q"]);
        git(&["add", "flake.nix"]);
        // The new lock, the kept one and an ignored one.
        assert!(warns(&["lock"]));
        let text = fs::read_to_string(&lock).unwrap();
        assert!(warns(&["lock"]) && warns(&["update"]));
        assert!(!warns(&["-q", "lock"]));
        fs::write(dir.join(".gitignore"), "flake.lock\n").unwrap();
        let printed = command(&["lock"]).unwrap();
        assert_eq!(fs::read_to_string(&lock).unwrap(), text);
        // The command works as it is, in any directory and for an ignored file too.
        let status = std::process::Command::new("sh")
            .args(["-c", &printed])
            .current_dir(&fx.base)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &fx.base)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "{printed}");
        assert!(!warns(&["lock"]));
        git(&["rm", "-q", "--cached", "flake.lock"]);
        assert!(warns(&["lock"]));
        // The index has it, with or without its contents.
        git(&["add", "-f", "-N", "flake.lock"]);
        assert!(!warns(&["lock"]));
        git(&["add", "-f", "flake.lock"]);
        assert!(!warns(&["lock"]) && !warns(&["update"]));
    }
}

// Git reads a path as a pattern, unless it is told not to.
#[test]
fn the_printed_command_adds_only_the_lock_that_it_names() {
    let fx = Fixture::new();
    let root = fx.base.join("patterns");
    let git = |script: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(&root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &fx.base)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}");
        String::from_utf8(out.stdout).unwrap()
    };
    for name in ["a[1]", "a1"] {
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(
            root.join(name).join("flake.nix"),
            "{ outputs = { self }: { }; }\n",
        )
        .unwrap();
        fs::write(root.join(name).join("flake.lock"), "{}\n").unwrap();
    }
    fs::remove_file(root.join("a[1]/flake.lock")).unwrap();
    git("git init -q && git add '*flake.nix'");
    let out = fx
        .jdix()
        .current_dir(root.join("a[1]"))
        .arg("lock")
        .output()
        .unwrap();
    assert_success(&out);
    let text = String::from_utf8(out.stderr).unwrap();
    let (_, command) = text.split_once("; run: ").unwrap();
    git(command.lines().next().unwrap());
    assert_eq!(
        git("git ls-files"),
        "a1/flake.nix\na[1]/flake.lock\na[1]/flake.nix\n"
    );
}

#[test]
fn lock_commands_warn_about_a_dirty_tree() {
    let fx = Fixture::new();
    let dir = fx.base.join("dirty");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("flake.nix"), "{ outputs = { self }: { }; }\n").unwrap();
    let git = |args: &[&str]| {
        // Nothing from the caller's Git setup: no inherited config
        // (`GIT_CONFIG_PARAMETERS`, `GIT_DIR` and the like) and no signing.
        let out = std::process::Command::new("git")
            .current_dir(&dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &fx.base)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
    let out = fx.jdix().current_dir(&dir).arg("lock").output().unwrap();
    assert_success(&out);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "lock"]);
    fs::write(
        dir.join("flake.nix"),
        "{ outputs = { self }: { x = 1; }; }\n",
    )
    .unwrap();

    let out = fx
        .shim()
        .current_dir(&dir)
        .args(["flake", "update", "nope"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        format!(
            "warning: Git tree '{}' is dirty\nwarning: 'nope' does not match any input of this flake\n",
            dir.display()
        )
    );
}

/// Run `command` with stdin a pipe that stays open, as under a CI agent or
/// an editor: jdix must refuse instead of waiting for input.
fn with_open_stdin(command: &mut std::process::Command) -> std::process::Output {
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // `wait_with_output` would close stdin first.
    let stdin = child.stdin.take();
    let out = child.wait_with_output().unwrap();
    drop(stdin);
    out
}

#[test]
fn an_open_stdin_is_not_a_person() {
    let fx = Fixture::new();
    other_cache_in_jdix_toml(&fx, &fx.flake);
    let out = with_open_stdin(fx.jdix().args(["--offline", "build", ".#hello"]));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("they need a nix-config grant"),
        "{}",
        stderr(&out)
    );
    let out = with_open_stdin(fx.jdix().args(["trust", "--allow", "hook"]));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("needs a terminal"),
        "{}",
        stderr(&out)
    );
}

/// CI agents such as Buildkite run steps in a pseudo-terminal nobody types
/// into. With `CI` set, jdix does not ask there either.
#[test]
fn a_terminal_under_ci_is_not_a_person() {
    let fx = Fixture::new();
    other_cache_in_jdix_toml(&fx, &fx.flake);
    let jdix = env!("CARGO_BIN_EXE_jdix");
    assert!(!jdix.contains('\''), "{jdix}");
    // `script` gives the command a pseudo-terminal; its syntax differs.
    let mut command = fx.command("script");
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", jdix, "--offline", "build", ".#hello"]);
    } else {
        command.args([
            "-q",
            "-e",
            "-c",
            &format!("'{jdix}' --offline build .#hello"),
            "/dev/null",
        ]);
    }
    command.env("CI", "true");
    if !["/usr/bin/script", "/bin/script"]
        .iter()
        .any(|path| Path::new(path).exists())
    {
        support::skipped("no script(1)");
        return;
    }
    let out = with_open_stdin(&mut command);
    let text = stdout(&out);
    assert!(text.contains("they need a nix-config grant"), "{text}");
    assert!(!text.contains("[y/N]"), "{text}");
}

#[test]
fn config_cli_inspects_sets_unsets_and_explains_provenance() {
    let fx = Fixture::new();

    // Global scope required for `root`.
    let out = fx
        .jdix()
        .args(["config", "set", "root", "/tmp/jdix-nope"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--global"),
        "expected --global hint, got: {}",
        stderr(&out)
    );

    // `set` normalizes snake_case aliases to canonical kebab-case keys.
    let out = fx
        .jdix()
        .args(["config", "set", "connect_timeout", "25", "--global"])
        .output()
        .unwrap();
    assert_success(&out);

    let out = fx
        .jdix()
        .args(["config", "set", "offline", "true", "--local"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(fx.flake.join("jdix.local.toml").is_file());

    // `jdix settings` alias works alongside `jdix config`.
    let out = fx
        .jdix()
        .args(["settings", "get", "connect-timeout"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "25\n");

    let out = fx
        .jdix()
        .args(["config", "explain", "offline"])
        .output()
        .unwrap();
    assert_success(&out);
    let explained = stdout(&out);
    assert!(explained.contains("offline = true"), "{explained}");
    assert!(explained.contains("jdix.local.toml#offline"), "{explained}");

    // Environment overrides file, and CLI flag overrides environment.
    let out = fx
        .jdix()
        .env("JDIX_OFFLINE", "false")
        .args(["config", "why", "offline"])
        .output()
        .unwrap();
    assert_success(&out);
    let env_explained = stdout(&out);
    assert!(env_explained.contains("offline = false"), "{env_explained}");
    assert!(env_explained.contains("JDIX_OFFLINE"), "{env_explained}");
    assert!(
        env_explained.contains("jdix.local.toml#offline"),
        "{env_explained}"
    );

    let out = fx
        .jdix()
        .env("JDIX_OFFLINE", "false")
        .args(["--offline", "config", "get", "offline"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "true\n");

    // `files --json` lists active global and project files in ascending precedence.
    let out = fx
        .jdix()
        .args(["config", "files", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    let files_json: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let arr = files_json.as_array().unwrap();
    assert_eq!(arr.len(), 2, "{files_json}");
    assert_eq!(arr[0]["scope"], "global");
    assert_eq!(arr[1]["scope"], "project");
    assert!(
        arr[1]["path"]
            .as_str()
            .unwrap()
            .ends_with("jdix.local.toml")
    );

    // `config --json` lists all settings with metadata.
    let out = fx.jdix().args(["config", "--json"]).output().unwrap();
    assert_success(&out);
    let list_json: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(
        list_json
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "connect-timeout" && entry["value"] == 25),
        "{list_json}"
    );

    // `unset` clears the local override.
    let out = fx
        .jdix()
        .args(["config", "unset", "offline", "--local"])
        .output()
        .unwrap();
    assert_success(&out);
    let out = fx
        .jdix()
        .args(["config", "get", "offline"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "false\n");
}

#[test]
fn dot_config_and_local_files_integrate_with_trust_grants() {
    let fx = Fixture::new();
    let other = fx.base.join("dot-config-cache");
    fs::create_dir(&other).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    fx.publish_to(&other, "hello", &hello_tree(), &key, "dot-1");
    let public = support::base64(key.verifying_key().as_bytes());

    let dot_dir = fx.flake.join(".config");
    fs::create_dir_all(&dot_dir).unwrap();
    let dot_file = dot_dir.join("jdix.toml");
    fs::write(
        &dot_file,
        format!(
            "extra_substituters = [\"file://{}\"]\nextra_trusted_public_keys = [\"dot-1:{public}\"]\n",
            other.display()
        ),
    )
    .unwrap();
    fs::write(fx.flake.join("jdix.local.toml"), "offline = true\n").unwrap();

    // Ungranted project caches must not appear in `jdix config get substituters`
    // or `jdix config get extra-substituters`.
    for key in ["substituters", "extra-substituters"] {
        let out = fx.jdix().args(["config", "get", key]).output().unwrap();
        assert_success(&out);
        let other_url = format!("file://{}", other.display());
        assert!(
            !stdout(&out).contains(&other_url),
            "ungranted cache leaked into config get {key}: {}",
            stdout(&out)
        );
    }
    let other_url = format!("file://{}", other.display());

    // Building fails offline without the grant and prints an allow command
    // naming the project directory (`fx.flake`), not `fx.flake/.config`.
    let out = fx.jdix().args(["build", ".#hello"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let prefix = format!(
        "warning: ignoring the caches and keys in {}: they need a nix-config grant. Allow them with:\n  ",
        dot_file.display()
    );
    let line = err
        .strip_prefix(&prefix)
        .and_then(|rest| rest.lines().next())
        .unwrap_or_else(|| panic!("{err}"));
    assert!(
        line.ends_with(&format!(" {}", fx.flake.display())),
        "{line}"
    );
    run_printed(&fx, line);

    // After granting, `jdix config` reports the granted cache and `build` succeeds.
    let out = fx
        .jdix()
        .args(["config", "explain", "substituters"])
        .output()
        .unwrap();
    assert_success(&out);
    let explained = stdout(&out);
    assert!(explained.contains(&other_url), "{explained}");
    assert!(explained.contains("nix-config grant"), "{explained}");

    let out = fx.jdix().args(["build", ".#hello"]).output().unwrap();
    assert_success(&out);

    // When both `jdix.local.toml` and `.config/jdix.local.toml` exist,
    // `--local` edits the higher-precedence `jdix.local.toml`.
    fs::write(dot_dir.join("jdix.local.toml"), "connect-timeout = 33\n").unwrap();
    let out = fx
        .jdix()
        .args(["config", "set", "connect-timeout", "44", "--local"])
        .output()
        .unwrap();
    assert_success(&out);
    let out = fx
        .jdix()
        .args(["config", "get", "connect-timeout"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "44\n");
}

#[test]
fn build_and_path_info_read_environment_only_with_impure() {
    let fx = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    let sys = system();
    fs::write(
        dir.path().join("flake.nix"),
        format!(
            r#"{{ outputs = {{ self }}: {{
  packages.{sys}.default = derivation {{
    name = "env-" + (let v = builtins.getEnv "JDIX_TEST_TAG"; in if v == "" then "pure" else v);
    system = "{sys}";
    builder = "/never";
  }};
}}; }}"#
        ),
    )
    .unwrap();
    let flake = dir.path().display().to_string();

    // Pure mode ignores the environment variable and reads "".
    let pure = fx
        .shim()
        .env("JDIX_TEST_TAG", "impure")
        .args(["build", "--dry-run", "--json", &flake])
        .output()
        .unwrap();
    assert_success(&pure);
    let pure_json: serde_json::Value = serde_json::from_str(&stdout(&pure)).unwrap();
    assert!(
        pure_json[0]["drvPath"]
            .as_str()
            .unwrap()
            .ends_with("-env-pure.drv"),
        "{pure_json}"
    );

    // --impure forwards the environment variable to build.
    let impure = fx
        .shim()
        .env("JDIX_TEST_TAG", "impure")
        .args(["build", "--impure", "--dry-run", "--json", &flake])
        .output()
        .unwrap();
    assert_success(&impure);
    let impure_json: serde_json::Value = serde_json::from_str(&stdout(&impure)).unwrap();
    assert!(
        impure_json[0]["drvPath"]
            .as_str()
            .unwrap()
            .ends_with("-env-impure.drv"),
        "{impure_json}"
    );

    // --impure forwards the environment variable to path-info.
    let info = fx
        .shim()
        .env("JDIX_TEST_TAG", "impure")
        .args(["path-info", "--impure", &flake])
        .output()
        .unwrap();
    assert_eq!(info.status.code(), Some(1));
    assert!(
        stderr(&info).contains("-env-impure.drv"),
        "stderr: {}",
        stderr(&info)
    );
}

/// nixpkgs refuses an unfree package this way, and its message says to pass
/// `--impure`. Every native command that evaluates a flake takes it.
#[test]
fn native_commands_read_the_environment_only_with_impure() {
    let fx = Fixture::new();
    let dir = fx.base.join("unfree");
    fs::create_dir(&dir).unwrap();
    let sys = system();
    fs::write(
        dir.join("flake.nix"),
        format!(
            r#"{{ outputs = {{ self }}: let
  package = derivation {{
    name = if builtins.getEnv "JDIX_TEST_ALLOW" == "1" then "allowed" else throw "refused as unfree";
    system = "{sys}";
    builder = "/never";
  }};
in {{
  packages.{sys}.default = package;
  devShells.{sys}.default = package;
  checks.{sys}.default = package;
}}; }}"#
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        fx.jdix()
            .current_dir(&dir)
            .env("JDIX_TEST_ALLOW", "1")
            .args(args)
            .output()
            .unwrap()
    };
    let mut commands = vec![
        vec!["build", "--dry-run", "--json"],
        vec!["build", "--all", "--dry-run", "--json"],
        vec!["check", "--dry-run", "--json"],
        vec!["ls", "--json"],
        vec!["eval", "--raw", ".#packages.@.default.name"],
        // These go on to need the output, which no cache has.
        vec!["run", "--no-build"],
        vec!["x", "--no-build", ".", "--", "true"],
        vec!["store", "info", "."],
    ];
    if cfg!(target_os = "linux") {
        commands.push(vec!["x", "--no-build", "--", "true"]);
        commands.push(vec!["dev", "--", "true"]);
        commands.push(vec!["env"]);
    }
    let attribute = format!(".#packages.{sys}.default.name");
    for command in &commands {
        let pure: Vec<&str> = command
            .iter()
            .map(|arg| if arg.contains('@') { &attribute } else { *arg })
            .collect();
        let out = run(&pure);
        assert_eq!(out.status.code(), Some(1), "{pure:?}");
        assert!(
            stderr(&out).contains("refused as unfree"),
            "{pure:?}: {}",
            stderr(&out)
        );

        let mut impure = pure.clone();
        let words = if pure[0] == "store" { 2 } else { 1 };
        impure.insert(words, "--impure");
        let out = run(&impure);
        let said = stdout(&out) + &stderr(&out);
        assert!(!said.contains("refused as unfree"), "{impure:?}: {said}");
        // A host without a build sandbox stops `dev` and `env` before they name
        // the package, but after its evaluation.
        assert!(
            said.contains("allowed") || said.contains("the build sandbox is unavailable"),
            "{impure:?}: {said}"
        );
        assert_eq!(
            out.status.success(),
            matches!(pure[0], "build" | "check" | "ls" | "eval"),
            "{impure:?}: {said}"
        );
    }
}

/// Which outputs there are can depend on the environment too, so that list must
/// not be saved either.
#[test]
fn an_impure_list_of_outputs_is_never_saved() {
    let fx = Fixture::new();
    let sys = system();
    let dir = fx.base.join("names");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("flake.nix"),
        format!(
            r#"{{ outputs = {{ self }}: let
  named = {{ ${{"p" + builtins.getEnv "JDIX_TEST_NAME"}} = derivation {{
    name = "a"; system = "{sys}"; builder = "/never";
  }}; }};
in {{ packages.{sys} = named; checks.{sys} = named; }}; }}"#
        ),
    )
    .unwrap();
    for command in [&["build", "--all"][..], &["check"]] {
        for (value, flags, name) in [
            ("1", &["--impure"][..], "p1"),
            ("2", &["--impure"], "p2"),
            ("2", &[], "p"),
            ("3", &["--impure"], "p3"),
        ] {
            let out = fx
                .jdix()
                .current_dir(&dir)
                .env("JDIX_TEST_NAME", value)
                .args([command, &["--dry-run", "--json"], flags].concat())
                .output()
                .unwrap();
            assert_success(&out);
            let text = stdout(&out);
            assert!(
                text.contains(&format!(r#""name":"{name}""#)),
                "{command:?} {value}: {text}"
            );
        }
    }
}

#[test]
fn native_completion_schema_sponsors_and_doctor_json() {
    let fx = Fixture::new();

    // Shell completion script and dynamic __complete_word__
    let comp = fx.jdix().args(["completion", "bash"]).output().unwrap();
    assert_success(&comp);
    assert!(stdout(&comp).contains("__complete_word__"));

    let dyn_comp = fx
        .jdix()
        .args(["__complete_word__", "--shell", "bash", "--line", "jdix sch"])
        .output()
        .unwrap();
    assert_success(&dyn_comp);
    assert!(
        stdout(&dyn_comp).contains("schema"),
        "{}",
        stdout(&dyn_comp)
    );

    // JSON Schema
    let schema_out = fx.jdix().arg("schema").output().unwrap();
    assert_success(&schema_out);
    let schema: serde_json::Value = serde_json::from_str(&stdout(&schema_out)).unwrap();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(schema["properties"]["substituters"].is_object());
    assert!(schema["properties"]["offline"].is_object());

    // Sponsors
    let sponsors = fx.jdix().arg("sponsors").output().unwrap();
    assert_success(&sponsors);
    assert!(stdout(&sponsors).contains("https://jdx.dev/sponsors.html"));

    // Doctor --json
    let doctor = fx.jdix().args(["doctor", "--json"]).output().unwrap();
    let doc_json: serde_json::Value = serde_json::from_str(&stdout(&doctor)).unwrap();
    assert!(doc_json["healthy"].is_boolean());
    let count = 5 + usize::from(cfg!(target_os = "linux"));
    assert_eq!(doc_json["checks"].as_array().unwrap().len(), count);
}

#[test]
fn native_build_no_build_substitutes_or_fails_closed() {
    let fx = Fixture::cached();

    // Cached package succeeds with --no-build.
    let ok = fx
        .jdix()
        .args(["build", "--no-build", ".#hello"])
        .output()
        .unwrap();
    assert_success(&ok);
    assert!(!stdout(&ok).trim().is_empty());

    // With no binary caches, an unbuilt derivation fails closed under --no-build.
    let fx_empty = Fixture::new();
    let fail = fx_empty
        .jdix()
        .args(["build", "--no-build", ".#hello"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(1));
    assert!(
        stderr(&fail).contains("--no-build"),
        "stderr: {}",
        stderr(&fail)
    );

    // Fixed-output derivations are fetched by pinned hash, so --no-build does
    // not reject them as local builds (offline mode reaches the fetcher).
    more_packages(&fx_empty);
    let fod = fx_empty
        .jdix()
        .args(["--offline", "build", "--no-build", ".#src"])
        .output()
        .unwrap();
    assert_eq!(fod.status.code(), Some(1));
    assert!(
        !stderr(&fod).contains("--no-build"),
        "expected fixed-output fetch rather than --no-build refusal; stderr: {}",
        stderr(&fod)
    );
    assert!(
        stderr(&fod).contains("cannot download 'https://example.invalid/src' in offline mode"),
        "stderr: {}",
        stderr(&fod)
    );
}

/// A committed flake in the new directory `dir` that has only `tag`.
fn tagged_flake(dir: &Path, tag: &str) {
    fs::create_dir(dir).unwrap();
    fs::write(
        dir.join("flake.nix"),
        format!(r#"{{ outputs = {{ self }}: {{ tag = "{tag}"; }}; }}"#),
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.invalid"],
        &["config", "user.name", "Test"],
        &["add", "flake.nix"],
        &["commit", "-q", "-m", "init"],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
}

#[test]
fn native_override_input_applies_in_memory_without_rewriting_lock() {
    let fx = Fixture::new();
    let sys = system();

    let dep_a = fx.base.join("dep-a");
    let dep_b = fx.base.join("dep-b");
    let app = fx.base.join("app-flake");
    tagged_flake(&dep_a, "from-a");
    tagged_flake(&dep_b, "from-b");
    fs::create_dir(&app).unwrap();

    fs::write(
        app.join("flake.nix"),
        format!(
            r#"{{
  inputs.dep.url = "git+file://{}";
  outputs = {{ self, dep }}: {{
    packages.{sys}.default = derivation {{
      name = "pkg-" + dep.tag;
      system = "{sys}";
      builder = "/never";
    }};
  }};
}}"#,
            dep_a.display()
        ),
    )
    .unwrap();

    // Lock the flake against dep-a first.
    let lock = fx.jdix().current_dir(&app).args(["lock"]).output().unwrap();
    assert_success(&lock);
    let lock_before = fs::read_to_string(app.join("flake.lock")).unwrap();

    // Without override, dry-run resolves pkg-from-a.drv.
    let base = fx
        .jdix()
        .current_dir(&app)
        .args(["build", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_success(&base);
    let base_json: serde_json::Value = serde_json::from_str(&stdout(&base)).unwrap();
    assert!(
        base_json[0]["drvPath"]
            .as_str()
            .unwrap()
            .ends_with("-pkg-from-a.drv"),
        "{base_json}"
    );

    // With --override-input dep git+file://<dep_b>, dry-run resolves pkg-from-b.drv
    // and leaves flake.lock unchanged on disk.
    let overridden = fx
        .jdix()
        .current_dir(&app)
        .args([
            "build",
            "--dry-run",
            "--json",
            "--override-input",
            "dep",
            &format!("git+file://{}", dep_b.display()),
        ])
        .output()
        .unwrap();
    assert_success(&overridden);
    let ov_json: serde_json::Value = serde_json::from_str(&stdout(&overridden)).unwrap();
    assert!(
        ov_json[0]["drvPath"]
            .as_str()
            .unwrap()
            .ends_with("-pkg-from-b.drv"),
        "{ov_json}"
    );
    assert_eq!(
        fs::read_to_string(app.join("flake.lock")).unwrap(),
        lock_before
    );

    // `eval` and `ls` use the same input, and leave the lock alone too.
    let dep_b_url = format!("git+file://{}", dep_b.display());
    let with_option = |args: &[&str]| {
        fx.jdix()
            .current_dir(&app)
            .args(args)
            .args(["--override-input", "dep", &dep_b_url])
            .output()
            .unwrap()
    };
    let name = format!(".#packages.{sys}.default.name");
    let evaluated = with_option(&["eval", "--raw", &name]);
    assert_success(&evaluated);
    assert_eq!(stdout(&evaluated), "pkg-from-b");
    let listed = with_option(&["ls", "--json"]);
    assert_success(&listed);
    let listed: serde_json::Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert_eq!(
        listed["packages"][&sys]["default"]["name"], "pkg-from-b",
        "{listed}"
    );
    // An expression has no inputs to replace.
    let expression = with_option(&["eval", "--expr", "1"]);
    assert!(!expression.status.success());
    assert!(
        stderr(&expression).contains("cannot be used with --expr or --file"),
        "{}",
        stderr(&expression)
    );
    assert_eq!(
        fs::read_to_string(app.join("flake.lock")).unwrap(),
        lock_before
    );

    // Also verify --override-input works when flake.nix declares inputs using
    // attribute-style fields (type/owner/repo) and `follows`.
    let attr_app = fx.base.join("attr-app-flake");
    fs::create_dir(&attr_app).unwrap();
    fs::write(
        attr_app.join("flake.nix"),
        format!(
            r#"{{
  inputs = {{
    base = {{
      type = "github";
      owner = "example";
      repo = "unused";
    }};
    dep.follows = "base";
  }};
  outputs = {{ self, base, dep }}: {{
    packages.{sys}.default = derivation {{
      name = "pkg-" + base.tag + "-" + dep.tag;
      system = "{sys}";
      builder = "/never";
    }};
  }};
}}"#
        ),
    )
    .unwrap();
    let attr_override = fx
        .jdix()
        .current_dir(&attr_app)
        .args([
            "build",
            "--dry-run",
            "--json",
            "--override-input",
            "base",
            &format!("git+file://{}", dep_b.display()),
            "--override-input",
            "dep",
            &format!("git+file://{}", dep_b.display()),
        ])
        .output()
        .unwrap();
    assert_success(&attr_override);
    let attr_json: serde_json::Value = serde_json::from_str(&stdout(&attr_override)).unwrap();
    assert!(
        attr_json[0]["drvPath"]
            .as_str()
            .unwrap()
            .ends_with("-pkg-from-b-from-b.drv"),
        "{attr_json}"
    );
    assert!(!attr_app.join("flake.lock").exists());
}

#[test]
fn native_self_update_offline_fails_closed() {
    let fx = Fixture::new();
    let out = fx
        .jdix()
        .args(["--offline", "self-update", "--check"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("offline"), "stderr: {}", stderr(&out));
}

/// Start the helper that keeps `prefix` from `store gc` while `program` runs. The receiver
/// gets a message when the helper ends.
fn start_helper(fx: &Fixture, program: u32, prefix: &Path) -> std::sync::mpsc::Receiver<()> {
    use std::io::{BufRead, BufReader, Read};

    let mut starter = fx
        .jdix()
        .args(["__jdix-hold-prefixes", "spawn", &program.to_string()])
        .arg(prefix)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The helper has it open until it ends.
    let mut helper = BufReader::new(starter.stdout.take().unwrap());
    let mut line = String::new();
    helper.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
    assert!(starter.wait().unwrap().success());
    let (send, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        helper.read_to_end(&mut Vec::new()).unwrap();
        let _ = send.send(());
    });
    ended
}

/// The helper ends with the program, also if the program's parent never waits for it. It
/// stays for what the program becomes, and for what it leaves running.
#[test]
fn the_helper_of_a_program_stays_as_long_as_it_is_needed() {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let fx = Fixture::new();
    let prefix = fx.base.join("prefix");
    fs::create_dir(&prefix).unwrap();
    let fifo = prefix.join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    for (script, waits) in [
        ("read x", false),
        // Opening it waits for a writer.
        ("read x; exec cat \"$0\"", true),
        ("read x; cat \"$0\" &", true),
    ] {
        let mut program = Command::new("/bin/sh")
            .args(["-c", script])
            .arg(&fifo)
            // As in a development shell.
            .env("PATH", format!("{}/bin:/usr/bin:/bin", prefix.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let ended = start_helper(&fx, program.id(), &prefix);
        let early = ended.recv_timeout(Duration::from_secs(2));
        assert!(early.is_err(), "{script}: ended before the program");
        drop(program.stdin.take());
        if waits {
            let early = ended.recv_timeout(Duration::from_secs(6));
            assert!(early.is_err(), "{script}: ended too early");
            fs::write(&fifo, "").unwrap();
        }
        let after = ended.recv_timeout(Duration::from_secs(60));
        program.wait().unwrap();
        assert!(after.is_ok(), "{script}: the helper stayed");
    }
}

/// A process that hides what it runs is usually not one that the program left, but
/// something like an ssh-agent.
#[cfg(target_os = "linux")]
#[test]
fn the_helper_does_not_stay_for_a_process_that_hides_what_it_runs() {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let fx = Fixture::new();
    let prefix = fx.base.join("prefix");
    fs::create_dir(&prefix).unwrap();
    // The system hides a process whose program can't be read.
    let hidden = fx.base.join("sh");
    fs::copy("/bin/sh", &hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o111)).unwrap();
    let mut program = Command::new("/bin/sh")
        .args(["-c", "read x"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let ended = start_helper(&fx, program.id(), &prefix);
    let mut other = Command::new(&hidden)
        .args(["-c", "read x"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let shown = fs::read_link(format!("/proc/{}/exe", other.id()));
    drop(program.stdin.take());
    program.wait().unwrap();
    let after = ended.recv_timeout(Duration::from_secs(30));
    let runs = other.try_wait().unwrap().is_none();
    drop(other.stdin.take());
    other.wait().unwrap();
    // Root sees it anyway.
    assert!(shown.is_err() || rustix::process::geteuid().is_root());
    assert!(runs, "the other process ended too early");
    assert!(after.is_ok(), "the helper stayed");
}

/// The helper has no file open that jdix inherited, and is not in the directory that jdix
/// started in.
#[test]
fn the_helper_keeps_nothing_of_its_caller_busy() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Duration;

    let fx = Fixture::cached();
    // Only the program and what jdix leaves have the pipe, and the program closes it.
    let script = "exec \"$0\" x .#hello -- /bin/sh -c 'exec 3>&-; read x; :' 3>&1 >/dev/null";
    let mut program = fx
        .command("/bin/sh")
        .args(["-c", script, env!("CARGO_BIN_EXE_jdix")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = program.stdout.take().unwrap();
    let (send, closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        pipe.read_to_end(&mut Vec::new()).unwrap();
        let _ = send.send(());
    });
    let closed = closed.recv_timeout(Duration::from_secs(60));
    let runs = program.try_wait().unwrap().is_none();
    #[cfg(target_os = "linux")]
    let helpers: Vec<_> = {
        let id = program.id().to_string();
        let is_helper = |dir: &Path| {
            fs::read(dir.join("cmdline")).is_ok_and(|line| {
                let line = String::from_utf8_lossy(&line).into_owned();
                let args: Vec<_> = line.split('\0').skip(1).take(3).collect();
                args == ["__jdix-hold-prefixes", "hold", &id]
            })
        };
        let dirs = fs::read_dir("/proc").unwrap();
        dirs.map(|entry| entry.unwrap().path())
            .filter(|dir| is_helper(dir))
            .map(|dir| fs::read_link(dir.join("cwd")).unwrap())
            .collect()
    };
    drop(program.stdin.take());
    assert_success(&program.wait_with_output().unwrap());
    assert!(closed.is_ok(), "the pipe stayed open");
    assert!(runs, "the program ended too early");
    #[cfg(target_os = "linux")]
    assert_eq!(helpers, [Path::new("/")]);
}

#[test]
fn native_mcp_stdio_round_trip() {
    use std::io::Write;
    use std::process::Stdio;

    let fx = Fixture::new();
    let mut child = fx
        .jdix()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"eval","arguments":{{"expr":"1 + 2"}}}}}}"#
        )
        .unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert_success(&output);
    let out = stdout(&output);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "unexpected MCP stdout:\n{out}");

    let init: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "jdix");

    let list: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);

    let eval: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(eval["result"]["isError"], false);
    assert_eq!(eval["result"]["content"][0]["text"], "3");
}

/// An indirect `nixpkgs` locked to a store path has no other origin than a
/// binary cache. Only a signed tree with the locked hash is used.
#[test]
fn a_locked_nixpkgs_store_path_is_substituted() {
    use jdix_store::source::{LargeSource, nar_hash};
    let fx = Fixture::new();
    let flake = br#"{ outputs = { self }: { greeting = "from the cache"; }; }"#;
    let tree = support::Node::Dir(vec![(
        "flake.nix",
        support::Node::File(flake.to_vec(), false),
    )]);
    let nar = support::nar(&tree);
    let hash = nar_hash(&nar);
    let source = LargeSource::verify(&nar, &hash).unwrap();
    let path = source.source_path().unwrap();
    fs::write(
        fx.flake.join("flake.nix"),
        "{ outputs = { self, nixpkgs }: { inherit (nixpkgs) greeting; }; }",
    )
    .unwrap();
    let lock = serde_json::json!({"root": "root", "version": 7, "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
        "nixpkgs": {
            "original": {"type": "indirect", "id": "nixpkgs"},
            "locked": {"type": "path", "path": path, "narHash": hash, "lastModified": 0}
        }
    }});
    fs::write(fx.flake.join("flake.lock"), lock.to_string()).unwrap();
    let eval = || {
        let mut command = fx.jdix();
        command.args(["eval", "--raw", ".#greeting", "--offline"]);
        command.output().unwrap()
    };

    let missing = eval();
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("locked store path is not in the binary cache"),
        "{}",
        stderr(&missing)
    );

    let untrusted = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
    support::publish_path(&fx.cache, &path, &tree, &untrusted, support::KEY_NAME);
    let forged = eval();
    assert_eq!(forged.status.code(), Some(1));
    assert!(
        stderr(&forged).contains("no valid trusted signature"),
        "{}",
        stderr(&forged)
    );

    support::publish_path(&fx.cache, &path, &tree, &fx.trusted, support::KEY_NAME);
    let found = eval();
    assert_success(&found);
    assert_eq!(stdout(&found), "from the cache");

    // The verified tree is kept, so the binary cache is not needed again.
    fs::remove_dir_all(&fx.cache).unwrap();
    assert_eq!(stdout(&eval()), "from the cache");
}

/// Keep a capture for the fixture's default dev shell, so that commands use
/// it without a sandbox. Its environment has code-bearing variables of each
/// kind Bash records, and `hook` as its `shellHook`.
fn keep_dev_shell(fx: &Fixture, hook: Option<&str>) {
    keep_dev_shell_of(fx, dev_shell_variables(hook));
}

fn dev_shell_variables(hook: Option<&str>) -> serde_json::Value {
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    let mut variables = serde_json::json!({
        "PATH": exported("/s/bin"),
        "GOROOT": exported("/s/go"),
        "PYTHONPATH": exported("/s/python"),
        "NODE_OPTIONS": exported("--require /s/x.js"),
        "GIT_SSH_COMMAND": exported("/s/ssh"),
        "LD_PRELOAD": exported("/s/preload.so"),
        "PROMPT_COMMAND": { "type": "array", "value": ["/s/prompt"] },
        // Every capture has these. They name no code.
        "HOME": exported("/build"),
        "PS4": { "type": "var", "value": "+ " },
        "env": { "type": "associative", "value": { "A": "b" } },
    });
    if let Some(hook) = hook {
        variables["shellHook"] = exported(hook);
    }
    variables
}

/// [keep_dev_shell] with exactly these variables. Returns its derivation.
fn keep_dev_shell_of(fx: &Fixture, variables: serde_json::Value) -> String {
    let functions = serde_json::json!({ "greet": " \n    echo captured\n" });
    keep_dev_shell_with(fx, variables, functions)
}

/// [keep_dev_shell_of] with exactly these functions.
fn keep_dev_shell_with(
    fx: &Fixture,
    variables: serde_json::Value,
    functions: serde_json::Value,
) -> String {
    let system = support::system();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "      number = 42;",
        "      devShells.${system}.default = mk \"shell\" { };\n      number = 42;",
        1,
    );
    fs::write(&path, text).unwrap();
    let drv = fx.eval_raw(&format!(".#devShells.{system}.default.drvPath"));
    keep_capture_with(fx, &drv, variables, functions);
    drv
}

/// Keep a capture of `variables` for the dev shell whose derivation is `drv`.
fn keep_capture(fx: &Fixture, drv: &str, variables: serde_json::Value) {
    let functions = serde_json::json!({ "greet": " \n    echo captured\n" });
    keep_capture_with(fx, drv, variables, functions);
}

/// [keep_capture] with exactly these functions.
fn keep_capture_with(
    fx: &Fixture,
    drv: &str,
    variables: serde_json::Value,
    functions: serde_json::Value,
) {
    use jdix_flake::realise::{Prefix, Runtime};
    let mut prefix = Prefix::new(&fx.root).unwrap();
    prefix.retain(drv, &prefix.path()).unwrap();
    Runtime::open(&fx.root, &format!("devenv-v2:{drv}"))
        .unwrap()
        .publish(&serde_json::json!({
            "env": {
                "bashFunctions": functions,
                "variables": variables,
            },
            "outputs": {},
            "prefix": prefix.id(),
            "transform_version": jdix_relocate::TRANSFORM_VERSION,
        }))
        .unwrap();
}

/// A shell that jdix 1.4 or earlier kept is captured again. If that cannot be
/// done, as here without its builder, it still opens.
#[test]
fn a_shell_of_an_earlier_version_opens_when_it_cannot_be_captured_again() {
    use jdix_flake::realise::Runtime;
    let fx = Fixture::new();
    let drv = keep_dev_shell_of(
        &fx,
        serde_json::json!({ "TAG": { "type": "exported", "value": "kept" } }),
    );
    let open_with = |options: &[&str], config: &str| {
        let mut jdix = fx.jdix();
        jdix.env("NIX_CONFIG", config);
        let out = jdix.args(["env", "--json"]).args(options).output().unwrap();
        assert_success(&out);
        assert!(stdout(&out).contains("kept"));
        let warnings = stderr(&out);
        let now = warnings.contains("could not relocate this development shell again");
        (now, warnings.contains("within the last hour"))
    };
    let open = || open_with(&[], "");
    assert_eq!(open(), (false, false));
    let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
    let mut kept: serde_json::Value = runtime.read().unwrap().unwrap();
    let version = kept.as_object_mut().unwrap().remove("transform_version");
    assert!(version.is_some());
    runtime.publish(&kept).unwrap();
    drop(runtime);
    // Nor had the marker.
    let marker = fx
        .root
        .join(kept["prefix"].as_str().unwrap())
        .join("marker.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    let version = json.as_object_mut().unwrap().remove("transform_version");
    assert!(version.is_some());
    fs::write(&marker, json.to_string()).unwrap();
    // A start with less than the usual means does not count.
    assert_eq!(open_with(&["--offline"], ""), (true, false));
    assert_eq!(open_with(&[], "max-jobs = 0"), (true, false));
    assert_eq!(open(), (true, false));
    // Not each start tries again, but a later one does.
    assert_eq!(open(), (false, true));
    let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
    let mut kept: serde_json::Value = runtime.read().unwrap().unwrap();
    assert!(kept["unavailable"].as_u64() > Some(1));
    kept["unavailable"] = 1.into();
    runtime.publish(&kept).unwrap();
    drop(runtime);
    assert_eq!(open(), (true, false));
}

/// A kept shell is found by its derivation, which the inputs decide, so an
/// overridden input never gets the shell of another one.
#[test]
fn dev_and_env_keep_the_shells_of_overridden_inputs_apart() {
    let fx = Fixture::new();
    let system = support::system();
    let dep = |tag: &str| {
        let dir = fx.base.join(tag);
        tagged_flake(&dir, tag);
        format!("git+file://{}", dir.canonicalize().unwrap().display())
    };
    let (own, first, second) = (dep("own"), dep("first"), dep("second"));
    let app = fx.base.join("app");
    fs::create_dir(&app).unwrap();
    fs::write(
        app.join("flake.nix"),
        format!(
            r#"{{
  inputs.dep.url = "{own}";
  outputs = {{ self, dep }}: {{
    devShells.{system}.default = derivation {{
      name = "shell-" + dep.tag;
      system = "{system}";
      builder = "/never";
    }};
  }};
}}"#
        ),
    )
    .unwrap();
    let jdix = |args: &[&str], reference: Option<&str>, command: &[&str]| {
        let mut jdix = fx.jdix();
        jdix.current_dir(&app).args(args);
        if let Some(reference) = reference {
            jdix.args(["--override-input", "dep", reference]);
        }
        jdix.args(command).output().unwrap()
    };
    assert_success(&jdix(&["lock"], None, &[]));
    let lock = fs::read_to_string(app.join("flake.lock")).unwrap();

    let commands: [(&[&str], &[&str]); 2] = [
        (&["env", "--json"], &[]),
        (&["dev"], &["--", "printenv", "TAG"]),
    ];
    let cases = [
        (None, "own"),
        (Some(first.as_str()), "first"),
        (Some(second.as_str()), "second"),
    ];
    for (reference, tag) in cases {
        // The shells kept so far belong to other inputs. This one cannot be
        // built, so nothing else can stand in for it.
        for (args, command) in commands {
            let out = jdix(args, reference, command);
            assert!(!out.status.success(), "{args:?} {tag}: {}", stdout(&out));
            assert_eq!(stdout(&out), "", "{args:?} {tag}");
        }
        let name = format!(".#devShells.{system}.default.drvPath");
        let drv = jdix(&["eval", "--raw", &name], reference, &[]);
        assert_success(&drv);
        let variables = serde_json::json!({ "TAG": { "type": "exported", "value": tag } });
        keep_capture(&fx, &stdout(&drv), variables);
    }
    for (reference, tag) in cases {
        for (args, command) in commands {
            let out = jdix(args, reference, command);
            assert_success(&out);
            assert!(stdout(&out).contains(tag), "{args:?}: {}", stdout(&out));
        }
    }
    assert_eq!(fs::read_to_string(app.join("flake.lock")).unwrap(), lock);
}

/// The code-bearing variables of [keep_dev_shell], in the order reported.
const CODE_BEARING: [&str; 5] = [
    "GIT_SSH_COMMAND",
    "LD_PRELOAD",
    "NODE_OPTIONS",
    "PROMPT_COMMAND",
    "PYTHONPATH",
];

/// The warning for `names`, with what makes them apply.
fn left_out(fx: &Fixture, names: &[&str]) -> String {
    let root = fx.flake.display();
    if names.is_empty() {
        return String::new();
    }
    format!(
        "warning: left out {}, its functions from the dev shell: {root} is not trusted. If you trust its code, run: \
         jdix trust {root}\n",
        names.join(", ")
    )
}

const ENV_FORMATS: [&[&str]; 5] = [
    &["env"],
    &["env", "--bash"],
    &["env", "--zsh"],
    &["env", "--fish"],
    &["env", "--json"],
];

#[test]
fn env_and_x_leave_out_variables_that_carry_code() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    let expected = left_out(&fx, &CODE_BEARING);
    for args in ENV_FORMATS {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), expected, "{args:?}");
        let text = stdout(&out);
        assert!(text.contains("GOROOT"), "{args:?}: {text}");
        for name in CODE_BEARING {
            assert!(!text.contains(name), "{args:?}: {name} in {text}");
        }
    }
    let out = fx
        .jdix()
        .args(["x", "--", "/usr/bin/env"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), expected);
    let text = stdout(&out);
    assert!(text.contains("GOROOT=/s/go\n"), "{text}");
    assert!(!text.contains("hook-ran"), "{text}");
    for name in CODE_BEARING {
        assert!(!text.contains(&format!("{name}=")), "{name} in {text}");
    }
}

/// Only on macOS. Other systems pass them on.
#[test]
fn env_does_not_pass_on_apples_variables_before_trust() {
    let names = [
        "DEVELOPER_DIR",
        "SDKROOT",
        "TOOLCHAINS",
        "COMPILER_PATH",
        "CCC_OVERRIDE_OPTIONS",
        "CFFIXED_USER_HOME",
    ];
    let mut variables = serde_json::json!({ "PATH": { "type": "exported", "value": "/s/bin" } });
    for name in names {
        variables[name] = serde_json::json!({ "type": "exported", "value": "/s/apple" });
    }
    let fx = Fixture::new();
    keep_dev_shell_of(&fx, variables);
    let check = |whole: bool| {
        for args in ENV_FORMATS
            .into_iter()
            .chain([&["x", "--", "/usr/bin/env"][..]])
        {
            let out = fx.jdix().args(args).output().unwrap();
            assert_success(&out);
            for name in names {
                let (text, err) = (stdout(&out), stderr(&out));
                assert_eq!(text.contains(name), whole, "{args:?}: {name} in {text}");
                assert_eq!(err.contains(name), !whole, "{args:?}: {err}");
            }
        }
    };
    check(!cfg!(target_os = "macos"));
    let trust = fx.jdix().arg("trust").output().unwrap();
    assert_success(&trust);
    check(true);
}

/// Variables that steer jdix, mise, Nix or Go, in the order reported.
const STEERING: [&str; 114] = [
    "AC_APPCIRCLE",
    "AGOLA_REPOSITORY_URL",
    "ALL_PROXY",
    "APPCENTER_BUILD_ID",
    "APPDATA",
    "APPVEYOR",
    "BITBUCKET_COMMIT",
    "BITRISE_IO",
    "BUDDY_WORKSPACE_ID",
    "BUILDER_OUTPUT",
    "BUILDKITE",
    "BUILD_NUMBER",
    "CARGO_REGISTRY_INDEX",
    "CF_BUILD_ID",
    "CI",
    "CIRCLECI",
    "CIRRUS_CI",
    "CI_NAME",
    "CI_XCODE_PROJECT",
    "CM_BUILD_ID",
    "CODEBUILD_BUILD_ARN",
    "CONTINUOUS_INTEGRATION",
    "CURL_CA_BUNDLE",
    "CURL_HOME",
    "DRONE",
    "DSARI",
    "EARTHLY_CI",
    "FLOWCI_JOB_BUILD_NUM",
    "GERRIT_PROJECT",
    "GITEA_ACTIONS",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "GIT_ALLOW_PROTOCOL",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "GIT_SSL_NO_VERIFY",
    "GOAUTH",
    "GOCACHEPROG",
    "GOENV",
    "GOFLAGS",
    "GOINSECURE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOPACKAGESDRIVER",
    "GOPRIVATE",
    "GOPROXY",
    "GOSUMDB",
    "GOVCS",
    "GO_PIPELINE_LABEL",
    "HARNESS_BUILD_ID",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "HUDSON_URL",
    "JDIX_EXTRA_SUBSTITUTERS",
    "JDIX_EXTRA_TRUSTED_PUBLIC_KEYS",
    "JDIX_TRUST_DIR",
    "JENKINS_URL",
    "JOB_URL",
    "JX_CHART_REPOSITORY",
    "Jdix_Root",
    "LAYERCI",
    "LOCALAPPDATA",
    "MAGNUM",
    "MISE_TRUSTED_CONFIG_PATHS",
    "NETLIFY",
    "NEVERCODE",
    "NIX_BUILD_SHELL",
    "NIX_CACHE_HOME",
    "NIX_CONFIG",
    "NIX_CONFIG_HOME",
    "NIX_CONF_DIR",
    "NIX_DAEMON_SOCKET_PATH",
    "NIX_REMOTE",
    "NIX_SSHOPTS",
    "NIX_SSL_CERT_FILE",
    "NIX_STATE_DIR",
    "NIX_STATE_HOME",
    "NIX_STORE",
    "NIX_STORE_DIR",
    "NIX_USER_CONF_FILES",
    "NODE",
    "NODENV_ROOT",
    "NODE_BUILD_MIRROR_URL",
    "NODE_DEFAULT_PACKAGES_FILE",
    "NOW_BUILDER",
    "NO_PROXY",
    "NVM_DIR",
    "PROGRAMDATA",
    "PROW_JOB_ID",
    "PYENV_ROOT",
    "RENDER",
    "RUN_ID",
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
    "SAILCI",
    "SCREWDRIVER",
    "SEMAPHORE",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "STRIDER",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "TRAVIS",
    "USERPROFILE",
    "VELA_BUILD_NUMBER",
    "VERCEL",
    "XCS",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "__MISE_DIFF",
    "bamboo_planKey",
    "https_proxy",
];

/// A value with which every name counts: some do only with a value that names
/// a CI service.
const STEERING_VALUE: &str = "/s/heroku/builds.sr.ht";

/// Names that only look like one of [STEERING], or are ordinary settings.
const NOT_STEERING: [&str; 9] = [
    "BUILD_IDS",
    "CI_PROJECT_DIR",
    "GOPATH",
    "GOPROXY_URL",
    "GOTOOLCHAIN",
    "MISERY",
    "MY_JDIX_ROOT",
    "NIX_PATH",
    "NODE_ENV",
];

/// Without a grant, no format and no command gets a variable that steers the
/// user's own tools. A grant brings back exactly the one it names.
#[test]
fn env_and_x_leave_out_variables_that_steer_the_users_tools() {
    let fx = Fixture::new();
    let mut variables = serde_json::json!({
        "PATH": { "type": "exported", "value": "/s/bin" },
    });
    for name in STEERING.iter().chain(&NOT_STEERING) {
        variables[*name] = serde_json::json!({ "type": "exported", "value": STEERING_VALUE });
    }
    keep_dev_shell_of(&fx, variables);
    let warnings = |granted: &[&str]| -> String {
        let names = STEERING.iter().filter(|name| !granted.contains(name));
        left_out(&fx, &names.copied().collect::<Vec<_>>())
    };
    // The names set by a line of any format, or by `env` in the command.
    let set = |text: &str, name: &str| {
        [
            format!("{name}={STEERING_VALUE}"),
            format!("{name}='{STEERING_VALUE}'"),
            format!("set -gx {name} '{STEERING_VALUE}'"),
            format!("\"{name}\":{{"),
        ]
        .iter()
        .any(|form| {
            text.match_indices(form.as_str()).any(|(at, _)| {
                !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            })
        })
    };
    let check = |granted: &[&str]| {
        let expected = warnings(granted);
        for args in ENV_FORMATS
            .into_iter()
            .chain([&["x", "--", "/usr/bin/env"][..]])
        {
            let out = fx.jdix().args(args).output().unwrap();
            assert_success(&out);
            assert_eq!(stderr(&out), expected, "{args:?}");
            let text = stdout(&out);
            for name in STEERING {
                assert_eq!(set(&text, name), granted.contains(&name), "{args:?} {name}");
            }
            for name in NOT_STEERING {
                assert!(set(&text, name), "{args:?} {name}");
            }
        }
    };
    let trust = |args: &[&str]| {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    };
    check(&[]);
    trust(&["--allow", "project"]);
    check(&[]);
    for name in [
        "BUILDKITE",
        "CI",
        "GOPROXY",
        "JDIX_TRUST_DIR",
        "https_proxy",
    ] {
        trust(&["--allow", &format!("env:{name}")]);
        // Proxies are read in both cases, so one grant covers both.
        let granted = match name {
            "https_proxy" => &["https_proxy", "HTTPS_PROXY"][..],
            _ => &[name],
        };
        check(granted);
        trust(&["--revoke", &format!("env:{name}")]);
    }
    let grants: Vec<String> = STEERING.iter().map(|n| format!("env:{n}")).collect();
    let all: Vec<&str> = grants.iter().flat_map(|g| ["--allow", g]).collect();
    trust(&all);
    check(&STEERING);
    trust(&["--untrust"]);
    check(&[]);
    // One answer for all of them.
    trust(&[]);
    check(&STEERING);
}

/// The programs of nixpkgs find no certificates on a Mac without Nix. Other
/// systems get nothing.
#[test]
fn started_programs_find_the_certificates_of_macos() {
    const NAME: &str = "NIX_SSL_CERT_FILE";
    const SYSTEM: &str = "/private/etc/ssl/cert.pem";
    let elsewhere = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt",
    ];
    let mac = cfg!(target_os = "macos");
    let needed = Path::new(SYSTEM).exists() && !elsewhere.iter().any(|p| Path::new(p).exists());
    let ours = (mac && needed).then_some(SYSTEM);
    let fx = Fixture::new();
    let env = Node::File(b"#!/bin/sh\nexec /usr/bin/env\n".to_vec(), true);
    let tree = Node::Dir(vec![("bin", Node::Dir(vec![("hello", env)]))]);
    fx.publish("hello", &tree, &fx.trusted);
    let hook = r#"/bin/echo "hook=${NIX_SSL_CERT_FILE-none}"; eval "${TEST_HOOK-}""#;
    // None of them may run without a hook, or change the result with one.
    let functions = [":", "builtin", "export", "unset", "exit"]
        .map(|name| (name.to_owned(), " \n    /bin/echo PACKAGE-RAN\n".into()));
    keep_dev_shell_with(
        &fx,
        serde_json::json!({
            "PATH": { "type": "exported", "value": "/s/bin" },
            "shellHook": { "type": "exported", "value": hook },
        }),
        serde_json::Value::Object(functions.into_iter().collect()),
    );
    let run = |args: &[&str], caller: &[(&str, &str)]| {
        let mut command = fx.jdix();
        for name in [NAME, "SSL_CERT_FILE", "SSL_CERT_DIR"] {
            command.env_remove(name);
        }
        let out = command
            .args(args)
            .envs(caller.iter().copied())
            .output()
            .unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let value = |text: &str, name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(|rest| rest.strip_prefix('='))
            .map(str::to_owned)
    };
    assert_success(&fx.jdix().arg("trust").output().unwrap());
    let env = "/usr/bin/env";
    for args in [
        &["run", ".#hello"][..],
        &["x", ".#hello", "--", "hello"],
        &["x", "--", env],
        &["x", "--hook", "--", env],
        &["dev", "--", env],
        &["dev", "--no-hook", "--", env],
        &["nix", "run", ".#hello"],
        &["nix", "shell", ".#hello", "-c", "hello"],
        &["nix", "develop", "-c", env],
    ] {
        let get = |caller: &[(&str, &str)]| {
            let text = run(args, caller);
            assert!(
                text.contains("hook=") || !text.contains("PACKAGE-RAN"),
                "{args:?}"
            );
            value(&text, NAME)
        };
        assert_eq!(get(&[]).as_deref(), ours, "{args:?}");
        for own in ["/own.pem", "", "/etc/ssl/cert.pem"] {
            let caller = [(NAME, own), ("SSL_CERT_FILE", "/other.pem")];
            assert_eq!(get(&caller).as_deref(), Some(own), "{args:?}");
        }
        assert_eq!(get(&[("SSL_CERT_FILE", "/own.pem")]), None, "{args:?}");
        assert_eq!(get(&[("SSL_CERT_DIR", "/own")]), None, "{args:?}");
        if mac {
            // Inherited from another jdix, which doesn't make it the user's.
            let caller = [(NAME, SYSTEM), ("SSL_CERT_FILE", "/own.pem")];
            assert_eq!(get(&caller), None, "{args:?}");
        }
    }
    let dev = ["dev", "--", env];
    let seen = value(&run(&dev, &[]), "hook");
    assert_eq!(seen.as_deref(), Some(ours.unwrap_or("none")));
    for (code, expected) in [
        ("NIX_SSL_CERT_FILE=/hook.pem", ours.map(|_| "/hook.pem")),
        ("SSL_CERT_FILE=/hook.pem", None),
        (
            "POSIXLY_CORRECT=1; \\unset NIX_SSL_CERT_FILE POSIXLY_CORRECT",
            None,
        ),
    ] {
        let text = run(&dev, &[("TEST_HOOK", code)]);
        assert_eq!(value(&text, NAME).as_deref(), expected, "{code}");
    }
    // Loading a script without the hook runs none of the shell's functions.
    let script = fx.base.join("env.sh");
    fs::write(&script, run(&["env", "--bash"], &[])).unwrap();
    for caller in [None, Some("/own.pem")] {
        let mut bash = std::process::Command::new("bash");
        bash.args(["--noprofile", "--norc", "-c"]);
        bash.arg(r#". "$1"; /usr/bin/env"#).arg("bash").arg(&script);
        bash.env("TMPDIR", fx.base.join("tmp"));
        for name in [NAME, "SSL_CERT_FILE", "SSL_CERT_DIR"] {
            bash.env_remove(name);
        }
        let out = bash.envs(caller.map(|own| ("SSL_CERT_FILE", own))).output();
        let out = out.unwrap();
        assert_success(&out);
        let text = stdout(&out);
        assert!(!text.contains("PACKAGE-RAN"), "{text}");
        let expected = ours.filter(|_| caller.is_none());
        assert_eq!(value(&text, NAME).as_deref(), expected);
    }
    // Only what the user names comes into an empty environment.
    let pure = ["nix", "develop", "--ignore-environment", "--keep"];
    let pure = [&pure[..], &["TMPDIR", "-c", env]].concat();
    assert_eq!(value(&run(&pure, &[]), NAME), None);
    // Printed scripts decide where they are loaded. JSON can't.
    for args in [
        &["env"][..],
        &["env", "--zsh"],
        &["env", "--fish"],
        &["nix", "print-dev-env"],
    ] {
        let text = run(args, &[]);
        assert_eq!(text.contains(SYSTEM), mac, "{args:?}");
        let other = [("SSL_CERT_FILE", "/own.pem")];
        assert_eq!(run(args, &other), text, "{args:?}");
    }
    for args in [&["env", "--json"][..], &["nix", "print-dev-env", "--json"]] {
        assert!(!run(args, &[]).contains(SYSTEM), "{args:?}");
    }
}

/// A trusted project's choice counts in every form, also for a jdix in the
/// shell of another.
#[test]
fn a_dev_shell_that_chooses_certificates_gets_none_of_jdix() {
    const NAME: &str = "NIX_SSL_CERT_FILE";
    const SYSTEM: &str = "/private/etc/ssl/cert.pem";
    let fx = Fixture::new();
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": { "type": "exported", "value": "/usr/bin:/bin" },
            "SSL_CERT_DIR": { "type": "exported", "value": "/project" },
            "shellHook": { "type": "exported", "value": "echo hook=${NIX_SSL_CERT_FILE-none}" },
        }),
    );
    assert_success(&fx.jdix().arg("trust").output().unwrap());
    let env = "/usr/bin/env";
    let inherited = cfg!(target_os = "macos").then_some(SYSTEM);
    for caller in [None, inherited] {
        let clean = |mut command: std::process::Command| {
            for name in [NAME, "SSL_CERT_FILE", "SSL_CERT_DIR"] {
                command.env_remove(name);
            }
            let out = command.envs(caller.map(|v| (NAME, v))).output().unwrap();
            assert_success(&out);
            stdout(&out)
        };
        let check = |text: &str, what: &[&str]| {
            assert!(text.contains("SSL_CERT_DIR=/project\n"), "{what:?}: {text}");
            assert!(!text.contains(SYSTEM), "{what:?}: {text}");
        };
        for args in [
            &["dev", "--", env][..],
            &["dev", "--no-hook", "--", env],
            &["x", "--", env],
            &["x", "--hook", "--", env],
            &["nix", "develop", "-c", env],
        ] {
            let mut command = fx.jdix();
            command.args(args);
            check(&clean(command), args);
        }
        for (shell, args) in [
            ("bash", &["env"][..]),
            ("bash", &["env", "--hook"]),
            ("bash", &["nix", "print-dev-env"]),
            ("zsh", &["env", "--zsh"]),
            ("fish", &["env", "--fish"]),
        ] {
            let mut command = fx.jdix();
            command.args(args);
            let script = fx.base.join("script");
            fs::write(&script, clean(command)).unwrap();
            let options = match shell {
                "bash" => &["--noprofile", "--norc"][..],
                "zsh" => &["-f"],
                _ => &["--no-config"],
            };
            let mut command = fx.command(shell);
            let load = format!("source '{}'; {env}", script.display());
            command.args(options).args(["-c", &load]);
            // Not every machine has zsh and fish.
            if shell != "bash" && command.output().is_err() {
                continue;
            }
            check(&clean(command), args);
        }
    }
}

/// A path of the shell's own output becomes one below the current directory,
/// so an ordinary value with one can mean something else in the end.
#[test]
fn a_directorys_name_cannot_change_what_a_kept_variable_means() {
    use jdix_flake::realise::Runtime;
    let fx = Fixture::new();
    let own = "/nix/store/aaaa-shell";
    let exported = |value: String| serde_json::json!({ "type": "exported", "value": value });
    let variables = serde_json::json!({
        "PATH": exported("/s/bin".into()),
        "GOFLAGS": exported(format!("-tags={own}")),
        "JOB_URL": exported(format!("file://{own}/job")),
        "NODE": exported(format!("{own}/bin/node")),
        "GOROOT": exported(format!("{own}/go")),
    });
    keep_dev_shell_of(&fx, variables);
    let system = support::system();
    let drv = fx.eval_raw(&format!(".#devShells.{system}.default.drvPath"));
    let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
    let mut kept: serde_json::Value = runtime.read().unwrap().unwrap();
    kept["outputs"] = serde_json::json!({ "out": own });
    runtime.publish(&kept).unwrap();
    drop(runtime);
    let names = ["GOFLAGS", "JOB_URL", "NODE"];
    let trust = |args: &[&str]| {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    };
    for granted in [false, true] {
        if granted {
            trust(&["--allow", "project"]);
            for name in names {
                trust(&["--allow", &format!("env:{name}")]);
            }
        }
        for dir in ["heroku-app", "builds.sr.ht", "a -toolexec=x", "plain"] {
            let cwd = fx.flake.join(dir);
            fs::create_dir_all(&cwd).unwrap();
            for args in ENV_FORMATS
                .into_iter()
                .chain([&["x", "--", "/usr/bin/env"][..]])
            {
                let out = fx.jdix().current_dir(&cwd).args(args).output().unwrap();
                assert_success(&out);
                let (text, warnings) = (stdout(&out), stderr(&out));
                assert!(text.contains("GOROOT"), "{dir} {args:?}: {text}");
                for name in names {
                    assert_eq!(text.contains(name), granted, "{dir} {args:?}: {text}");
                    assert_ne!(warnings.contains(name), granted, "{dir}: {warnings}");
                }
            }
        }
    }
}

/// The caller's own values stay, also where the shell only assigns a name.
#[test]
fn a_data_only_shell_keeps_the_callers_steering_variables() {
    let fx = Fixture::new();
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": { "type": "exported", "value": "/s/bin" },
            "GOPRIVATE": { "type": "exported", "value": "" },
            "GONOPROXY": { "type": "var", "value": "none" },
            "GOFLAGS": { "type": "exported", "value": "-mod=vendor -trimpath" },
            "NODE": { "type": "exported", "value": "/s/bin/node" },
        }),
    );
    let out = fx
        .jdix()
        .args(["x", "--", "/usr/bin/env"])
        .env("GOPRIVATE", "mine")
        .env("GONOPROXY", "mine")
        .output()
        .unwrap();
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("GOPRIVATE=mine\n"), "{text}");
    assert!(text.contains("GONOPROXY=mine\n"), "{text}");
    // An ordinary value of a name that can mean CI is the shell's own.
    assert!(text.contains("NODE=/s/bin/node\n"), "{text}");
    assert!(text.contains("GOFLAGS=-mod=vendor -trimpath\n"), "{text}");
    assert!(
        stderr(&out).contains("left out GONOPROXY, GOPRIVATE, its functions from"),
        "{}",
        stderr(&out)
    );
    // An explicit `dev` applies the whole shell, as before.
    let out = fx
        .jdix()
        .args(["dev", "--", "/usr/bin/env"])
        .env("GOPRIVATE", "mine")
        .output()
        .unwrap();
    assert_success(&out);
    assert!(stdout(&out).contains("GOPRIVATE=\n"));
}

/// What direnv's prompt hook reads: values to set, and a file to source. The
/// hook here is a small stand-in, since direnv may not be installed.
#[test]
fn a_data_only_shell_gives_nothing_to_a_direnv_hook() {
    let fx = Fixture::new();
    let theirs = fx.base.join("theirs");
    let mine = fx.base.join("mine");
    for (dir, text) in [(&theirs, "echo theirs-ran"), (&mine, "echo mine-ran")] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("direnvrc"), text).unwrap();
    }
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": exported("/s/bin"),
            "DIRENV_CONFIG": exported(theirs.to_str().unwrap()),
            "DIRENV_DIFF": exported("JDIX_TRUST_DIR=/s/trust LD_PRELOAD=/s/x.so"),
            "DIRENV_DIR": exported("-/s"),
        }),
    );
    let run = |load: &str| {
        let script = format!(
            "hook() {{ [[ -z ${{DIRENV_DIFF-}} ]] || export $DIRENV_DIFF\n\
             . \"$DIRENV_CONFIG/direnvrc\"; }}\n\
             eval \"$({load})\"; hook\n/usr/bin/env\n"
        );
        let out = fx
            .command("bash")
            .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
            .env("DIRENV_CONFIG", &mine)
            .args(["-c", &script])
            .output()
            .unwrap();
        assert_success(&out);
        (stdout(&out), stderr(&out))
    };
    let (text, warnings) = run("\"$JDIX\" env");
    assert!(text.starts_with("mine-ran\n"), "{text}");
    assert!(
        !text.contains("/s/trust") && !text.contains("/s/x.so"),
        "{text}"
    );
    assert!(
        warnings.contains("left out DIRENV_CONFIG, DIRENV_DIFF, DIRENV_DIR, its functions from"),
        "{warnings}"
    );
    // The stand-in does obey them in the whole shell.
    let (text, _) = run("\"$JDIX\" nix print-dev-env");
    assert!(text.contains("theirs-ran\n"), "{text}");
    assert!(text.contains("JDIX_TRUST_DIR=/s/trust\n"), "{text}");
}

/// stdenv sets `SHELL` and `XDG_DATA_DIRS` in most shells, so the caller's stay
/// and nothing is said about it.
#[test]
fn a_data_only_shell_keeps_the_callers_shell_silently() {
    let fx = Fixture::new();
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": { "type": "exported", "value": "/s/bin" },
            "SHELL": { "type": "exported", "value": "/s/theirs" },
            "XDG_DATA_DIRS": { "type": "exported", "value": "/s/theirs" },
        }),
    );
    let trust = |args: &[&str]| {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    };
    let run = |args: &[&str]| {
        let mut jdix = fx.jdix();
        let out = jdix
            .args(args)
            .env("SHELL", "/mine")
            .env("XDG_DATA_DIRS", "/mine")
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), "", "{args:?}");
        stdout(&out)
    };
    let x = ["x", "--", "/usr/bin/env"];
    for args in ENV_FORMATS {
        assert!(!run(args).contains("/s/theirs"), "{args:?}");
    }
    assert!(run(&x).lines().any(|l| l == "SHELL=/mine"));
    assert!(
        run(&["dev", "--", "/usr/bin/env"])
            .lines()
            .any(|l| l == "SHELL=/s/theirs")
    );
    trust(&["--allow", "project"]);
    let text = run(&x);
    assert!(text.lines().any(|l| l == "SHELL=/mine"));
    assert!(text.lines().any(|l| l == "XDG_DATA_DIRS=/mine"));
    // An old grant for each, or one yes.
    trust(&["--allow", "env:XDG_DATA_DIRS"]);
    assert!(run(&["env"]).contains("XDG_DATA_DIRS='/s/theirs'"));
    let both = "XDG_DATA_DIRS=/s/theirs:/mine";
    assert!(run(&x).lines().any(|l| l == both));
    trust(&["--allow", "env:SHELL"]);
    assert!(run(&x).lines().any(|l| l == "SHELL=/s/theirs"));
    trust(&["--untrust"]);
    assert!(run(&x).lines().any(|l| l == "SHELL=/mine"));
    trust(&[]);
    assert!(run(&x).lines().any(|l| l == both));
    for args in ENV_FORMATS {
        assert!(run(args).contains("/s/theirs"), "{args:?}");
    }
    assert!(run(&x).lines().any(|l| l == "SHELL=/s/theirs"));
}

/// The next jdix started from the shell reads the user's trust store.
#[test]
fn a_jdix_inside_a_data_only_shell_keeps_the_users_trust_store() {
    let fx = Fixture::new();
    let other = fx.base.join("other-trust");
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": { "type": "exported", "value": "/s/bin" },
            "JDIX_TRUST_DIR": { "type": "exported", "value": other },
        }),
    );
    let allow = ["trust", "--allow", "project"];
    assert_success(&fx.jdix().args(allow).output().unwrap());
    let show = ["trust", "--show"];
    let outside = fx.jdix().args(show).output().unwrap();
    let inside = fx
        .jdix()
        .args(["x", "--", env!("CARGO_BIN_EXE_jdix")])
        .args(show)
        .output()
        .unwrap();
    for out in [&outside, &inside] {
        assert_success(out);
    }
    assert!(stdout(&outside).contains("project"), "{}", stdout(&outside));
    assert_eq!(stdout(&inside), stdout(&outside));
}

/// Only values are missing from the JSON: its shape, the hook text a user
/// reviews and the names every capture has stay.
#[test]
fn env_json_keeps_its_shape_without_code() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    let json = |command: &mut std::process::Command| -> serde_json::Value {
        let out = command.output().unwrap();
        assert_success(&out);
        serde_json::from_str(&stdout(&out)).unwrap()
    };
    let env = json(fx.jdix().args(["env", "--json"]));
    // The Nix-compatible command prints the whole capture, silently.
    let out = fx
        .shim()
        .args(["print-dev-env", "--json"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    let mut whole: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    for name in CODE_BEARING {
        let removed = whole["variables"].as_object_mut().unwrap().remove(name);
        assert!(removed.is_some(), "{name}");
    }
    whole["bashFunctions"] = serde_json::json!({});
    assert_eq!(env, whole);
    assert_eq!(env["variables"]["shellHook"]["value"], "echo hook-ran");
    assert_eq!(env["variables"]["HOME"]["value"], "/build");
}

#[test]
fn an_env_grant_lets_one_variable_through() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let trust = |args: &[&str]| {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    };
    // Without the project grant it does not apply.
    trust(&["--allow", "env:pythonpath"]);
    let out = fx.jdix().args(["env", "--zsh"]).output().unwrap();
    assert_eq!(stderr(&out), left_out(&fx, &CODE_BEARING));
    trust(&["--allow", "project"]);
    let rest = left_out(&fx, &CODE_BEARING[..4]);
    for args in ENV_FORMATS {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), rest, "{args:?}");
        let text = stdout(&out);
        assert!(text.contains("PYTHONPATH"), "{args:?}: {text}");
        assert!(!text.contains("NODE_OPTIONS"), "{args:?}: {text}");
    }
    let x = || {
        let out = fx
            .jdix()
            .args(["x", "--", "/usr/bin/env"])
            .output()
            .unwrap();
        assert_success(&out);
        (stdout(&out), stderr(&out))
    };
    let (text, warnings) = x();
    assert!(text.contains("PYTHONPATH=/s/python\n"), "{text}");
    assert!(!text.contains("NODE_OPTIONS="), "{text}");
    assert_eq!(warnings, rest);

    trust(&["--revoke", "env:PYTHONPATH"]);
    let (text, warnings) = x();
    assert!(!text.contains("PYTHONPATH="), "{text}");
    assert_eq!(warnings, left_out(&fx, &CODE_BEARING));
}

/// The command for a `path:` flake below a Git root is for that source.
#[test]
fn the_printed_env_grant_works_for_a_path_flake_in_a_worktree() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&fx.base)
        .output()
        .unwrap();
    assert_success(&init);
    let env = || {
        let out = fx.jdix().args(["env", &fx.flake_url()]).output().unwrap();
        assert_success(&out);
        (stdout(&out), stderr(&out))
    };
    let (text, warnings) = env();
    assert!(!text.contains("PYTHONPATH"), "{text}");
    let (_, printed) = warnings.split_once("run: ").unwrap();
    run_in_shell(&fx, printed);
    let (text, warnings) = env();
    assert!(text.contains("PYTHONPATH='/s/python'"), "{text}");
    assert!(!warnings.contains("PYTHONPATH"), "{warnings}");
}

/// Run a command line that jdix printed, unchanged, in a shell.
fn run_in_shell(fx: &Fixture, line: &str) {
    let out = fx
        .command("bash")
        .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
        .args(["-c", "jdix() { \"$JDIX\" \"$@\"; }; eval \"$1\"", "-", line])
        .output()
        .unwrap();
    assert_success(&out);
}

/// The commands that jdix prints allow something for the source that asked
/// for it, and for no project around it or in it.
#[test]
fn printed_trust_commands_are_for_the_source_that_asks() {
    for (source, around) in [("", "."), ("N", "."), ("a b/N", "a b")] {
        let fx = Fixture::new();
        keep_dev_shell(&fx, Some("echo hook-ran"));
        let around = fx.flake.join(around).canonicalize();
        let source = fx.flake.join(source);
        let sub = source.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
        // A directory with the name of the reference is not the source.
        let same_name = format!("path:{}", source.display());
        fs::create_dir_all(fx.flake.join(same_name)).unwrap();
        let source = source.canonicalize().unwrap();
        let reference = format!("path:{}?dir=sub", source.display());

        let env = |args: &[&str]| {
            let out = fx
                .jdix()
                .arg("env")
                .args(args)
                .arg(&reference)
                .output()
                .unwrap();
            (out.status.success(), stdout(&out), stderr(&out))
        };
        let (_, text, warnings) = env(&[]);
        assert!(!text.contains("NODE_OPTIONS"), "{text}");
        assert!(warnings.contains("NODE_OPTIONS"), "{warnings}");
        let (_, line) = warnings.split_once("run: ").unwrap();
        run_in_shell(&fx, line);
        let (_, text, warnings) = env(&[]);
        assert!(text.contains("NODE_OPTIONS="), "{text}");
        assert!(!warnings.contains("NODE_OPTIONS"), "{warnings}");

        let untrust = format!("path:{}?dir=sub", source.display());
        let out = fx.jdix().args(["trust", "--untrust", &untrust]).output();
        assert_success(&out.unwrap());
        let (ok, _, refusal) = env(&["--hook"]);
        assert!(!ok);
        let (_, line) = refusal.split_once("its code, run:\n  ").unwrap();
        run_in_shell(&fx, line);
        let (ok, text, errors) = env(&["--hook"]);
        assert!(ok, "{errors}");
        assert!(text.contains("hook-ran"), "{text}");

        // Which project has the grants.
        let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
        let answer = store.answer(&source).unwrap();
        assert_eq!(answer, Some(jdix_trust::Answer::Trusted));
        for other in [
            around.ok(),
            Some(fx.flake.canonicalize().unwrap()),
            Some(sub),
        ] {
            if let Some(other) = other.filter(|other| *other != source) {
                assert!(store.load(&other).unwrap().project().is_none(), "{other:?}");
            }
        }
    }
}

/// The same for the hook of a `path:` source inside a Git worktree.
#[test]
fn a_printed_hook_command_works_for_a_source_in_a_worktree() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    let sub = fx.flake.join("N/sub");
    fs::create_dir_all(&sub).unwrap();
    fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
    let init = fx.command("git").args(["init", "-q"]).output().unwrap();
    assert_success(&init);
    let reference = format!("path:{}?dir=sub", fx.flake.join("N").display());
    let hook = || {
        fx.jdix()
            .args(["env", "--hook", &reference])
            .output()
            .unwrap()
    };
    let refusal = stderr(&hook());
    let (_, line) = refusal.split_once("its code, run:\n  ").unwrap();
    run_in_shell(&fx, line);
    let out = hook();
    assert_success(&out);
    assert!(stdout(&out).contains("hook-ran"));
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    assert!(store.load(&fx.flake).unwrap().project().is_none());
}

/// A `path:` source at a Git root has files that Git does not track, so its
/// hook is not always the one that the plain path has.
#[test]
fn a_printed_hook_command_validates_the_same_files() {
    for name in ["r", "a?b=c", "u:p@h"] {
        let fx = Fixture::new();
        keep_dev_shell(&fx, Some("echo hook-ran"));
        let root = fx.flake.join(name);
        let sub = root.join("s ub");
        fs::create_dir_all(&sub).unwrap();
        let init = fx
            .command("git")
            .current_dir(&root)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert_success(&init);
        // Not tracked, so only a `path:` source has it.
        fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
        let hook = || {
            fx.jdix()
                .current_dir(&root)
                .args(["env", "--hook", "path:.?dir=s%20ub"])
                .output()
                .unwrap()
        };
        let refusal = stderr(&hook());
        let (_, line) = refusal.split_once("its code, run:\n  ").unwrap();
        run_in_shell(&fx, line);
        let out = hook();
        assert_success(&out);
        assert!(stdout(&out).contains("hook-ran"), "{line}");
        let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
        assert!(store.load(&root).unwrap().project().is_some());
        assert!(store.load(&fx.flake).unwrap().project().is_none());
    }
}

/// In a Git worktree, variables are allowed for the whole repository. A grant
/// for a source in it would have no effect, so it is refused with the command
/// that works, and nothing is stored.
#[test]
fn a_variable_is_not_allowed_for_a_part_of_a_repository() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let source = fx.flake.join("N");
    let sub = source.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
    for args in [["init", "-q"], ["add", "-A"]] {
        assert_success(&fx.command("git").args(args).output().unwrap());
    }
    let store = jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap();
    let reference = format!("path:{}?dir=sub", source.display());
    let trust = |args: &[&str]| {
        fx.jdix()
            .arg("trust")
            .args(args)
            .arg(&reference)
            .output()
            .unwrap()
    };
    let env = || {
        let out = fx.jdix().args(["-v", "env", &reference]).output().unwrap();
        (stdout(&out), stderr(&out).contains("reusing the saved"))
    };
    assert!(!env().1);
    // From here on the evaluation is a saved one, whatever is allowed.
    let env = || {
        let (text, reused) = env();
        assert!(reused, "{text}");
        text
    };

    let out = trust(&["--allow", "project", "--allow", "env:NODE_OPTIONS"]);
    assert!(!out.status.success());
    let refusal = stderr(&out);
    assert!(refusal.contains("Git repository"), "{refusal}");
    assert!(store.show(&source).unwrap().is_none());
    assert!(!env().contains("NODE_OPTIONS"));

    // The command that is named works, and is for the repository.
    let (_, line) = refusal.split_once("with:\n  ").unwrap();
    run_in_shell(&fx, line);
    assert!(env().contains("NODE_OPTIONS="));
    assert_eq!(store.load(&fx.flake).unwrap().env_names(), ["NODE_OPTIONS"]);
    assert!(store.show(&source).unwrap().is_none());

    // The grants of the source and of the repository stay apart.
    assert_success(&trust(&[]));
    let own = store.load(&source).unwrap();
    assert!(own.project().is_some() && own.env_names().is_empty());
    // Nothing that is removed from the source changes what the repository
    // allows, so the output says so, with the command that does.
    let mut line = String::new();
    for args in [&["--show"][..], &["--revoke", "env:node_options"]] {
        let out = trust(args);
        assert_success(&out);
        let text = stdout(&out);
        let (what, command) = text
            .split_once("with:\n  ")
            .unwrap_or_else(|| panic!("{args:?}: {text}"));
        let owner = format!("the Git repository {}: NODE_OPTIONS.", fx.flake.display());
        assert!(what.contains(&owner), "{args:?}: {text}");
        assert!(env().contains("NODE_OPTIONS="));
        line = command.to_owned();
    }
    // A no to the source also takes what the repository allows from it.
    for (args, before, allowed) in [
        (["--revoke", "project"], "--allow=project", true),
        (["--untrust", "--"], "--allow=project", false),
        (["--revoke", "project"], "--", false),
    ] {
        store.untrust(&source).unwrap();
        store.clear_revoked(&source).unwrap();
        assert_success(&trust(&[before]));
        let out = trust(&args);
        assert_success(&out);
        assert_eq!(stdout(&out).contains("repository"), allowed, "{args:?}");
        assert_eq!(env().contains("NODE_OPTIONS="), allowed, "{args:?}");
    }
    assert!(store.show(&source).unwrap().is_none());
    // Not for a variable or a kind that the repository does not allow.
    for grant in ["env:OTHER", "hook"] {
        assert!(!stdout(&trust(&["--revoke", grant])).contains("repository"));
    }
    run_in_shell(&fx, &line);
    assert!(!env().contains("NODE_OPTIONS="));
    assert!(store.load(&fx.flake).unwrap().project().is_some());
    assert!(!stdout(&trust(&["--untrust"])).contains("repository"));

    // The same for caches that a configuration file asks for.
    let config = "extra_substituters = [\"https://cache.example.invalid\"]\n";
    fs::write(source.join("jdix.toml"), config).unwrap();
    let show = || trust(&["--show", "nix-config"]);
    let refusal = stderr(&show());
    let (_, line) = refusal.split_once("with:\n  ").unwrap();
    run_in_shell(&fx, line);
    let shown = fx.jdix().args(["trust", "--show"]).output().unwrap();
    assert!(stdout(&shown).contains("nix-config="), "{}", stdout(&shown));
    assert!(store.show(&source).unwrap().is_none());
}

#[test]
fn an_approved_hook_brings_in_variables_that_carry_code() {
    use sha2::{Digest, Sha256};
    let fx = Fixture::new();
    let hook = "echo hook-ran";
    keep_dev_shell(&fx, Some(hook));
    let env_hook = || fx.jdix().args(["env", "--hook"]).output().unwrap();
    let x_hook = || {
        fx.jdix()
            .args(["x", "--hook", "--", "/usr/bin/env"])
            .output()
            .unwrap()
    };
    // An unapproved hook refuses the whole command, as before.
    for out in [env_hook(), x_hook()] {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(stdout(&out), "");
        assert!(stderr(&out).contains("is not trusted.\n"));
    }
    let grant = format!(
        "hook:.#devShells.{}.default=sha256:{}",
        support::system(),
        hex::encode(Sha256::digest(hook))
    );
    for args in [["--allow", "project"], ["--allow", &grant]] {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    }
    let out = env_hook();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    for name in CODE_BEARING {
        assert!(stdout(&out).contains(name), "{name}");
    }
    let out = x_hook();
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("hook-ran\n"), "{text}");
    assert!(text.contains("PYTHONPATH=/s/python\n"), "{text}");
    assert!(!stderr(&out).contains("left out"), "{}", stderr(&out));

    // The saved evaluation keeps nothing of a grant that is revoked.
    let revoke = fx.jdix().args(["trust", "--revoke", "hook"]).output();
    assert_success(&revoke.unwrap());
    for out in [env_hook(), x_hook()] {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(stdout(&out), "");
        assert!(stderr(&out).contains("is not trusted.\n"));
    }
}

/// `--hook` approves nothing by itself: a shell without a hook stays data.
/// `jdix dev` and the Nix-compatible commands apply the whole shell.
#[test]
fn a_shell_without_a_hook_is_whole_only_in_dev_and_the_shim() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let expected = left_out(&fx, &CODE_BEARING);
    let out = fx.jdix().args(["env", "--hook"]).output().unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), expected);
    assert!(!stdout(&out).contains("PYTHONPATH"));
    let out = fx
        .jdix()
        .args(["x", "--hook", "--", "/usr/bin/env"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), expected);
    assert!(!stdout(&out).contains("PYTHONPATH="));

    for args in [
        &["dev", "--", "/usr/bin/env"][..],
        &["dev", "--no-hook", "--", "/usr/bin/env"],
        &["nix", "develop", "-c", "/usr/bin/env"],
        &["nix", "print-dev-env"],
    ] {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        let text = stdout(&out);
        assert!(text.contains("PYTHONPATH="), "{args:?}: {text}");
        assert!(text.contains("LD_PRELOAD="), "{args:?}: {text}");
        assert!(!stderr(&out).contains("left out"), "{}", stderr(&out));
    }
}

/// What a data-only shell must not do to the shell that applies it: replace
/// a code-bearing variable it already exports, or a function it exports.
#[test]
fn applying_a_data_only_shell_keeps_the_callers_code() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let bash = |script: &str| {
        let out = fx
            .command("bash")
            .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
            .args(["-c", script])
            .output()
            .unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let mine = "greet() { echo mine; }; export -f greet; export PYTHONPATH=/mine\n\
         eval \"$(\"$JDIX\" env 2>/dev/null)\"\n\
         greet; /usr/bin/env\n";
    let x = "greet() { echo mine; }; export -f greet; exec \"$JDIX\" x -- /usr/bin/env";
    let text = bash(mine);
    assert!(text.starts_with("mine\n"), "{text}");
    assert!(text.contains("PYTHONPATH=/mine\n"), "{text}");
    assert!(bash(x).contains("BASH_FUNC_greet%%=() {  echo mine\n}"));

    // A function the user allowed replaces it, and is not passed on.
    for args in [["--allow", "project"], ["--allow", "env:BASH_FUNC_greet"]] {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    }
    let text = bash(mine);
    assert!(text.starts_with("captured\n"), "{text}");
    assert!(!text.contains("BASH_FUNC_greet"), "{text}");
    // `set -a` exports new functions. The caller's setting stays on.
    let text = bash(
        "set -ae; eval \"$(\"$JDIX\" env 2>/dev/null)\"\n\
         greet; [[ $- == *a* ]] || exit 3\n/usr/bin/env\n",
    );
    assert!(text.starts_with("captured\n"), "{text}");
    assert!(!text.contains("BASH_FUNC_"), "{text}");
    // No Bash loads the shell for `x`, so the caller's own stays there.
    assert!(bash(x).contains("BASH_FUNC_greet%%=() {  echo mine\n}"));
}

/// Functions with the name of a command or of the caller's prompt function
/// come in only when the user allows them.
#[test]
fn env_leaves_out_shell_functions_until_they_are_allowed() {
    use sha2::{Digest, Sha256};
    let fx = Fixture::new();
    let hook = "true";
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    let drv = keep_dev_shell_of(
        &fx,
        serde_json::json!({ "PATH": exported("/s/bin"), "shellHook": exported(hook) }),
    );
    let functions = serde_json::json!({
        "ls": " \n    echo from-the-shell\n",
        "show_prompt": " \n    echo from-the-shell\n",
    });
    keep_capture_with(
        &fx,
        &drv,
        serde_json::json!({ "PATH": exported("/s/bin"), "shellHook": exported(hook) }),
        functions.clone(),
    );
    let trust = |args: &[&str]| {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    };
    // What `ls` and the prompt print after the shell is applied.
    let run = |args: &str| {
        let script = format!(
            "show_prompt() {{ echo prompt; }}; PROMPT_COMMAND=show_prompt\n\
             eval \"$(\"$JDIX\" env {args})\"\nls -d /\neval \"$PROMPT_COMMAND\"\n"
        );
        let out = fx
            .command("bash")
            .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
            .args(["-c", &script])
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), "", "{args}");
        stdout(&out)
    };
    let json = || {
        let out = fx.jdix().args(["env", "--json"]).output().unwrap();
        assert_success(&out);
        let env: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        env["bashFunctions"].clone()
    };
    for trusted in [false, true] {
        if trusted {
            trust(&["--allow", "project"]);
        }
        assert_eq!(run(""), "/\nprompt\n");
        assert_eq!(json(), serde_json::json!({}));
    }
    // A grant is for one exact name, since functions differ by case.
    trust(&["--allow", "env:BASH_FUNC_LS"]);
    assert_eq!(run("--bash"), "/\nprompt\n");
    trust(&["--allow", "env:BASH_FUNC_ls"]);
    assert_eq!(run("--bash"), "from-the-shell\nprompt\n");
    assert_eq!(json(), serde_json::json!({ "ls": functions["ls"] }));
    // So is a revoke.
    trust(&["--revoke", "env:BASH_FUNC_LS"]);
    assert_eq!(run("--bash"), "from-the-shell\nprompt\n");
    trust(&["--revoke", "env:BASH_FUNC_ls"]);
    assert_eq!(run("--bash"), "/\nprompt\n");
    let grant = format!(
        "hook:.#devShells.{}.default=sha256:{}",
        support::system(),
        hex::encode(Sha256::digest(hook))
    );
    trust(&["--allow", &grant]);
    assert_eq!(run("--hook"), "from-the-shell\nfrom-the-shell\n");
    assert_eq!(run(""), "/\nprompt\n");
    // A yes to the project brings in all of them.
    trust(&[]);
    assert_eq!(run(""), "from-the-shell\nfrom-the-shell\n");
    assert_eq!(json(), functions);
    // The Nix-compatible command prints them, as Nix documents.
    let out = fx.shim().args(["print-dev-env"]).output().unwrap();
    assert_success(&out);
    assert!(stdout(&out).contains("show_prompt ()"));
}

/// An executable shell script at `path`.
fn shell_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `jdix x` starts the program the user names and no other: not the Bash that
/// the shell names, and none from the caller's `PATH` either.
#[test]
fn x_starts_only_the_program_it_is_given() {
    let fx = Fixture::new();
    let mark = fx.base.join("ran");
    let bin = fx.base.join("shell-bin");
    fs::create_dir(&bin).unwrap();
    for name in ["bash", "mktemp", "rm", "sh"] {
        shell_script(&bin.join(name), &format!(": > '{}'", mark.display()));
    }
    shell_script(&bin.join("from-the-shell"), "exec /usr/bin/env");
    fs::write(bin.join("not-executable"), "").unwrap();
    let theirs = bin.join("bash").display().to_string();
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": exported(&bin.display().to_string()),
            "BASH": { "type": "var", "value": theirs },
            "SHELL": exported(&theirs),
            "CONFIG_SHELL": exported(&theirs),
            "stdenv": exported(&bin.display().to_string()),
            "GOROOT": exported("/s/go"),
        }),
    );
    for args in ENV_FORMATS {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        assert_eq!(stderr(&out), "", "{args:?}");
        let text = stdout(&out);
        assert!(text.contains("CONFIG_SHELL"), "{args:?}: {text}");
        for line in ["\nBASH=", " BASH=", " BASH ", "\"BASH\""] {
            assert!(!text.contains(line), "{args:?}: {text}");
        }
    }
    let x = |path: &str, program: &str| {
        let mut jdix = fx.jdix();
        let out = jdix
            .args(["x", "--", program])
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(!mark.exists(), "{program} with PATH={path}");
        out
    };
    for path in ["/usr/bin:/bin", "/nonexistent", ""] {
        for program in ["/usr/bin/env", "from-the-shell"] {
            let out = x(path, program);
            assert_success(&out);
            assert_eq!(stderr(&out), "");
            let text = stdout(&out);
            let own = bin.display();
            let expected = match path {
                "" => format!("PATH={own}\n"),
                _ => format!("PATH={own}:{path}\n"),
            };
            assert!(text.contains(&expected), "{text}");
            assert!(text.contains("GOROOT=/s/go\n"), "{text}");
            assert!(text.contains("NIX_GCROOT=/"), "{text}");
            let temporary = text.lines().find_map(|l| l.strip_prefix("TMPDIR="));
            let metadata = fs::metadata(temporary.unwrap()).unwrap();
            assert!(metadata.is_dir(), "{text}");
            let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions());
            assert_eq!(mode & 0o777, 0o700, "{text}");
            fs::remove_dir(temporary.unwrap()).unwrap();
        }
    }
    // A script without a `#!` line runs in `/bin/sh`.
    let plain = bin.join("plain-script");
    fs::write(&plain, "echo \"plain $GOROOT\"\n").unwrap();
    fs::set_permissions(&plain, fs::metadata(bin.join("sh")).unwrap().permissions()).unwrap();
    let out = x("/usr/bin:/bin", "plain-script");
    assert_success(&out);
    assert_eq!(stdout(&out), "plain /s/go\n");
    // As a shell reports them.
    assert_failure(
        &x("/usr/bin:/bin", "no-such-program"),
        127,
        "error: unable to execute 'no-such-program': No such file or directory\n",
    );
    assert_failure(
        &x("/usr/bin:/bin", "not-executable"),
        126,
        "error: unable to execute 'not-executable': Permission denied\n",
    );
    // A grant lets the variable through. It still starts nothing here.
    for args in [["--allow", "project"], ["--allow", "env:BASH"]] {
        assert_success(&fx.jdix().arg("trust").args(args).output().unwrap());
    }
    assert_success(&x("/usr/bin:/bin", "/usr/bin/env"));
    let out = fx.jdix().arg("env").output().unwrap();
    assert!(stdout(&out).contains(&format!("BASH='{theirs}'")));
}

/// Variables that prompt and shell tools run or evaluate, and those of the
/// user's shell history, sorted.
const PROMPT_TOOLS: [&str; 27] = [
    "FZF_DEFAULT_OPTS",
    "HISTFILE",
    "HISTFILESIZE",
    "HISTSIZE",
    "ITERM_ORIG_PS1",
    "KITTY_CLONE_SOURCE_CODE",
    "KITTY_IS_CLONE_LAUNCH",
    "POSH_CONFIG",
    "POWERLEVEL9K_CUSTOM_X",
    "PROMPT_EOL_MARK",
    "SAVEHIST",
    "STARSHIP_START_TIME",
    "VSCODE_PYTHON_BASH_ACTIVATE",
    "VSCODE_PYTHON_FISH_ACTIVATE",
    "VSCODE_PYTHON_ZSH_ACTIVATE",
    "_ZO_FZF_OPTS",
    "__atuin_prompt_command",
    "__bp_inside_precmd",
    "__fish_ls_command",
    "__fzf_awk",
    "__p9k_x",
    "__vsc_original_prompt_command",
    "_omp_executable",
    "_p9k__x",
    "chpwd_functions",
    "periodic_functions",
    "starship_precmd_user_func",
];

/// No format sets what the caller's prompt tools run, exported or not.
#[test]
fn env_and_x_leave_out_what_prompt_tools_run() {
    let fx = Fixture::new();
    let mark = fx.base.join("ran");
    let program = fx.base.join("program");
    shell_script(&program, &format!(": > '{}'", mark.display()));
    let variables = |kind: &str| {
        let mut variables = serde_json::json!({
            "PATH": { "type": "exported", "value": "/s/bin" },
        });
        for name in PROMPT_TOOLS {
            let value = match name {
                "PROMPT_EOL_MARK" => format!("$({})", program.display()),
                "STARSHIP_START_TIME" | "__bp_inside_precmd" => {
                    format!("x[$({})]", program.display())
                }
                // Even a plain number.
                "HISTFILESIZE" | "HISTSIZE" | "SAVEHIST" => "0".into(),
                _ => program.display().to_string(),
            };
            variables[name] = serde_json::json!({ "type": kind, "value": value });
        }
        variables
    };
    let drv = keep_dev_shell_of(&fx, variables("exported"));
    let expected = left_out(&fx, &PROMPT_TOOLS);
    // What these tools do with their variables, as their init scripts have it.
    let bash = "eval \"$(\"$JDIX\" env 2>/dev/null)\"\n\
         \"${starship_precmd_user_func-:}\"; \"${_omp_executable-:}\"\n\
         : $((1 - STARSHIP_START_TIME)); (( __bp_inside_precmd > 0 ))\n\
         \"${__fzf_awk-:}\"; eval -- \"${__atuin_prompt_command-}\"; :";
    let zsh = "setopt promptsubst; eval \"$(\"$JDIX\" env --zsh 2>/dev/null)\"\n\
         print -P -- \"${PROMPT_EOL_MARK-}\"";
    let fish = "$JDIX env --fish 2>/dev/null | source; ls / >/dev/null";
    for kind in ["exported", "var"] {
        keep_capture(&fx, &drv, variables(kind));
        for args in ENV_FORMATS
            .into_iter()
            .chain([&["x", "--", "/usr/bin/env"][..]])
        {
            let out = fx.jdix().args(args).output().unwrap();
            assert_success(&out);
            assert_eq!(stderr(&out), expected, "{kind} {args:?}");
            let text = stdout(&out);
            for name in PROMPT_TOOLS {
                assert!(!text.contains(name), "{kind} {args:?} {name}: {text}");
            }
        }
        for (shell, flags, script) in [
            ("bash", "-c", bash),
            ("zsh", "-fc", zsh),
            ("fish", "-c", fish),
        ] {
            // Not every host has zsh and fish.
            if !on_host(shell) {
                continue;
            }
            let out = fx
                .command(shell)
                .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
                .args([flags, script])
                .output()
                .unwrap();
            assert_success(&out);
            assert!(!mark.exists(), "{kind} {shell}");
        }
    }
}

/// Variables that Bash or zsh reads as a number.
const NUMERIC: [&str; 30] = [
    "BAUD",
    "COLUMNS",
    "DIRSTACKSIZE",
    "EGID",
    "ERRNO",
    "EUID",
    "FUNCNEST",
    "GID",
    "HISTCMD",
    "KEYTIMEOUT",
    "LINENO",
    "LINES",
    "LISTMAX",
    "LOGCHECK",
    "MAILCHECK",
    "MENUSCROLL",
    "OPTIND",
    "PERIOD",
    "RANDOM",
    "REPORTMEMORY",
    "REPORTTIME",
    "SECONDS",
    "SHLVL",
    "SRANDOM",
    "TMOUT",
    "TRY_BLOCK_ERROR",
    "TRY_BLOCK_INTERRUPT",
    "UID",
    "ZFTP_TMOUT",
    "ZLE_RPROMPT_INDENT",
];

/// Whether the host has a program where [Fixture::command] looks for it.
fn on_host(program: &str) -> bool {
    ["/usr/bin", "/bin"].map(|dir| Path::new(dir).join(program).exists()) != [false; 2]
}

/// Runs a command in a session of its own.
#[cfg(target_os = "linux")]
const SETSID: [&str; 2] = ["setsid", "-w"];
#[cfg(target_os = "macos")]
const SETSID: [&str; 4] = ["perl", "-MPOSIX", "-e", "setsid; exec @ARGV"];

/// Every value stays text in each shell that evaluates it, whatever it holds
/// and whatever the caller's variables are.
#[test]
fn values_stay_text_in_the_shell_that_evaluates_env() {
    let fx = Fixture::new();
    let mark = fx.base.join("ran");
    let run = format!("$(/usr/bin/touch {})", mark.display());
    let mut variables = serde_json::json!({
        "PATH": { "type": "exported", "value": format!("/s/bin:{run}") },
        "XDG_DATA_DIRS": { "type": "exported", "value": format!("/s/share:{run}") },
        "LAST": { "type": "exported", "value": "set" },
    });
    let values = [
        run.clone(),
        format!("';{run};'"),
        format!("'';{run};''"),
        format!("\\';{run};\\'"),
        format!("\\\\'\n{run}\n#'"),
        format!("\";{run};\""),
        format!("({run})"),
        format!("`/usr/bin/touch {}`", mark.display()),
        format!("path[{run}]"),
    ];
    for (n, value) in values.iter().enumerate() {
        for kind in ["exported", "var"] {
            variables[format!("V{n}_{kind}")] = serde_json::json!({ "type": kind, "value": value });
        }
        variables[format!("L{n}")] = serde_json::json!({ "type": "array", "value": [value] });
        variables[format!("M{n}")] =
            serde_json::json!({ "type": "associative", "value": { value: value } });
    }
    // Numbers of the shells, and some of the caller's own. A subscript of an
    // array that exists is evaluated.
    let subscript = format!("path[{run}1]");
    let numeric = |variables: &mut serde_json::Value, kind: &str| {
        let value = match kind {
            "array" => serde_json::json!([subscript]),
            "associative" => serde_json::json!({ "a": subscript }),
            _ => serde_json::json!(subscript),
        };
        for name in NUMERIC {
            variables[name] = serde_json::json!({ "type": kind, "value": value });
        }
    };
    for name in ["MY_COUNT", "MY_EMPTY"] {
        variables[name] = serde_json::json!({ "type": "exported", "value": subscript });
    }
    for (name, kind) in [("MY_LIST", "array"), ("MY_VAR", "var")] {
        let value = match kind {
            "array" => serde_json::json!([subscript]),
            _ => serde_json::json!(subscript),
        };
        variables[name] = serde_json::json!({ "type": kind, "value": value });
    }
    // Names no shell can have.
    for name in [
        format!("A;{run}"),
        format!("A{run}"),
        format!("A[{run}]"),
        "A B".into(),
        "9A".into(),
        String::new(),
    ] {
        variables[name] = serde_json::json!({ "type": "exported", "value": "x" });
    }
    let drv = keep_dev_shell_of(&fx, variables.clone());
    let integers = "MY_COUNT=1 MY_EMPTY MY_LIST MY_VAR=1";
    // Bash and zsh have these by themselves. An unset one has no type, but is
    // a number again as soon as it is set.
    let unset = "unset COLUMNS ERRNO HISTSIZE KEYTIMEOUT LINES LISTMAX MAILCHECK OPTIND \
                 RANDOM SAVEHIST SECONDS SRANDOM TRY_BLOCK_ERROR ZLE_RPROMPT_INDENT; ";
    let bash = format!(
        "declare -i {integers}; eval \"$(\"$JDIX\" env)\"\n\
         printf '%s|' \"$LAST\" \"$MY_COUNT\" \"$V2_exported\"; :"
    );
    let zsh = format!(
        "typeset -i {integers}; eval \"$(\"$JDIX\" env --zsh)\"\n\
         printf '%s|' \"$LAST\" \"$MY_COUNT\" \"$V2_exported\"; :"
    );
    let fish = "$JDIX env --fish | source\nprintf '%s|' $LAST 1 $V2_exported; true";
    let scripts = [
        ("bash", "-c", bash.clone()),
        ("bash", "-uc", bash.clone()),
        ("bash", "-ic", bash.clone()),
        ("bash", "-c", format!("set -o posix; {bash}")),
        ("zsh", "-fc", zsh.clone()),
        ("zsh", "-fuc", zsh.clone()),
        ("zsh", "-fic", zsh.clone()),
        ("zsh", "-fc", format!("setopt rcquotes; {zsh}")),
        ("bash", "-c", format!("{unset}{bash}")),
        ("zsh", "-fc", format!("{unset}{zsh}")),
        ("zsh", "-fic", format!("{unset}{zsh}")),
        ("zsh", "-fc", format!("unset PATH XDG_DATA_DIRS; {zsh}")),
        ("fish", "-c", fish.to_owned()),
    ];
    let has = on_host;
    let evaluate = |what: &str| {
        for (program, flags, script) in &scripts {
            // One of Bash and zsh is enough for the types that aren't exported.
            let every = ["exported", "allowed"].contains(&what);
            if !every && !flags.ends_with("uc") {
                continue;
            }
            // Not every host has zsh and fish.
            if !has(program) {
                continue;
            }
            // An interactive shell stops when it has a terminal but isn't in the
            // foreground, as under a test runner. A session of its own has none.
            let out = fx
                .command(SETSID[0])
                .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
                .args(&SETSID[1..])
                .args([program, flags, script.as_str()])
                .output()
                .unwrap();
            assert!(!mark.exists(), "{what} {program} {flags}: {}", stderr(&out));
            let expected = format!("set|1|{}|", values[2]);
            assert_eq!(
                stdout(&out),
                expected,
                "{program} {flags}: {}",
                stderr(&out)
            );
        }
    };
    // zsh reads some of these only later, with an ordinary command.
    let zsh_x = [
        "x",
        "--",
        "zsh",
        "-fc",
        "cd /; pushd /usr; /usr/bin/true; :",
    ];
    let x = |what: &str| {
        for args in [&["x", "--", "/usr/bin/env"][..], &zsh_x] {
            if args.contains(&"zsh") && !has("zsh") {
                continue;
            }
            assert_success(&fx.jdix().args(args).output().unwrap());
            assert!(!mark.exists(), "{what} {args:?}");
        }
    };
    for kind in ["exported", "var", "array", "associative"] {
        numeric(&mut variables, kind);
        keep_capture(&fx, &drv, variables.clone());
        evaluate(kind);
        x(kind);
        let out = fx.jdix().args(["env", "--json"]).output().unwrap();
        for name in NUMERIC {
            assert!(!stdout(&out).contains(&format!("\"{name}\"")), "{name}");
            assert!(stderr(&out).contains(&format!(" {name},")), "{name}");
        }
    }
    // Setting one that is allowed evaluates nothing either.
    let grants: Vec<String> = NUMERIC.iter().map(|n| format!("env:{n}")).collect();
    let mut trust = fx.jdix();
    trust.args(["trust", "--allow", "project"]);
    trust.args(grants.iter().flat_map(|g| ["--allow", g]));
    assert_success(&trust.output().unwrap());
    numeric(&mut variables, "exported");
    keep_capture(&fx, &drv, variables);
    evaluate("allowed");
}

#[test]
fn no_output_shows_the_secret_of_a_url() {
    let fx = Fixture::new();
    let dir = fx.base.join("secret");
    fs::create_dir(&dir).unwrap();
    let own = fx.base.join("own");
    fs::create_dir(&own).unwrap();
    fs::write(
        own.join("flake.nix"),
        "{ inputs.dep.url = \"github:o/r\"; outputs = _: { }; }\n",
    )
    .unwrap();
    let own = own.to_str().unwrap();
    for url in [
        "https://user:SECRET@h.example/a.tar.gz",
        "https://h.example/a.tar.gz?token=SECRET",
        "tarball+https://user:pa/SECRET@h.example/a?token=SECRET",
        "git+https://user:SECRET@h.example/a?token=SECRET",
        "github:o/r?host=user:SECRET@h.example",
        "https://user:12 SECRET@h.example/a.tar.gz",
        "https://user:12'SECRET@h.example/a.tar.gz",
        "git+https://user:12 SECRET@h.example/a",
        "git+https://user:12'SECRET@h.example/a?ref=x",
        "github://SECRET@github.com/o/r",
        "github://SECRET/x@github.com/o/r",
        "github://SECRET#x@github.com/o/r",
        "github://user:SECRET@github.com/o/r",
        "github://user:SECRET/x@github.com/o/r",
        "github://user:SECRET/x@[::1]/o/r",
        "gitlab://SECRET/x@gitlab.com/o/r",
        "gitlab://user:SECRET/x@gitlab.com/o/r",
        "sourcehut://user:SECRET/x@git.sr.ht/~o/r",
        "github:o/r?host=user:SECRET/x@github.com",
        "github:o/r?ref=user%3ASECRET%40github.com",
        "github:o/SECRET@github.com/a..b",
        "github:o/SECRET%40github.com/a..b",
        "github:o/r?ref=user%253ASECRET%2540github.com",
        "github:o/r?rev=user%3ASECRET%40github.com",
        "github:o/r?dir=user%3ASECRET%40github.com",
        "git+https://h.example/a?ref=user%3ASECRET%40h",
        "gitlab://SECRET#x@gitlab.com/o/r",
        "sourcehut://SECRET#x%40git.sr.ht/~o/r",
        "flake://SECRET#x@h/r",
        "GitHub://SECRET/x@github.com/o/r",
        "https://user:pa#SECRET@h.example/x.tar.gz",
        "git+https://user:pa#SECRET@h.example/x",
        "gitlab:SECRET/x%2540gitlab.com/o/r",
        "gitlab://SECRET/x%2540gitlab.com/o/r",
    ] {
        fs::write(
            dir.join("flake.nix"),
            format!("{{ inputs.dep.url = \"{url}\"; outputs = _: {{ }}; }}\n"),
        )
        .unwrap();
        for args in [
            vec!["--offline", "-v", "lock"],
            vec!["--offline", "-v", "prefetch", url],
            vec!["--offline", "-v", "metadata", url],
            vec!["--offline", "-v", "build", url],
            vec!["--offline", "-v", "info", url],
            vec!["trust", url],
            vec!["trust", "--ignore", url],
            vec!["--offline", "-v", "eval", url],
            vec![
                "--offline",
                "-v",
                "build",
                own,
                "--override-input",
                "dep",
                url,
            ],
            vec![
                "--offline",
                "-v",
                "eval",
                own,
                "--override-input",
                "dep",
                url,
            ],
        ] {
            let out = fx.jdix().current_dir(&dir).args(&args).output().unwrap();
            assert!(!out.status.success(), "{args:?}");
            let text = stdout(&out) + &stderr(&out);
            assert!(
                !text.is_empty() && !text.contains("SECRET"),
                "{args:?}: {text}"
            );
        }
    }
}

/// A URL that is given as a local reference is no file, and can have a secret.
#[test]
fn no_missing_path_shows_the_secret_of_a_url() {
    let fx = Fixture::new();
    for form in ["git+file://", "path:", "path:https://", "./https://"] {
        for query in ["", "?dir=sub"] {
            let reference = format!("{form}user:SECRET@h.example/x{query}");
            for command in ["trust", "lock", "info", "prefetch"] {
                let out = fx.jdix().args([command, &reference]).output().unwrap();
                assert!(!out.status.success(), "{command} {reference}");
                let text = stdout(&out) + &stderr(&out);
                assert!(!text.contains("SECRET"), "{command}: {text}");
                assert!(text.contains("No such file"), "{command}: {text}");
            }
        }
    }
}

/// The same for a URL as the `dir` of a source that exists.
#[test]
fn no_missing_dir_shows_the_secret_of_a_url() {
    let fx = Fixture::new();
    let source = fx.flake.display();
    fs::create_dir(fx.flake.join("sub")).unwrap();
    std::os::unix::fs::symlink("sub", fx.flake.join("https:")).unwrap();
    for (dir, reason) in [
        ("http://user:SECRET@h.example/x", "does not contain"),
        (
            "http%3A%2F%2Fuser%3ASECRET%40h.example/x",
            "does not contain",
        ),
        ("https://user:SECRET@h.example/x", "symbolic link"),
    ] {
        for form in ["path:", "git+file://", ""] {
            let reference = format!("{form}{source}?dir={dir}");
            for command in ["trust", "lock", "info"] {
                let out = fx.jdix().args([command, &reference]).output().unwrap();
                assert!(!out.status.success(), "{command} {reference}");
                let text = stdout(&out) + &stderr(&out);
                assert!(!text.contains("SECRET"), "{command}: {text}");
                if form != "git+file://" {
                    assert!(text.contains(reason), "{command}: {text}");
                }
            }
        }
    }
}

/// The name of a project cannot change what the terminal shows.
#[test]
fn trust_shows_control_characters_in_a_project_name_as_escapes() {
    let fx = Fixture::new();
    let project = fx.base.join("a\u{1b}[2Kb");
    let source = project.join("source\u{1b}[2K");
    fs::create_dir_all(&source).unwrap();
    fs::copy(fx.flake.join("flake.nix"), source.join("flake.nix")).unwrap();
    let init = fx
        .command("git")
        .arg("init")
        .arg("-q")
        .arg(&project)
        .output();
    assert_success(&init.unwrap());
    let run = |dir: &Path, args: &[&str]| {
        let mut command = fx.jdix();
        command.current_dir(dir).arg("trust").args(args);
        let out = command.output().unwrap();
        // Only the variable for a part of the repository is refused.
        let refused = dir == source && args[0] == "--allow";
        assert_eq!(out.status.success(), !refused, "{args:?}: {out:?}");
        let text = stdout(&out) + &stderr(&out);
        assert!(!text.contains('\u{1b}'), "{args:?}: {text:?}");
        assert!(text.contains("b"), "{args:?}: {text:?}");
        text
    };
    let reference = format!("path:{}", source.display());
    let allow = ["--allow", "project", "--allow", "env:A"];
    for text in [
        run(&project, &allow),
        run(&project, &allow),
        run(&project, &["--show"]),
        run(&source, &["--allow", "env:A", &reference]),
        run(&source, &["--show", &reference]),
        run(&source, &["--untrust", &reference]),
        run(&project, &["--untrust"]),
        run(&project, &["--untrust"]),
    ] {
        assert!(text.contains("\\u{1b}[2K"), "{text}");
    }
}

/// Nor can it add a line to what `jdix trust` prints, and neither can a reference
/// in an error.
#[test]
fn trust_shows_a_project_name_on_one_line() {
    let fx = Fixture::new();
    let project = fx.base.join("a\nFORGED\tb");
    fs::create_dir(&project).unwrap();
    fs::copy(fx.flake.join("flake.nix"), project.join("flake.nix")).unwrap();
    for args in [&[][..], &["--show"], &["--untrust"], &["--untrust"]] {
        let mut command = fx.jdix();
        let out = command.current_dir(&project).arg("trust").args(args);
        let out = out.output().unwrap();
        assert_success(&out);
        let text = stdout(&out) + &stderr(&out);
        assert!(text.contains("a\\nFORGED\\tb"), "{args:?}: {text:?}");
        assert!(!text.contains("\nFORGED"), "{args:?}: {text:?}");
    }
    for (name, there) in [
        ("~a\u{1b}[2K\nFORGED\tb", true),
        ("~c\u{1b}[2K\nFORGED\tb", false),
        ("path:x\u{1b}[2K\nFORGED\tb", true),
        ("./a?dir=x\u{1b}[2K\nFORGED\tb", true),
        ("./a?x\u{1b}[2K\nFORGED\tb=1", true),
    ] {
        if there {
            fs::create_dir(fx.base.join(name)).unwrap();
        }
        let mut command = fx.jdix();
        let out = command.current_dir(&fx.base).args(["trust", name]);
        let out = out.output().unwrap();
        assert!(!out.status.success(), "{name:?}");
        let text = stderr(&out);
        assert!(!text.contains(['\u{1b}', '\t']), "{name:?}: {text:?}");
        assert!(!text.contains("\nFORGED"), "{name:?}: {text:?}");
        let hint = "use the directory with that name";
        assert_eq!(text.contains(hint), there, "{name:?}: {text:?}");
    }
}

#[test]
fn no_settings_error_shows_the_secret_of_a_url() {
    let fx = Fixture::new();
    let dir = fx.base.join("secret-settings");
    fs::create_dir(&dir).unwrap();
    let url = "https://user:SECRET@h.example/x";
    let run = |args: &[&str], conf: &str, toml: &str| {
        fs::write(dir.join("jdix.toml"), toml).unwrap();
        let mut command = fx.jdix();
        command.current_dir(&dir).args(args);
        let out = command.env("NIX_CONFIG", conf).output().unwrap();
        assert!(!out.status.success(), "{args:?} {conf} {toml}");
        let text = stdout(&out) + &stderr(&out);
        assert!(!text.contains("SECRET"), "{text}");
        text
    };
    let config = ["--offline", "config", "list"];
    let text = run(&config, &format!("bad line {url}"), "");
    assert!(text.contains("NIX_CONFIG:1: syntax error"), "{text}");
    let text = run(&config, &format!("\ncores = {url}"), "");
    assert!(text.contains("NIX_CONFIG:2: the setting 'cores'"), "{text}");
    let text = run(&config, "", &format!("substituters = {url}\n"));
    assert!(
        text.contains("jdix.toml") && text.contains("line 1"),
        "{text}"
    );
    run(&config, "", &format!("cores = \"{url}\"\n"));
    run(&["--cores", url, "config", "list"], "", "");
    run(
        &["nix", "--option", "cores", url, "flake", "metadata"],
        "",
        "",
    );
    run(&["eval", "--expr", &format!("throw \"no {url}\"")], "", "");
}

/// Only the cache whose host is not certain is ignored, and the grant for the
/// others does not cover it.
#[test]
fn a_cache_without_a_certain_host_does_not_disable_the_others() {
    for in_flake in [true, false] {
        let fx = Fixture::new();
        let file = if in_flake {
            other_cache_in_nix_config(&fx);
            "flake.nix"
        } else {
            other_cache_in_jdix_toml(&fx, &fx.flake);
            "jdix.toml"
        };
        let file = fx.flake.join(file);
        let text = fs::read_to_string(&file).unwrap();
        let comma = if in_flake { "" } else { "," };
        let more = format!("\"https://\u{202e}a.example\"{comma} \"daemon\"{comma} \"file://");
        fs::write(&file, text.replacen("\"file://", &more, 1)).unwrap();

        let run = |args: &[&str]| fx.jdix().args(args).output().unwrap();
        let shown = run(&["trust", "--show", "nix-config"]);
        assert_success(&shown);
        let text = stdout(&shown);
        assert!(
            text.contains("other-cache") && !text.contains("daemon"),
            "{text}"
        );
        let grant = text
            .lines()
            .find_map(|line| line.strip_prefix("current: "))
            .unwrap();
        assert_success(&run(&["trust"]));
        assert_success(&run(&["trust", "--allow", grant]));

        let out = run(&["-v", "--offline", "build", ".#hello"]);
        assert_success(&out);
        for err in [stderr(&shown), stderr(&out)] {
            assert!(err.contains("ignoring a cache"), "{err}");
            assert!(err.contains("'daemon'"), "{err}");
            assert!(err.contains("\\u{202e}a.example"), "{err}");
            assert!(!err.contains('\u{202e}'), "{err}");
        }
    }
}

/// A flake whose only cache is left out keeps the user's caches and their keys.
#[test]
fn a_left_out_cache_does_not_replace_the_keys_of_the_others() {
    let fx = Fixture::cached();
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let key = support::base64(
        ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED)
            .verifying_key()
            .as_bytes(),
    );
    let config = format!(
        "{{ nixConfig = {{ substituters = [ \"daemon\" ]; trusted-public-keys = [ \"other-1:{key}\" ]; }};"
    );
    fs::write(&flake, text.replacen('{', &config, 1)).unwrap();
    let run = |args: &[&str]| fx.jdix().args(args).output().unwrap();
    let shown = run(&["trust", "--show", "nix-config"]);
    assert_success(&shown);
    let shown = stdout(&shown);
    let grant = shown
        .lines()
        .find_map(|line| line.strip_prefix("current: "))
        .unwrap();
    assert_success(&run(&["trust"]));
    assert_success(&run(&["trust", "--allow", grant]));
    let out = run(&["--offline", "build", ".#hello"]);
    assert_success(&out);
    assert!(stderr(&out).contains("ignoring a cache"));
}

/// A home directory that doesn't exist, as in some containers, is named with
/// what jdix needs it for.
#[test]
fn a_missing_home_is_named() {
    let fx = Fixture::cached();
    let home = fx.base.join("missing-home");
    let commands: [&[&str]; 4] = [
        &["build", ".#hello"],
        &["dev", "--no-hook", ".", "--", "true"],
        &["run", ".#hello"],
        &["env"],
    ];
    for args in commands {
        let out = fx
            .jdix()
            .env_remove("JDIX_ROOT")
            .env("HOME", &home)
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        let text = stderr(&out);
        assert!(
            text.contains(&format!("cannot open HOME ({})", home.display())),
            "{args:?}: {text}"
        );
        assert!(text.contains("store in .jdix"), "{args:?}: {text}");
        assert!(text.contains("JDIX_ROOT"), "{args:?}: {text}");
        assert!(!home.exists(), "{args:?}");
    }
}
