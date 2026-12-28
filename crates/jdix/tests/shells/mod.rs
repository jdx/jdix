//! Development shells from the capture in the sandbox to the open shell.
use crate::shared_files::{Shared, gc};
use crate::support::{Fixture, KEY_NAME, Node, assert_success, publish_with, stderr, stdout};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// `dev` has only signed inputs, and `own` has `one` too. The fixture has no
/// Bash. What stands in for it runs `setup` and prints the records of a
/// capture, with what `setup` leaves in `$more`.
pub(crate) fn fixture(setup: &str) -> Option<Shared> {
    let fx = crate::shared_files::fixture()?;
    let path = fx.flake.join("flake.nix");
    let packages = r#"      bash = mk "bash-1" { inherit sh; };
      bashenv = mk "bashenv-1" { shell = "${bash}/bin/bash"; };
      shellOf = name: extra: derivation ({
        inherit name system tool;
        stdenv = bashenv;
        builder = "${bash}/bin/bash";
        edit = "first";
      } // extra);
      dev = shellOf "dev-1" { };
      own = shellOf "own-1" { inherit one; };
      one = local"#;
    let nix = fs::read_to_string(&path)
        .unwrap()
        .replacen("      one = local", packages, 1)
        .replacen(
            "inherit hello fail ",
            "inherit hello fail bash bashenv dev own ",
            1,
        );
    fs::write(&path, nix).unwrap();
    set_script(&fx, setup);
    fx.publish("bashenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

fn script(sh: &str, setup: &str) -> String {
    format!(
        "#!{sh}/bin/sh\n{setup}\n\
         record() {{ printf 'x\\0%s\\0%s\\0' \"$1\" \"$2\"; }}\n\
         printf 'mise-dev-env-v1\\0'\n\
         record TOOL \"$tool/tool\"; record ONE \"$one\"; record EDIT \"$edit\"\n\
         record NIX_STORE \"$NIX_STORE\"\n${{more-}}\nprintf 'end\\0'\n"
    )
}

/// Publish what stands in for Bash.
fn set_script(fx: &Fixture, setup: &str) {
    let (sh, bash) = (fx.out_path("sh"), fx.out_path("bash"));
    let script = script(&sh, setup);
    let bin = Node::Dir(vec![("bash", Node::File(script.into_bytes(), true))]);
    let tree = Node::Dir(vec![("bin", bin)]);
    publish_with(&fx.cache, &bash, &[&sh], &tree, &fx.trusted, KEY_NAME);
}

fn edit(fx: &Fixture, from: &str, to: &str) {
    let path = fx.flake.join("flake.nix");
    let nix = fs::read_to_string(&path).unwrap();
    assert!(nix.contains(from));
    fs::write(&path, nix.replacen(from, to, 1)).unwrap();
}

fn env(fx: &Fixture) -> Output {
    let out = fx.jdix().args(["env", "--json", ".#dev"]).output().unwrap();
    assert_success(&out);
    out
}

fn value(out: &Output, name: &str) -> String {
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let value = json["variables"][name]["value"].as_str();
    value
        .unwrap_or_else(|| panic!("no {name} in {json}"))
        .into()
}

fn trust(fx: &Fixture) {
    assert_success(&fx.jdix().arg("trust").output().unwrap());
}

/// All commands open what the first one captured, and the hook runs only in
/// those that say so, after a yes.
#[test]
fn every_command_opens_the_captured_shell() {
    let setup = r#"
more() {
    record PATH /usr/bin:/bin
    record HOME "$NIX_BUILD_TOP"
    record PLACE "$NIX_BUILD_TOP/x"
    record STORE "$NIX_STORE"
    record BUILT "$out/share"
    record PYTHONPATH "$tool"
    record shellHook 'echo hook-ran'
}
more=more"#;
    let Some(fx) = fixture(setup) else { return };
    let default = "      devShells.${system}.default = dev;\n      number = 42;";
    edit(&fx, "      number = 42;", default);
    let first = env(&fx);
    let tool = value(&first, "TOOL");
    assert!(Path::new(&tool).starts_with(fx.canonical_root()), "{tool}");
    assert!(Path::new(&tool).is_file(), "{tool}");
    let err = stderr(&first);
    assert!(err.contains("left out PYTHONPATH from the dev"), "{err}");
    // Wherever setup ran.
    assert_eq!(value(&first, "PLACE"), "/build/x");
    let prefixes = fx.prefixes();
    assert_eq!(prefixes.len(), 1);
    let kept = fx.canonical_root().join(prefixes[0].file_name().unwrap());
    // macOS can't show the inputs at another path. There, setup sees them where
    // the shell uses them, below the root.
    let store = value(&first, "STORE");
    if cfg!(target_os = "macos") {
        assert_eq!(Path::new(&store), fx.canonical_root());
    } else {
        assert_eq!(store, "/nix/store");
    }
    // Only the shell itself knows it.
    let json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let kind = &json["variables"]["NIX_STORE"]["type"];
    assert_eq!(kind, "var");
    // Only the inputs stay, not the directory where setup ran.
    let mut left: Vec<_> = fs::read_dir(&kept)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.') && !name.ends_with(".json"))
        .collect();
    left.sort();
    assert_eq!(left, ["r"]);

    let run = |args: &[&str]| {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        let text = stdout(&out);
        assert!(text.contains(&tool), "{args:?}: {text}");
        text
    };
    // `x` has no name for a shell but the default one.
    let x = ["x", "--", "/usr/bin/env"];
    assert!(!run(&["env", ".#dev"]).contains("hook-ran"));
    assert!(!run(&x).contains("hook-ran"));
    let refused = fx
        .jdix()
        .args(["dev", ".#dev", "--", "/usr/bin/env"])
        .output();
    let refused = refused.unwrap();
    assert!(!refused.status.success(), "{}", stderr(&refused));

    trust(&fx);
    let hook = "hook-ran\n";
    for args in [
        &["dev", ".#dev", "--", "/usr/bin/env"][..],
        &["nix", "develop", ".#dev", "-c", "/usr/bin/env"],
    ] {
        let text = run(args);
        assert!(
            text.contains(hook) && text.contains("PYTHONPATH="),
            "{text}"
        );
        assert!(!text.contains("HOME=/build\n"), "{text}");
    }
    assert!(!run(&["dev", "--no-hook", ".#dev", "--", "/usr/bin/env"]).contains(hook));
    assert!(run(&["nix", "print-dev-env", ".#dev"]).contains("shellHook"));
    for format in ["--bash", "--zsh", "--fish", "--json"] {
        run(&["env", format, ".#dev"]);
    }
    assert_eq!(fx.prefixes(), prefixes);
}

/// `env` captures before anybody trusted the project.
#[test]
fn setup_sees_nothing_of_the_user() {
    let setup = r#"
seen=
(read -r x < '@SECRET@') 2>/dev/null && seen="$seen read"
(: > '@SECRET@') 2>/dev/null && seen="$seen changed"
(: > '@FLAKE@/new') 2>/dev/null && seen="$seen wrote"
(: > "$tool/tool") 2>/dev/null && seen="$seen input"
[ "${SECRET+x}" ] && seen="$seen variable"
(: > "$NIX_BUILD_TOP/own") 2>/dev/null || seen="$seen no-directory"
more="record SEEN none$seen""#;
    let Some(fx) = fixture("") else { return };
    let secret = fx.home.join("secret");
    fs::write(&secret, "secret\n").unwrap();
    let flake = fx.flake.canonicalize().unwrap();
    let setup = setup
        .replace("@SECRET@", secret.canonicalize().unwrap().to_str().unwrap())
        .replace("@FLAKE@", flake.to_str().unwrap());
    set_script(&fx, &setup);
    let out = fx
        .jdix()
        .env("SECRET", "x")
        .args(["env", "--json", ".#dev"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(value(&out, "SEEN"), "none");
    assert_eq!(fs::read_to_string(secret).unwrap(), "secret\n");
    assert!(!flake.join("new").exists());
}

/// A process that setup leaves behind has the capture's streams.
#[test]
fn a_process_that_setup_leaves_behind_does_not_hold_up_the_capture() {
    // It lives for as long as its directory. Waiting for it would never end.
    let setup = "(while [ -d \"$NIX_BUILD_TOP\" ]; do :; done) &\nmore=";
    let Some(fx) = fixture(setup) else { return };
    assert_eq!(value(&env(&fx), "EDIT"), "first");
    assert_eq!(fx.prefixes().len(), 1);
}

#[test]
fn a_failed_setup_keeps_nothing() {
    let Some(fx) = fixture("echo broken >&2; exit 7") else {
        return;
    };
    let out = fx.jdix().args(["env", ".#dev"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("broken"), "{}", stderr(&out));
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

/// An open shell keeps its inputs through an edit and a collection, and they
/// go when it ends.
#[test]
fn a_collection_leaves_an_open_shell_alone() {
    let Some(fx) = fixture("") else { return };
    trust(&fx);
    for command in [
        &["dev", ".#dev", "--"][..],
        &["nix", "develop", ".#dev", "-c"],
    ] {
        let tool = value(&env(&fx), "TOOL");
        let good = fs::read_to_string(tool).unwrap();
        let script = "echo open; while read line; do cat \"$TOOL\"; done";
        let mut open: Command = fx.jdix();
        open.args(command).args(["/bin/sh", "-c", script]);
        open.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut open = open.spawn().unwrap();
        let mut stdin = open.stdin.take().unwrap();
        let mut lines = BufReader::new(open.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "open", "{command:?}");
        edit(&fx, "edit = \"first\"", "edit = \"second\"");
        assert_eq!(value(&env(&fx), "EDIT"), "second");
        assert_eq!(fx.prefixes().len(), 2);
        gc(&fx, &[]);
        assert_eq!(fx.prefixes().len(), 1, "{command:?}");
        writeln!(stdin, "go").unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), good.trim(), "{command:?}");
        drop(stdin);
        assert!(open.wait().unwrap().success());
        // The helper that holds the prefix ends soon after the shell.
        for _ in 0..200 {
            gc(&fx, &[]);
            if fx.prefixes().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
        edit(&fx, "edit = \"second\"", "edit = \"first\"");
    }
}

/// A terminal from the internet makes macOS label every file that its programs write,
/// and only a signed app that somebody opened there gets that. This library gives jdix
/// the same answer for everything in the root. The label says nothing about the file,
/// so jdix can't reuse it, but every command works.
#[cfg(target_os = "macos")]
#[test]
fn shells_open_where_macos_labels_every_new_file() {
    const LABEL: &str = r#"
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/xattr.h>
// Only jdix itself: the system's programs are arm64e and can't load this.
__attribute__((constructor)) static void alone(void) { unsetenv("DYLD_INSERT_LIBRARIES"); }
static ssize_t labeled(const char *path, char *names, size_t size, int options) {
  static const char label[] = "com.apple.provenance";
  const char *root = getenv("LABELED_ROOT");
  if (!root || strncmp(path, root, strlen(root))) return listxattr(path, names, size, options);
  if (!size) return sizeof label;
  if (size < sizeof label) return errno = ERANGE, -1;
  memcpy(names, label, sizeof label);
  return sizeof label;
}
__attribute__((used, section("__DATA,__interpose"))) static const void *pair[] = {
  (void *)labeled, (void *)listxattr };
"#;
    let Some(fx) = fixture("") else { return };
    let (source, library) = (fx.base.join("label.c"), fx.base.join("label.dylib"));
    fs::write(&source, LABEL).unwrap();
    let mut cc = Command::new("cc");
    cc.args(["-dynamiclib", "-o"]).arg(&library).arg(&source);
    assert_success(&cc.output().unwrap());
    let labeled = |args: &[&str]| {
        let mut command = fx.jdix();
        command.env("DYLD_INSERT_LIBRARIES", &library);
        command.env("LABELED_ROOT", fx.canonical_root());
        let out = command.args(args).output().unwrap();
        assert_success(&out);
        out
    };
    let shared = fx.canonical_root().join("jdixs");
    let mut tools = Vec::new();
    for shell in [".#dev", ".#own", ".#dev"] {
        let out = labeled(&["-v", "env", "--json", shell]);
        let err = stderr(&out);
        let label = "cannot authenticate macOS provenance for reuse";
        assert!(err.contains(label), "{err}");
        let tool = value(&out, "TOOL");
        assert!(Path::new(&tool).is_file(), "{tool}");
        assert!(!Path::new(&tool).starts_with(&shared), "{tool}");
        // Each has files of its own.
        assert!(!tools.contains(&tool), "{tools:?}");
        tools.push(tool);
        assert_eq!(fx.prefixes().len(), tools.len());
    }
    trust(&fx);
    let open = ["dev", ".#dev", "--", "/usr/bin/env"];
    let develop = ["nix", "develop", ".#dev", "-c", "/usr/bin/env"];
    for args in [&open[..], &develop, &["nix", "print-dev-env", ".#dev"]] {
        assert!(stdout(&labeled(args)).contains("TOOL"), "{args:?}");
    }
    let prefixes = fx.prefixes().len();

    // Without the label, the next shell doesn't take one of those, and is kept.
    let tool = value(&env(&fx), "TOOL");
    assert!(Path::new(&tool).starts_with(&shared), "{tool}");
    assert_eq!(value(&env(&fx), "TOOL"), tool);
    assert_eq!(fx.prefixes().len(), prefixes + 1);
}
