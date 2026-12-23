//! End-to-end tests of the `jdix` binary against a synthetic flake and a
//! signed `file://` binary cache. Offline, without Nix, and without running
//! any builder: every package is substituted.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod evaluations;
mod inputs;
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use support::{
    Fixture, HELLO, UNTRUSTED, assert_failure, assert_success, fail_tree, hello_tree, stderr,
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
    let fx = Fixture::cached();
    let path = build_path(&fx, ".#hello");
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
    assert_eq!(build_path(&fx, ".#hello"), path);
    assert_eq!(fx.prefixes().len(), 1);
    // The default package is the same output.
    assert_eq!(build_path(&fx, "."), path);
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
    rustix::fs::flock(&held, rustix::fs::FlockOperation::LockShared).unwrap();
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
    if !matches!(
        jdix_nix_build::check_sandbox(),
        Ok(jdix_nix_build::SandboxCheck::Verified)
    ) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sh");
        fs::copy("/bin/dash", &path).unwrap();
        let status = std::process::Command::new("/usr/bin/codesign")
            .env_clear()
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&path)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "codesign failed");
        Some(fs::read(path).unwrap())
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
    // right after the recursion. macOS refuses before evaluating it.
    let out = fx
        .shim()
        .args(["print-dev-env", "--offline"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let expected = if cfg!(target_os = "macos") {
        "development environments on macOS"
    } else {
        "past the deep value"
    };
    assert!(err.contains(expected), "{err}");

    // Recursion without an end still stops.
    let out = fx.shim().args(["eval", ".#endless"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(LIMIT), "{}", stderr(&out));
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
/// to the fixture's flake.
fn more_packages(fx: &Fixture) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen(
            "      fail = mk",
            r#"      multi = mk "multi-${hello.name}" { outputs = [ "out" "dev" ]; };
      src = derivation {
        name = "src";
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
fn a_fixed_output_root_is_fetched_rather_than_substituted() {
    let fx = Fixture::new();
    more_packages(&fx);
    let drv = fx.eval_raw(".#src.drvPath");
    // Substitution refuses a fixed-output root, so this reaches the local
    // fetcher, which offline refuses naming the missing URL.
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
    assert_eq!(stdout(&out), format!("removed every grant for {root}\n"));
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
    other_cache_in_jdix_toml(fx, dir);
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
    assert_eq!(
        stdout(&out),
        format!("removed every grant for {}\n", fx.flake.display())
    );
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
    assert_eq!(trust(&["--show"]), format!("{root} has no grants\n"));
    assert_eq!(trust(&[]), format!("allowed project for {root}\n"));
    assert_eq!(
        trust(&[]),
        format!("project was already allowed for {root}\n")
    );
    assert_eq!(
        trust(&["--allow", "env:API_URL"]),
        format!("allowed env:API_URL for {root}\n")
    );
    assert_eq!(
        trust(&["--revoke", "env:api_url"]),
        "revoked 1 grant(s) matching env:api_url\n"
    );
    assert_eq!(
        trust(&["--untrust"]),
        format!("removed every grant for {root}\n")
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
#[cfg(target_os = "linux")]
#[test]
fn a_hash_in_a_project_path_names_no_attribute() {
    let fx = Fixture::new();
    let shells = |name: &str, message: &str| {
        let systems = ["x86_64-linux", "aarch64-linux"]
            .map(|s| format!("{s}.{name} = throw \"{message}\";"))
            .join(" ");
        format!("{{ outputs = {{ self }}: {{ devShells = {{ {systems} }}; }}; }}\n")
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
        eprintln!("skipped: no script(1)");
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
    assert_eq!(doc_json["checks"].as_array().unwrap().len(), 5);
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
#[cfg(target_os = "linux")]
fn keep_dev_shell(fx: &Fixture, hook: Option<&str>) {
    let system = support::system();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "      number = 42;",
        "      devShells.${system}.default = mk \"shell\" { };\n      number = 42;",
        1,
    );
    fs::write(&path, text).unwrap();
    let drv = fx.eval_raw(&format!(".#devShells.{system}.default.drvPath"));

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
    keep_capture(fx, &drv, variables);
}

/// Keep a capture of `variables` for the dev shell whose derivation is `drv`.
#[cfg(target_os = "linux")]
fn keep_capture(fx: &Fixture, drv: &str, variables: serde_json::Value) {
    use jdix_flake::realise::{Prefix, Runtime};
    let mut prefix = Prefix::new(&fx.root).unwrap();
    prefix.retain(drv, &prefix.path()).unwrap();
    Runtime::open(&fx.root, &format!("devenv-v2:{drv}"))
        .unwrap()
        .publish(&serde_json::json!({
            "env": {
                "bashFunctions": { "greet": " \n    echo captured\n" },
                "variables": variables,
            },
            "outputs": {},
            "prefix": prefix.id(),
        }))
        .unwrap();
}

/// A kept shell is found by its derivation, which the inputs decide, so an
/// overridden input never gets the shell of another one.
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
const CODE_BEARING: [&str; 5] = [
    "GIT_SSH_COMMAND",
    "LD_PRELOAD",
    "NODE_OPTIONS",
    "PROMPT_COMMAND",
    "PYTHONPATH",
];

/// The warnings for `names`, for a project with or without its own grant.
#[cfg(target_os = "linux")]
fn left_out(fx: &Fixture, names: &[&str], trusted: bool) -> String {
    let root = fx.flake.display();
    let first = if trusted {
        String::new()
    } else {
        format!("jdix trust {root} && ")
    };
    names
        .iter()
        .map(|name| {
            format!(
                "warning: left out {name} from the dev shell: it can make other programs run code; \
                 allow it with: {first}jdix trust --allow env:{name} {root}\n"
            )
        })
        .collect()
}

#[cfg(target_os = "linux")]
const ENV_FORMATS: [&[&str]; 5] = [
    &["env"],
    &["env", "--bash"],
    &["env", "--zsh"],
    &["env", "--fish"],
    &["env", "--json"],
];

#[cfg(target_os = "linux")]
#[test]
fn env_and_x_leave_out_variables_that_carry_code() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    let expected = left_out(&fx, &CODE_BEARING, false);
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

/// Only values are missing from the JSON: its shape, the hook text a user
/// reviews and the names every capture has stay.
#[cfg(target_os = "linux")]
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
    assert_eq!(env, whole);
    assert_eq!(env["variables"]["shellHook"]["value"], "echo hook-ran");
    assert_eq!(env["variables"]["HOME"]["value"], "/build");
}

#[cfg(target_os = "linux")]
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
    assert_eq!(stderr(&out), left_out(&fx, &CODE_BEARING, false));
    trust(&[]);
    let rest = left_out(&fx, &CODE_BEARING[..4], true);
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
    assert_eq!(warnings, left_out(&fx, &CODE_BEARING, true));
}

/// `jdix trust` records grants at the Git root, also for a `path:` flake
/// below it, so that is where they are looked up.
#[cfg(target_os = "linux")]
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
    let printed = warnings
        .lines()
        .find_map(|line| {
            line.contains(" PYTHONPATH ")
                .then(|| line.split_once("allow it with: ").unwrap().1)
        })
        .unwrap();
    for command in printed.split(" && ") {
        let args = command.strip_prefix("jdix ").unwrap().split(' ');
        assert_success(&fx.jdix().args(args).output().unwrap());
    }
    let (text, warnings) = env();
    assert!(text.contains("PYTHONPATH='/s/python'"), "{text}");
    assert!(!warnings.contains("PYTHONPATH"), "{warnings}");
}

#[cfg(target_os = "linux")]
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
        assert!(stderr(&out).contains("it is not trusted"));
    }
    let grant = format!(
        "hook:.#devShells.{}.default=sha256:{}",
        support::system(),
        hex::encode(Sha256::digest(hook))
    );
    for args in [&[][..], &["--allow", &grant]] {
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
}

/// `--hook` approves nothing by itself: a shell without a hook stays data.
/// `jdix dev` and the Nix-compatible commands apply the whole shell.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_without_a_hook_is_whole_only_in_dev_and_the_shim() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let expected = left_out(&fx, &CODE_BEARING, false);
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
#[cfg(target_os = "linux")]
#[test]
fn applying_a_data_only_shell_keeps_the_callers_code() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, None);
    let script = "greet() { echo mine; }; export -f greet; export PYTHONPATH=/mine\n\
         eval \"$(\"$JDIX\" env 2>/dev/null)\"\n\
         greet; /usr/bin/env\n";
    let out = fx
        .command("bash")
        .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.starts_with("captured\n"), "{text}");
    assert!(text.contains("PYTHONPATH=/mine\n"), "{text}");
    assert!(!text.contains("BASH_FUNC_greet"), "{text}");

    // `set -a` exports new functions. The caller's setting stays on.
    let script = "set -ae; eval \"$(\"$JDIX\" env 2>/dev/null)\"\n\
         greet; [[ $- == *a* ]] || exit 3\n/usr/bin/env\n";
    let out = fx
        .command("bash")
        .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.starts_with("captured\n"), "{text}");
    assert!(!text.contains("BASH_FUNC_"), "{text}");
    let out = fx
        .command("bash")
        .env("JDIX", env!("CARGO_BIN_EXE_jdix"))
        .args([
            "-c",
            "greet() { echo mine; }; export -f greet; exec \"$JDIX\" x -- /usr/bin/env",
        ])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(!stdout(&out).contains("BASH_FUNC_greet"));
}

/// Run `git` in `dir` with nothing from the caller's Git setup.
fn git_in(fx: &Fixture, dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &fx.base)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert_success(&out);
}

#[cfg(target_os = "linux")]
fn env_hook(fx: &Fixture) -> std::process::Output {
    let url = fx.flake_url();
    fx.jdix().args(["env", "--hook", &url]).output().unwrap()
}

#[cfg(target_os = "linux")]
fn hook_grant(flake: &str, hook: &str) -> jdix_trust::Grant {
    let attribute = format!("devShells.{}.default", system());
    let sha256 = jdix_trust::sha256_hex(hook.as_bytes());
    jdix_trust::Grant::hook(flake, &attribute, &sha256).unwrap()
}

fn trust_store(fx: &Fixture) -> jdix_trust::TrustStore {
    jdix_trust::TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap()
}

/// `jdix trust` records grants at the Git root, also for a `path:` flake
/// below it, whether or not Git tracks the flake.
#[cfg(target_os = "linux")]
#[test]
fn the_printed_hook_grant_works_for_a_path_flake_in_a_worktree() {
    for tracked in [false, true] {
        let fx = Fixture::new();
        keep_dev_shell(&fx, Some("echo hook-ran"));
        git_in(&fx, &fx.base, &["init", "-q"]);
        if tracked {
            git_in(&fx, &fx.base, &["add", "flake/flake.nix"]);
        }
        let out = env_hook(&fx);
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        let base = fx.base.display();
        let grant = hook_grant("flake", "echo hook-ran");
        let printed = err.lines().last().unwrap().trim();
        assert_eq!(
            printed,
            format!("jdix trust {base} && jdix trust --allow '{grant}' {base}"),
        );
        run_printed(&fx, &printed.replace('\'', ""));
        let out = env_hook(&fx);
        assert_success(&out);
        assert!(stdout(&out).contains("echo hook-ran"), "{}", stdout(&out));

        // Another hook has another pin, so it is refused.
        let wrong = hook_grant("flake", "echo other").to_string();
        let out = fx
            .jdix()
            .args(["trust", "--allow", &wrong, &fx.base.display().to_string()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let current = jdix_trust::sha256_hex(b"echo hook-ran");
        assert!(stderr(&out).contains(&current), "{}", stderr(&out));
    }
}

/// `script` from util-linux, which gives a command a terminal.
#[cfg(target_os = "linux")]
fn script() -> Option<&'static str> {
    ["/usr/bin/script", "/bin/script"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
}

/// [env_hook] on a terminal, with `y` typed at its prompt.
#[cfg(target_os = "linux")]
fn env_hook_answering_yes(fx: &Fixture) {
    answer_yes(fx, &["env", "--hook", &fx.flake_url()]);
}

/// Run `jdix <args>` on a terminal, with `y` typed at its prompt.
#[cfg(target_os = "linux")]
fn answer_yes(fx: &Fixture, args: &[&str]) {
    use std::io::Write;
    // `script -c` gives this to a shell.
    let run: String = std::iter::once(&env!("CARGO_BIN_EXE_jdix"))
        .chain(args)
        .map(|arg| format!("'{}' ", arg.replace('\'', r"'\''")))
        .collect();
    let mut child = fx
        .command(script().unwrap())
        .args(["-qec", &run, "/dev/null"])
        .env("TERM", "dumb")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
}

/// `y` at the prompt records the grant that the printed command does.
#[cfg(target_os = "linux")]
#[test]
fn an_answered_hook_prompt_records_the_grant_at_the_git_root() {
    if script().is_none() {
        eprintln!("skipped: no script(1)");
        return;
    }
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    git_in(&fx, &fx.base, &["init", "-q"]);
    env_hook_answering_yes(&fx);
    let recorded = trust_store(&fx).load(&fx.base).unwrap();
    assert_eq!(
        recorded.grants().collect::<Vec<_>>(),
        [&hook_grant("flake", "echo hook-ran")]
    );
    assert!(trust_store(&fx).show(&fx.flake).unwrap().is_none());

    assert_success(&fx.jdix().arg("trust").output().unwrap());
    assert_success(&env_hook(&fx));
}

/// Approving a hook again, by either way, also replaces the pin that jdix
/// 1.3 or earlier recorded, and no other attribute's.
#[cfg(target_os = "linux")]
#[test]
fn a_new_hook_grant_replaces_one_recorded_under_the_flake() {
    use jdix_trust::Grant;
    for prompt in [true, false] {
        if prompt && script().is_none() {
            eprintln!("skipped the prompt: no script(1)");
            continue;
        }
        let fx = Fixture::new();
        keep_dev_shell(&fx, Some("echo hook-ran"));
        git_in(&fx, &fx.base, &["init", "-q"]);
        let store = trust_store(&fx);
        let sha256 = "0".repeat(64);
        let other = Grant::hook(".", "devShells.x.other", &sha256).unwrap();
        for grant in [
            Grant::Project,
            hook_grant(".", "echo former"),
            other.clone(),
        ] {
            store.allow(&fx.flake, grant, "test").unwrap();
        }
        if prompt {
            env_hook_answering_yes(&fx);
        } else {
            let grant = hook_grant("flake", "echo hook-ran").to_string();
            let args = ["trust", "--allow", &grant];
            let out = fx.jdix().args(args).output().unwrap();
            assert_success(&out);
            // Only the flake's directory is trusted, not the Git root.
            assert_eq!(
                stderr(&out),
                format!(
                    "grants apply once the project is trusted: jdix trust {}\n",
                    fx.base.display()
                )
            );
            let args = ["trust", "--allow", &grant, "--allow", "project"];
            let out = fx.jdix().args(args).output().unwrap();
            assert_success(&out);
            assert_eq!(stderr(&out), "");
        }
        let left = store.load(&fx.flake).unwrap();
        assert_eq!(
            left.grants().collect::<Vec<_>>(),
            [&Grant::Project, &other],
            "prompt: {prompt}"
        );
    }
}

/// `--revoke hook:<flake>#...` names a flake of this project: not one in a
/// Git repository of its own below it, and with `.` only the one at the root.
#[cfg(target_os = "linux")]
#[test]
fn revoking_a_hook_leaves_other_projects_alone() {
    let fx = Fixture::new();
    git_in(&fx, &fx.base, &["init", "-q"]);
    let store = trust_store(&fx);
    let grant = hook_grant(".", "echo hi");
    store.allow(&fx.flake, grant.clone(), "test").unwrap();
    let base = fx.base.display().to_string();
    let revoke = |flake: &str, path: &str| {
        let arg = format!("hook:{flake}#devShells.{}.default", system());
        let args = ["trust", "--revoke", &arg, path];
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        stdout(&out)
    };
    assert!(revoke(".", ".").starts_with("revoked 0 "));
    git_in(&fx, &fx.flake, &["init", "-q"]);
    assert!(revoke("flake", &base).starts_with("revoked 0 "));
    let nested = fx.flake.display().to_string();
    assert!(revoke(".", &nested).starts_with("revoked 1 "));
    store.allow(&fx.flake, grant, "test").unwrap();
    fs::remove_dir_all(fx.flake.join(".git")).unwrap();
    assert!(revoke("flake", &base).starts_with("revoked 1 "));
}

/// jdix 1.3 and earlier recorded a `path:` flake's hook under the flake's
/// own directory. That grant still counts, for that exact hook, and can be
/// listed and revoked.
#[cfg(target_os = "linux")]
#[test]
fn hook_grants_recorded_under_a_nested_path_flake_still_work() {
    use jdix_trust::Grant;
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    git_in(&fx, &fx.base, &["init", "-q"]);
    let store = trust_store(&fx);
    let old = hook_grant(".", "echo hook-ran");
    store.allow(&fx.flake, old.clone(), "test").unwrap();
    // No project grant, neither there nor at the Git root.
    assert_eq!(env_hook(&fx).status.code(), Some(1));

    // Trusted at the Git root, as the old prompt said to do.
    assert_success(&fx.jdix().arg("trust").output().unwrap());
    assert_success(&env_hook(&fx));
    let out = fx.jdix().args(["trust", "--show"]).output().unwrap();
    assert_success(&out);
    let shown = stdout(&out);
    assert!(shown.starts_with(&format!("{}\n", fx.base.display())));
    // Shown as in force, by the name that `--revoke` takes.
    let name = hook_grant("flake", "echo hook-ran");
    assert!(
        shown.contains(&format!("\n{}\n  {name}", fx.flake.display())),
        "{shown}"
    );
    assert!(!shown.contains("not trusted"), "{shown}");

    // Trusted only there, before the Git repository existed.
    let base = fx.base.display().to_string();
    let untrust = |path: &str| {
        let args = ["trust", "--untrust", path];
        assert_success(&fx.jdix().args(args).output().unwrap());
    };
    untrust(&base);
    assert_eq!(env_hook(&fx).status.code(), Some(1));
    store.allow(&fx.flake, Grant::Project, "test").unwrap();
    assert_success(&env_hook(&fx));

    // The pin is that of the exact hook.
    let other = hook_grant(".", "echo other");
    store.allow(&fx.flake, other, "test").unwrap();
    assert_eq!(env_hook(&fx).status.code(), Some(1));

    // A flake below this one has its own grants.
    store.allow(&fx.flake, old.clone(), "test").unwrap();
    let inner = fx.flake.join("inner");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("flake.nix"), "{ outputs = _: { }; }\n").unwrap();
    let kept = store.show(&fx.flake).unwrap();
    for args in [&["--revoke", "hook"][..], &["--show"], &["--untrust"]] {
        let mut trust = fx.jdix();
        trust.current_dir(&inner).arg("trust").args(args);
        let out = trust.output().unwrap();
        assert_success(&out);
        assert!(!stdout(&out).contains("hook:"), "{args:?}");
        assert_eq!(store.show(&fx.flake).unwrap(), kept, "{args:?}");
    }
    fs::remove_dir_all(&inner).unwrap();

    // Revoking finds it, by either name.
    let new = format!("hook:flake#devShells.{}.default", system());
    for (revoke, path) in [("hook", "."), (&new, base.as_str())] {
        store.allow(&fx.flake, old.clone(), "test").unwrap();
        assert_success(&env_hook(&fx));
        let args = ["trust", "--revoke", revoke, path];
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        assert_eq!(
            stdout(&out),
            format!("revoked 1 grant(s) matching {revoke}\n")
        );
        assert_eq!(env_hook(&fx).status.code(), Some(1));
    }
    untrust(".");
    assert!(store.show(&fx.flake).unwrap().is_none());
}

/// A grant cannot name a directory with a `#` in it, so a `path:` flake there
/// keeps the grants under its own directory, as in jdix 1.3.
#[cfg(target_os = "linux")]
#[test]
fn hook_grants_work_for_a_directory_that_a_grant_cannot_name() {
    let fx = Fixture::new();
    keep_dev_shell(&fx, Some("echo hook-ran"));
    git_in(&fx, &fx.base, &["init", "-q"]);
    let dir = fx.base.join("a#b");
    fs::create_dir(&dir).unwrap();
    fs::copy(fx.flake.join("flake.nix"), dir.join("flake.nix")).unwrap();
    let env_hook = || {
        let mut env = fx.jdix();
        env.current_dir(&dir).args(["env", "--hook", "path:."]);
        env.output().unwrap()
    };
    // The same hook of the flake at the root is another grant.
    let store = trust_store(&fx);
    let grant = hook_grant(".", "echo hook-ran");
    for grant in [jdix_trust::Grant::Project, grant.clone()] {
        store.allow(&fx.base, grant, "test").unwrap();
    }
    let out = env_hook();
    assert_eq!(out.status.code(), Some(1));
    // `jdix trust --allow` would approve the hook of the flake at the root.
    let err = stderr(&out);
    assert!(err.contains("it is not trusted"), "{err}");
    assert!(err.contains("cannot name a flake"), "{err}");
    assert!(!err.contains("--allow"), "{err}");
    store.allow(&dir, grant.clone(), "test").unwrap();
    assert_success(&env_hook());

    // The list shows no name that `--revoke` would read as another flake's.
    let trust = |args: &[&str]| {
        let out = fx.jdix().arg("trust").args(args).arg(&dir).output();
        let out = out.unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let shown = trust(&["--show"]);
    assert!(!shown.contains("hook:a#b"), "{shown}");
    assert_eq!(shown.matches(&grant.to_string()).count(), 2, "{shown}");
    assert_eq!(shown.matches("'--revoke hook'").count(), 1, "{shown}");
    // What the note says to run does remove it.
    let revoked = trust(&["--revoke", "hook"]);
    assert!(revoked.contains("revoked 2 grant(s)"), "{revoked}");
    assert_eq!(env_hook().status.code(), Some(1));
}

/// Approving the caches of a flake replaces its older grant however the flake
/// is read, and approving those of a configuration file does not.
#[cfg(target_os = "linux")]
#[test]
fn a_new_cache_grant_replaces_only_the_flakes_own() {
    use jdix_trust::{Grant, NixConfig};
    let fx = Fixture::new();
    other_cache_in_nix_config(&fx);
    git_in(&fx, &fx.base, &["init", "-q"]);
    git_in(&fx, &fx.base, &["add", "flake/flake.nix"]);
    let store = trust_store(&fx);
    let set = |url: &str| NixConfig::new([url], Vec::<String>::new()).unwrap();
    let older = Grant::NixConfig(set("https://older.invalid"));
    store.allow(&fx.flake, older.clone(), "test").unwrap();

    let toml = "https://toml.invalid";
    let text = format!("extra-substituters = [\"{toml}\"]\n");
    fs::write(fx.base.join("jdix.toml"), text).unwrap();
    let grant = format!("nix-config=sha256:{}", set(toml).digest());
    let args = ["trust", "--allow", &grant];
    assert_success(&fx.jdix().args(args).output().unwrap());
    let left = store.load(&fx.flake).unwrap();
    assert_eq!(left.grants().collect::<Vec<_>>(), [&older]);

    if script().is_none() {
        eprintln!("skipped the prompt: no script(1)");
        return;
    }
    // Read as a Git flake, not as a `path:` one.
    let number = format!("{}#number", fx.flake.display());
    answer_yes(&fx, &["nix", "eval", &number]);
    assert_eq!(store.load(&fx.flake).unwrap().grants().count(), 0);
}

/// A flake's caches are granted at the Git root too, and a grant recorded
/// under the flake's own directory still counts.
#[test]
fn flake_cache_grants_work_for_a_path_flake_in_a_worktree() {
    let fx = Fixture::new();
    other_cache_in_nix_config(&fx);
    git_in(&fx, &fx.base, &["init", "-q"]);
    let url = format!("{}#hello", fx.flake_url());
    // Only the flake's cache has hello. Without it, hello has to be built.
    let granted = || {
        let args = ["build", &url, "--dry-run"];
        let out = fx.shim().args(args).output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        let ignored = err.contains("ignoring untrusted flake configuration setting");
        assert_eq!(err.contains("will be built"), ignored, "{err}");
        !ignored
    };
    assert!(!granted());
    let show = ["trust", "--show", "nix-config"];
    let out = fx.jdix().args(show).output().unwrap();
    assert_success(&out);
    let shown = stdout(&out);
    let current = shown
        .lines()
        .find_map(|line| line.strip_prefix("current: "))
        .unwrap_or_else(|| panic!("{shown}"));
    run_printed(&fx, &format!("jdix trust && jdix trust --allow {current}"));
    let store = trust_store(&fx);
    let recorded = store.load(&fx.base).unwrap();
    assert!(granted());

    let caches = recorded
        .grants()
        .find(|grant| matches!(grant, jdix_trust::Grant::NixConfig(_)))
        .unwrap();
    // Granting them again replaces the older grant.
    store.allow(&fx.flake, caches.clone(), "test").unwrap();
    run_printed(&fx, &format!("jdix trust --allow {current}"));
    assert_eq!(store.load(&fx.flake).unwrap().grants().count(), 0);
    let args = ["trust", "--revoke", "nix-config"];
    assert_success(&fx.jdix().args(args).output().unwrap());
    assert!(!granted());
    store.allow(&fx.flake, caches.clone(), "test").unwrap();
    assert!(granted());
}

#[test]
fn no_output_shows_the_secret_of_a_url() {
    let fx = Fixture::new();
    let dir = fx.base.join("secret");
    fs::create_dir(&dir).unwrap();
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
