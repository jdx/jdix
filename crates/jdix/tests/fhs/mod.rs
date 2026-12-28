//! The start script of `buildFHSEnv` works with a store outside `/nix`, also in what an
//! earlier jdix relocated.
use crate::support::{Fixture, KEY_NAME, Node, assert_success, publish_with, stderr, stdout};
use std::fs;
use std::path::{Path, PathBuf};

/// The script of nixpkgs 25.11, where `@libc@` stands for all packages in it.
const START: &str = include_str!("start.sh");
/// jdix 1.8.1 and earlier leave the script as it is.
const EARLIER: &str = "JDIX_TEST_OLD_FHS_START";

/// `start` is a script that is built here, `cached` is the same from a cache, and `user`
/// refers to both. The shell `hooked` has the script in its hook, and `path` has both files.
fn fixture() -> Option<crate::shared_files::Shared> {
    let setup = "more() {\n    record shellHook \"$hook\"\n    \
                 record SCRIPTS \"$start $cached\"\n}\nmore=more";
    let fx = crate::shells::fixture(setup)?;
    let path = fx.flake.join("flake.nix");
    fs::write(fx.flake.join("start.sh"), START).unwrap();
    let packages = r##"      libc = mk "glibc-1" { };
      hook = builtins.replaceStrings [ "@libc@" ] [ "${libc}" ] (builtins.readFile ./start.sh);
      start = derivation {
        name = "demo-bwrap";
        inherit system stdenv hook;
        builder = "${sh}/bin/sh";
        args = [ "-c" "printf '%s' \"$hook\" > \"$out\"" ];
      };
      cached = mk "cached-bwrap" { inherit libc; };
      user = local "user-1" "${cached} ${start}";
      hooked = shellOf "hooked-1" { inherit hook; };
      path = shellOf "path-1" { inherit start cached; hook = "echo hi"; };
      built = shellOf "built-1" { inherit start; hook = "echo hi"; };
      common = shellOf "common-1" { inherit cached; hook = "echo hi"; };
      write = name: text: derivation {
        inherit name system stdenv text;
        builder = "${sh}/bin/sh";
        args = [ "-c" "printf '%s' \"$text\" > \"$out\"" ];
      };
      others = shellOf "others-1" {
        start = write "bare-bwrap" (builtins.replaceStrings [ "@libc@" ] [ "" ] (builtins.readFile ./start.sh));
        cached = write "text-bwrap" (builtins.replaceStrings [ "#!${libc}/bin/sh\n" ] [ "" ] hook);
        hook = "echo hi";
      };
      one = local "one-1""##;
    let nix = fs::read_to_string(&path).unwrap();
    let nix = nix
        .replacen("      one = local \"one-1\"", packages, 1)
        .replacen(
            "inherit hello fail ",
            "inherit hello fail libc start cached user hooked path built common others ",
            1,
        );
    fs::write(&path, nix).unwrap();
    let (libc, cached) = (fx.out_path("libc"), fx.out_path("cached"));
    fx.publish("libc", &Node::Dir(vec![]), &fx.trusted);
    let script = START.replace("@libc@", &libc).into_bytes();
    let script = Node::File(script, true);
    publish_with(&fx.cache, &cached, &[&libc], &script, &fx.trusted, KEY_NAME);
    Some(fx)
}

/// Whether each script in `text` is adapted. All have to be one or the other.
fn is_adapted(text: &str) -> bool {
    let adapted = text.contains("\n\"${auto_mounts[@]}\" --bind-try /nix /nix\n");
    assert_ne!(adapted, text.contains("\n  --bind /nix /nix\n"), "{text}");
    adapted
}

fn file(path: &Path) -> bool {
    is_adapted(&fs::read_to_string(path).unwrap())
}

fn build(fx: &Fixture, package: &str, earlier: bool) -> PathBuf {
    let mut command = fx.jdix();
    command.args(["build", &format!(".#{package}")]);
    if earlier {
        command.env(EARLIER, "1");
    }
    let out = command.output().unwrap();
    assert_success(&out);
    assert!(!stderr(&out).contains("warning"), "{}", stderr(&out));
    stdout(&out).trim().into()
}

/// The hook of a shell, and the scripts among its inputs.
fn shell(fx: &Fixture, name: &str, earlier: bool, options: &[&str]) -> (String, Vec<PathBuf>) {
    let mut command = fx.jdix();
    command
        .args(["env", "--json", &format!(".#{name}")])
        .args(options);
    if earlier {
        command.env(EARLIER, "1");
    }
    let out = command.output().unwrap();
    assert_success(&out);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let value = |name: &str| {
        json["variables"][name]["value"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let scripts = value("SCRIPTS");
    let scripts = scripts.split_whitespace().map(PathBuf::from).collect();
    (value("shellHook"), scripts)
}

#[test]
fn a_package_of_an_earlier_version_is_adapted() {
    let Some(fx) = fixture() else { return };
    // And the earlier version goes on with what this one made.
    for package in ["start", "cached"] {
        for earlier in [true, false, false, true, false] {
            assert_eq!(file(&build(&fx, package, earlier)), !earlier);
        }
    }
    for earlier in [true, false, true, false] {
        let user = build(&fx, "user", earlier);
        let scripts = fs::read_to_string(user).unwrap();
        let scripts: Vec<_> = scripts.split_whitespace().skip(1).collect();
        assert_eq!(scripts.len(), 2);
        for script in scripts {
            assert_eq!(file(Path::new(script)), !earlier, "{script}");
        }
    }
    // What was verified stays as it is.
    let stored = fx
        .root
        .join("runtime/store")
        .join(crate::sharing::name_of(&fx, "cached"));
    assert!(!file(&stored));
}

#[test]
fn a_shell_of_an_earlier_version_is_adapted() {
    let Some(fx) = fixture() else { return };
    for (earlier, adapted) in [(true, false), (false, true), (true, true), (false, true)] {
        // The hook only on Linux, where such a script can run.
        let hook = shell(&fx, "hooked", earlier, &[]).0;
        assert_eq!(is_adapted(&hook), adapted && cfg!(target_os = "linux"));
        let (hook, scripts) = shell(&fx, "path", earlier, &[]);
        assert_eq!((&*hook, scripts.len()), ("echo hi", 2));
        for script in scripts {
            assert_eq!(file(&script), adapted, "{}", script.display());
        }
    }
    // It was set up again once, and then only opened.
    let before = shell(&fx, "path", false, &[]).1;
    assert_eq!(shell(&fx, "path", false, &[]).1, before);
}

/// What it has itself and what it shares count alone too.
#[test]
fn one_script_of_an_earlier_version_is_enough() {
    let Some(fx) = fixture() else { return };
    for name in ["built", "common"] {
        for (earlier, adapted) in [(true, false), (false, true)] {
            let scripts = shell(&fx, name, earlier, &[]).1;
            assert_eq!(scripts.len(), 1);
            assert_eq!(file(&scripts[0]), adapted, "{name}");
        }
    }
}

/// Relocation leaves them alone, so they are not from an earlier version either.
#[test]
fn a_shell_with_other_scripts_is_set_up_once() {
    let Some(fx) = fixture() else { return };
    let before = shell(&fx, "others", false, &[]).1;
    assert_eq!(before.len(), 2);
    for script in &before {
        assert!(!file(script), "{}", script.display());
    }
    for _ in 0..2 {
        assert_eq!(shell(&fx, "others", false, &[]).1, before);
    }
}

/// While another command builds, only a shell that is up to date opens at once.
#[test]
fn a_shell_of_an_earlier_version_waits_for_its_turn() {
    use crate::waiting::{hold, start};
    let Some(fx) = fixture() else { return };
    let command = || {
        let mut command = fx.jdix();
        command.args(["env", "--json", ".#path"]);
        command
    };
    shell(&fx, "path", true, &[]);
    let held = hold(&fx);
    start(command()).waits();
    drop(held);
    let new = shell(&fx, "path", false, &[]).1;
    assert!(new.iter().all(|script| file(script)));
    let _held = hold(&fx);
    start(command()).finish();
}

/// If jdix ends before the new script is in its place, the old one stays usable.
#[test]
fn an_interrupted_change_leaves_the_shell_of_an_earlier_version() {
    let Some(fx) = fixture() else { return };
    let before = shell(&fx, "path", true, &[]);
    let mut command = fx.jdix();
    command
        .args(["env", "--json", ".#path"])
        .env("JDIX_TEST_SHARE_KILL", "staged");
    assert_eq!(command.output().unwrap().status.code(), None);
    for path in [fx.root.join("runtime/store"), fx.cache.clone()] {
        fs::rename(&path, path.with_extension("away")).unwrap();
    }
    assert_eq!(shell(&fx, "path", false, &["--offline"]), before);
}

/// It can't be set up again then, and opens as it is, with a word on what that means.
#[test]
fn a_shell_of_an_earlier_version_opens_without_its_originals() {
    let Some(fx) = fixture() else { return };
    let before = shell(&fx, "path", true, &[]);
    for path in [fx.root.join("runtime/store"), fx.cache.clone()] {
        fs::rename(&path, path.with_extension("away")).unwrap();
    }
    assert_eq!(shell(&fx, "path", false, &["--offline"]), before);
    for options in [&["--offline"][..], &[]] {
        let mut command = fx.jdix();
        command.args(["env", "--json", ".#path"]).args(options);
        let out = command.output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        assert!(err.contains("stays broken"), "{err}");
        assert!(err.contains("R can fail to load packages"), "{err}");
    }
}
