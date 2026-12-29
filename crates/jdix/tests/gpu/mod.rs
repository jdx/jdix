//! `--gpu` end to end, with a Mesa of a few empty files. No test needs a GPU.
use super::inputs::{archive, serve};
use super::support::*;
use super::{keep_capture, keep_dev_shell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NAMES: [&str; 4] = [
    "__EGL_VENDOR_LIBRARY_FILENAMES",
    "GBM_BACKENDS_PATH",
    "VK_ADD_DRIVER_FILES",
    "LD_LIBRARY_PATH",
];

/// NixOS has its own drivers, so jdix supplies none.
fn has_drivers() -> bool {
    Path::new("/run/opengl-driver").exists()
}

fn mesa_tree() -> Node {
    let file = || Node::File(b"{}".to_vec(), false);
    let dir = |name, node| Node::Dir(vec![(name, node)]);
    Node::Dir(vec![
        (
            "lib",
            Node::Dir(vec![
                ("gbm", dir("dri_gbm.so", file())),
                ("libGLX_mesa.so.0", file()),
                ("libgallium-1.so", file()),
            ]),
        ),
        (
            "share",
            Node::Dir(vec![
                ("glvnd", dir("egl_vendor.d", dir("50_mesa.json", file()))),
                ("vulkan", dir("icd.d", dir("test_icd.json", file()))),
            ]),
        ),
    ])
}

/// A flake in the place of nixpkgs: its `hello` prints its environment.
fn pkgs() -> Fixture {
    let fx = Fixture::new();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("    in {", "      mesa = mk \"mesa-@PAD@\" { };\n    in {")
        .replace("@PAD@", &"padded-".repeat(12))
        .replace("inherit hello fail;", "inherit hello fail mesa;");
    fs::write(&path, text).unwrap();
    let env = Node::File(b"#!/bin/sh\nexec /usr/bin/env\n".to_vec(), true);
    let tree = Node::Dir(vec![("bin", Node::Dir(vec![("hello", env)]))]);
    fx.publish("hello", &tree, &fx.trusted);
    fx
}

fn with_mesa() -> Fixture {
    let fx = pkgs();
    fx.publish("mesa", &mesa_tree(), &fx.trusted);
    fx
}

/// Make `dir` a Git repository with its flake committed.
fn commit(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.invalid"],
        &["config", "user.name", "Test"],
        &["config", "commit.gpgsign", "false"],
        &["add", "flake.nix"],
        &["commit", "-q", "-m", "init"],
    ] {
        let status = Command::new("git").current_dir(dir).args(args).status();
        assert!(status.unwrap().success(), "git {args:?} failed");
    }
}

/// A project whose locked `nixpkgs` is the flake of `fx`.
fn project(fx: &Fixture) -> PathBuf {
    commit(&fx.flake);
    let dir = fx.base.join("project");
    fs::create_dir(&dir).unwrap();
    let system = system();
    let text = format!(
        "{{\n  inputs.nixpkgs.url = \"git+file://{}\";\n  outputs = {{ self, nixpkgs }}: {{\n    \
         packages.{system}.default = nixpkgs.packages.{system}.hello;\n    apps.{system}.default = nixpkgs.apps.{system}.hello;\n  }};\n}}\n",
        fx.flake.display()
    );
    fs::write(dir.join("flake.nix"), text).unwrap();
    assert_success(&jdix(fx, &dir, &["lock"]).output().unwrap());
    dir
}

fn jdix(fx: &Fixture, dir: &Path, args: &[&str]) -> Command {
    let mut command = fx.jdix();
    command.current_dir(dir).args(args);
    command
}

/// The values of [NAMES] in the output of `env`.
#[track_caller]
fn values(out: &Output) -> [Option<String>; 4] {
    assert_success(out);
    let text = stdout(out);
    NAMES.map(|name| {
        let mut lines = text.lines().filter_map(|line| line.split_once('='));
        lines
            .find(|(found, _)| *found == name)
            .map(|(_, value)| value.to_owned())
    })
}

/// Check that `values` lead to a Mesa under the root, before anything else.
#[track_caller]
fn assert_mesa(fx: &Fixture, values: &[Option<String>; 4]) {
    let [egl, gbm, vulkan, libraries] = values.each_ref().map(|v| v.as_deref().unwrap());
    let root = fx.canonical_root();
    for (value, file) in [
        (egl, "share/glvnd/egl_vendor.d/50_mesa.json"),
        (gbm, "lib/gbm"),
        (vulkan, "share/vulkan/icd.d/test_icd.json"),
    ] {
        let first = Path::new(value.split(':').next().unwrap());
        assert!(first.starts_with(&root) && first.ends_with(file), "{value}");
        assert!(first.exists(), "{value}");
    }
    let glx = Path::new(libraries.rsplit(':').next().unwrap());
    assert_eq!(fs::read_dir(glx).unwrap().count(), 1);
    assert!(glx.join("libGLX_mesa.so.0").exists());
}

#[test]
fn programs_get_the_mesa_of_their_nixpkgs_on_request() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let dir = project(&fx);
    let none = [None, None, None, None];
    let run = |args: &[&str]| jdix(&fx, &dir, args).output().unwrap();
    assert_eq!(values(&run(&["run"])), none);
    assert_eq!(values(&run(&["x", ".", "--", "hello"])), none);

    assert_mesa(&fx, &values(&run(&["run", "--gpu"])));
    assert_mesa(&fx, &values(&run(&["x", "--gpu", ".", "--", "hello"])));
    // Everything is kept, so the network is no longer needed.
    assert_mesa(&fx, &values(&run(&["--offline", "run", "--gpu"])));

    // The user can ask for it once and for all.
    let mut command = jdix(&fx, &dir, &["run"]);
    assert_mesa(
        &fx,
        &values(&command.env("JDIX_GPU", "true").output().unwrap()),
    );
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "gpu = true\n").unwrap();
    assert_mesa(&fx, &values(&run(&["run"])));
    // The shim behaves as Nix does.
    let shim = fx.shim().current_dir(&dir).arg("run").output().unwrap();
    assert_eq!(values(&shim), none);
}

#[test]
fn values_the_user_set_are_kept() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let out = fx
        .jdix()
        .args(["run", "--gpu", ".#hello"])
        .env("GBM_BACKENDS_PATH", "/mine")
        .env("LD_LIBRARY_PATH", "/a:/b")
        .output()
        .unwrap();
    let [_, gbm, _, libraries] = values(&out);
    assert_eq!(gbm.as_deref(), Some("/mine"));
    assert!(libraries.unwrap().starts_with("/a:/b:/"));
    assert!(
        stderr(&out).contains("--gpu leaves GBM_BACKENDS_PATH as it is"),
        "{}",
        stderr(&out)
    );
}

/// A project chooses its nixpkgs, and so what a Mesa from there contains.
#[test]
fn a_project_cannot_ask_for_mesa() {
    let fx = with_mesa();
    let dir = project(&fx);
    fs::write(dir.join("jdix.toml"), "gpu = true\n").unwrap();
    let out = jdix(&fx, &dir, &["run"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("gpu"), "{}", stderr(&out));
}

#[test]
fn a_program_does_not_start_without_the_mesa_it_asked_for() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let refused = |out: Output, message: &str| {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(stdout(&out), "");
        assert!(stderr(&out).contains(message), "{}", stderr(&out));
    };
    // Mesa is in no cache. It is not built instead.
    let fx = pkgs();
    let dir = project(&fx);
    let run = |args: &[&str]| jdix(&fx, &dir, args).output().unwrap();
    let out = run(&["run", "--gpu"]);
    assert!(!stderr(&out).contains("--no-build"), "{}", stderr(&out));
    assert!(stderr(&out).contains("or leave out --gpu"));
    refused(out, "none of your binary caches has '/nix/store/");
    refused(
        run(&["--offline", "run", "--gpu"]),
        "has not been downloaded yet",
    );

    // The advice also works if the user's settings turn it on.
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "gpu = true\n").unwrap();
    refused(run(&["run"]), "or set JDIX_GPU=false and leave out --gpu");
    let mut without = jdix(&fx, &dir, &["run"]);
    assert_success(&without.env("JDIX_GPU", "false").output().unwrap());

    // An override replaces the nixpkgs that Mesa comes from.
    let fx = with_mesa();
    let dir = project(&fx);
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    let text = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let text = text.replace("inherit hello fail mesa;", "inherit hello fail;");
    fs::write(other.join("flake.nix"), text).unwrap();
    commit(&other);
    let other = format!("git+file://{}", other.display());
    let args = ["run", "--gpu", "--override-input", "nixpkgs", &other];
    let out = jdix(&fx, &dir, &args).output().unwrap();
    // Not where the flake that jdix makes for it is.
    assert!(!stderr(&out).contains("flake.nix"), "{}", stderr(&out));
    let says = format!(
        "--gpu could not get Mesa from the program's nixpkgs: it has no package 'mesa' for {}. \
         To run the program without Mesa, leave out --gpu",
        system()
    );
    refused(out, &says);

    // A flake that has neither an input `nixpkgs` nor a `mesa`.
    let fx = Fixture::cached();
    refused(
        fx.jdix()
            .args(["run", "--gpu", ".#hello"])
            .output()
            .unwrap(),
        "error: --gpu takes Mesa from the program's nixpkgs, but the flake has no input named \
         'nixpkgs' and no package 'mesa'. To run the program without Mesa, leave out --gpu\n",
    );
}

/// The nixpkgs of a flake can have any name. Following the advice gives the program Mesa.
#[test]
fn a_nixpkgs_with_another_name_can_be_followed() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let dir = project(&fx);
    let path = dir.join("flake.nix");
    let write = |text: &str| {
        fs::write(&path, text).unwrap();
        fs::remove_file(dir.join("flake.lock")).unwrap();
        assert_success(&jdix(&fx, &dir, &["lock"]).output().unwrap());
    };
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replace("nixpkgs", "unstable");
    write(&text);
    for args in [&["run", "--gpu"][..], &["x", "--gpu", ".", "--", "hello"]] {
        let out = jdix(&fx, &dir, args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(stdout(&out), "");
        assert_eq!(
            stderr(&out),
            "error: --gpu takes Mesa from the program's nixpkgs, but the flake has no input \
             named 'nixpkgs' and no package 'mesa'. If its nixpkgs is an input with another \
             name, add 'inputs.nixpkgs.follows = \"NAME\";' with that name to flake.nix, let \
             its outputs function accept 'nixpkgs' or '...', and run 'jdix lock'. To run the \
             program without Mesa, leave out --gpu\n"
        );
    }

    let follows = "  inputs.nixpkgs.follows = \"unstable\";\n  outputs = { self, unstable, ... }";
    write(&text.replace("  outputs = { self, unstable }", follows));
    let out = jdix(&fx, &dir, &["run", "--gpu"]).output().unwrap();
    assert_mesa(&fx, &values(&out));
}

/// Nobody can change a downloaded flake, and a store path has no flake.
#[test]
fn a_program_without_a_known_nixpkgs_can_run_without_mesa() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let ca = fx.base.join("ca.pem");
    let system = system();
    let pkgs = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let flake = format!(
        "{{\n  inputs.unstable.url = \"https://src.example/pkgs.tar.gz\";\n  \
         outputs = {{ self, unstable }}: {{\n    \
         packages.{system}.hello = unstable.packages.{system}.hello;\n  }};\n}}\n"
    );
    let pkgs = archive(&[("flake.nix", &pkgs)]);
    let own = fx.base.join("own");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("flake.nix"), &flake).unwrap();
    let proxy = serve(BTreeMap::from([("/pkgs.tar.gz", pkgs.clone())]), &ca);
    let online = |proxy: &str, args: &[&str]| {
        let mut command = jdix(&fx, &own, args);
        command
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", proxy)
            .output()
            .unwrap()
    };
    assert_success(&online(&proxy, &["lock"]));
    let lock = fs::read_to_string(own.join("flake.lock")).unwrap();
    let tool = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
    let files = BTreeMap::from([("/pkgs.tar.gz", pkgs), ("/tool.tar.gz", tool)]);
    let proxy = serve(files, &ca);

    let tool = "https://src.example/tool.tar.gz#hello";
    let out = online(&proxy, &["x", "--gpu", tool, "--", "hello"]);
    assert_eq!(out.status.code(), Some(1));
    let says = "error: --gpu takes Mesa from the program's nixpkgs, but the flake has no input \
                named 'nixpkgs'. To run the program without Mesa, leave out --gpu\n";
    assert!(stderr(&out).ends_with(says), "{}", stderr(&out));

    let out = online(&proxy, &["nix", "path-info", tool]);
    assert_success(&out);
    let path = stdout(&out).trim().to_owned();
    let out = online(&proxy, &["x", "--gpu", &path, "--", "hello"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "error: --gpu takes Mesa from the program's nixpkgs, which a store path does not name. \
         Name the program by its flake, or leave out --gpu\n"
    );
}

#[test]
fn a_dev_shell_keeps_its_own_values_before_mesa() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    keep_dev_shell(&fx, None);
    let env = ["--", "/usr/bin/env"];
    let dev = |args: &[&str]| fx.jdix().args([args, &env].concat()).output().unwrap();
    let [egl, gbm, vulkan, _] = values(&dev(&["dev"]));
    assert_eq!([egl, gbm, vulkan], [None, None, None]);
    assert_mesa(&fx, &values(&dev(&["dev", "--gpu"])));
    assert_mesa(&fx, &values(&dev(&["x", "--gpu"])));

    let drv = fx.eval_raw(&format!(".#devShells.{}.default.drvPath", system()));
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    let variables = serde_json::json!({
        "LD_LIBRARY_PATH": exported("/s/lib"),
        "GBM_BACKENDS_PATH": exported("/s/gbm"),
    });
    keep_capture(&fx, &drv, variables);
    let out = dev(&["dev", "--gpu"]);
    let [_, gbm, _, libraries] = values(&out);
    assert_eq!(gbm.as_deref(), Some("/s/gbm"));
    let libraries = libraries.unwrap();
    assert!(libraries.starts_with("/s/lib:/"), "{libraries}");
    assert!(stderr(&out).contains("--gpu leaves GBM_BACKENDS_PATH as it is"));

    // Without a yes to the project, its drivers do not take Mesa's place.
    let out = dev(&["x", "--gpu"]);
    assert_mesa(&fx, &values(&out));
    assert!(!stdout(&out).contains("/s/"), "{}", stdout(&out));
    assert!(stderr(&out).contains("left out GBM_BACKENDS_PATH"));
    let [_, gbm, _, libraries] = values(&dev(&["x"]));
    assert_eq!([gbm, libraries], [None, None]);

    // What other tools apply on their own never has them.
    let out = fx
        .jdix()
        .args(["env", "--json"])
        .env("JDIX_GPU", "true")
        .output()
        .unwrap();
    assert_success(&out);
    for name in ["__EGL_VENDOR_LIBRARY_FILENAMES", "VK_ADD_DRIVER_FILES"] {
        assert!(!stdout(&out).contains(name));
    }
}

/// A project's lock chooses Mesa, so strict trust asks about it like about the
/// project's own programs.
#[test]
fn strict_trust_covers_the_mesa_of_a_project() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let dir = project(&fx);
    let strict = |args: &[&str]| {
        let mut command = jdix(&fx, &dir, args);
        command.env("JDIX_STRICT_TRUST", "1");
        command
    };
    let refused = |args: &[&str]| {
        let out = strict(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
        assert_eq!(stdout(&out), "");
        let err = stderr(&out);
        assert!(err.contains("strict trust is on"), "{err}");
        err.lines().last().unwrap().trim().to_owned()
    };
    let allow = |printed: &str| {
        let line = format!(
            "jdix() {{ '{}' \"$@\"; }}; {printed}",
            env!("CARGO_BIN_EXE_jdix")
        );
        let mut sh = fx.command("sh");
        sh.current_dir(&dir).args(["-c", &line]);
        assert_success(&sh.env("JDIX_STRICT_TRUST", "1").output().unwrap());
    };

    let args = ["x", "--gpu", ".", "--", "/usr/bin/env"];
    let program = refused(&args);
    assert!(!program.contains("mesa"), "{program}");
    allow(&program);
    assert_success(&strict(&["x", ".", "--", "true"]).output().unwrap());
    let mesa = refused(&args);
    assert!(mesa.contains(".mesa --digest "), "{mesa}");
    allow(&mesa);
    assert_mesa(&fx, &values(&strict(&args).output().unwrap()));

    // It is about local projects only.
    let fx = with_mesa();
    let ca = fx.base.join("ca.pem");
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let files = BTreeMap::from([("/pkgs.tar.gz", archive(&[("flake.nix", &flake)]))]);
    let proxy = serve(files, &ca);
    let mut command = fx.jdix();
    command
        .args(["x", "--gpu", "https://src.example/pkgs.tar.gz#hello"])
        .args(["--", "/usr/bin/env"])
        .env("SSL_CERT_FILE", &ca)
        .env("https_proxy", &proxy)
        .env("JDIX_STRICT_TRUST", "1");
    assert_mesa(&fx, &values(&command.output().unwrap()));
}

/// The Mesa comes from the lock that the program's flake has been evaluated with.
#[test]
fn a_replaced_nixpkgs_is_named_once() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let dir = project(&fx);
    let other = fx.base.join("other");
    let copied = Command::new("cp")
        .arg("-r")
        .args([&fx.flake, &other])
        .status();
    assert!(copied.unwrap().success());
    let url = format!("git+file://{}", other.display());
    let lock = ["lock", "--override-input", "nixpkgs", &url];
    assert_success(&jdix(&fx, &dir, &lock).output().unwrap());
    let out = jdix(&fx, &dir, &["run", "--gpu"]).output().unwrap();
    assert_mesa(&fx, &values(&out));
    let log = stderr(&out);
    assert_eq!(log.matches("is locked to '").count(), 1, "{log}");
    let line = format!(
        "input 'nixpkgs' of 'path:{}' is locked to '{url}",
        dir.display()
    );
    assert!(log.contains(&line), "{log}");
}

/// Mesa is evaluated with a lock made from the project's. Nothing shows a separate pin in
/// that one, so it is refused.
#[test]
fn mesa_does_not_use_a_separate_pin() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let repo = |name: &str, text: &str| {
        let dir = fx.base.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("flake.nix"), text).unwrap();
        commit(&dir);
    };
    let url = |name: &str| format!("git+file://{}", fx.base.join(name).display());
    for lib in ["old", "new"] {
        repo(lib, "{ outputs = _: { }; }");
    }
    repo(
        "overlay",
        &format!(
            "{{ inputs.lib.url = \"{}\"; outputs = _: {{ }}; }}",
            url("old")
        ),
    );
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let inputs = format!(
        "{{\n  inputs.lib.url = \"{}\";\n  inputs.overlay = {{ url = \"{}\"; inputs.lib.follows = \"lib\"; }};\n",
        url("new"),
        url("overlay")
    );
    let text = text
        .replacen("{\n", &inputs, 1)
        .replacen("{ self }:", "{ self, ... }:", 1);
    fs::write(&path, text).unwrap();
    let dir = project(&fx);

    // The pin that `overlay` itself has, as a removed override leaves it.
    let lock_of = |dir: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(dir.join("flake.lock")).unwrap()).unwrap()
    };
    let overlay = fx.base.join("overlay");
    assert_success(&jdix(&fx, &overlay, &["lock"]).output().unwrap());
    let mut lock = lock_of(&dir);
    lock["nodes"]["separate"] = lock_of(&overlay)["nodes"]["lib"].clone();
    lock["nodes"]["overlay"]["inputs"]["lib"] = "separate".into();
    fs::write(dir.join("flake.lock"), lock.to_string()).unwrap();
    let out = jdix(&fx, &dir, &["run"]).output().unwrap();
    assert_success(&out);
    let warning = "has it follow 'nixpkgs/lib'";
    assert_eq!(stderr(&out).matches(warning).count(), 1, "{}", stderr(&out));

    let out = jdix(&fx, &dir, &["run", "--gpu"]).output().unwrap();
    assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
    let log = stderr(&out);
    assert_eq!(log.matches(warning).count(), 1, "{log}");
    let refused = "--gpu could not get Mesa from the program's nixpkgs: ";
    let line = log.lines().find(|line| line.contains(refused));
    let line = line.unwrap_or_else(|| panic!("{log}"));
    assert!(line.contains("has follows \"nixpkgs/lib\""), "{log}");
}

/// A commit of a flake with this text, next to the project.
fn repo(fx: &Fixture, name: &str, text: &str) {
    let dir = fx.base.join(name);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("flake.nix"), text).unwrap();
    commit(&dir);
}

fn url(fx: &Fixture, name: &str) -> String {
    format!("git+file://{}", fx.base.join(name).display())
}

/// `lib` and `other`, and `overlay`, which declares `lib`.
fn with_overlay() -> Fixture {
    let fx = with_mesa();
    for lib in ["lib", "other"] {
        repo(&fx, lib, "{ outputs = _: { }; }");
    }
    let text = format!(
        "{{ inputs.lib.url = \"{}\"; outputs = _: {{ }}; }}",
        url(&fx, "lib")
    );
    repo(&fx, "overlay", &text);
    fx
}

/// Give the flake in the place of nixpkgs these inputs.
fn add_inputs(fx: &Fixture, inputs: &str) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen("{\n", &format!("{{\n{inputs}\n"), 1)
        .replacen("{ self }:", "{ self, ... }:", 1);
    fs::write(&path, text).unwrap();
}

/// [project] with more inputs of its own.
fn project_with(fx: &Fixture, inputs: &str) -> PathBuf {
    let dir = project(fx);
    let path = dir.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen("{\n", &format!("{{\n{inputs}\n"), 1)
        .replacen("{ self, nixpkgs }:", "{ self, nixpkgs, ... }:", 1);
    fs::write(&path, text).unwrap();
    assert_success(&jdix(fx, &dir, &["lock"]).output().unwrap());
    dir
}

#[track_caller]
fn assert_run(fx: &Fixture, dir: &Path) {
    assert_success(&jdix(fx, dir, &["run"]).output().unwrap());
    let out = jdix(fx, dir, &["run", "--gpu"]).output().unwrap();
    assert_mesa(fx, &values(&out));
}

#[test]
fn a_nixpkgs_can_have_its_inputs_follow_each_other() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    // `overlay` declares the same source as what it follows, or another one.
    for lib in ["lib", "other"] {
        let fx = with_overlay();
        let inputs = format!(
            r#"inputs.lib.url = "{}"; inputs.overlay = {{ url = "{}"; inputs.lib.follows = "lib"; }};"#,
            url(&fx, lib),
            url(&fx, "overlay")
        );
        add_inputs(&fx, &inputs);
        let dir = project(&fx);
        assert_run(&fx, &dir);
    }
}

#[test]
fn a_nixpkgs_below_another_input_can_have_nested_follows() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_overlay();
    let (lib, other, overlay) = (url(&fx, "lib"), url(&fx, "other"), url(&fx, "overlay"));
    // `inner` follows an input of `mid`, and `outer` one of nixpkgs, which follows another.
    let text = format!(
        r#"{{
  inputs.lib.url = "{lib}";
  inputs.inner = {{ url = "{overlay}"; inputs.lib.follows = "lib"; }};
  inputs.outer.url = "{overlay}";
  outputs = _: {{ }};
}}"#
    );
    repo(&fx, "mid", &text);
    let inputs = format!(
        r#"inputs.lib.url = "{other}"; inputs.same.follows = "lib";
  inputs.mid = {{ url = "{}"; inputs.outer.inputs.lib.follows = "same"; }};"#,
        url(&fx, "mid")
    );
    add_inputs(&fx, &inputs);
    let dir = project(&fx);
    assert_run(&fx, &dir);

    let unstable = format!(
        "{{ inputs.pkgs.url = \"git+file://{}\"; outputs = _: {{ }}; }}",
        fx.flake.display()
    );
    repo(&fx, "unstable", &unstable);
    let path = dir.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let pkgs = format!("nixpkgs.url = \"git+file://{}\";", fx.flake.display());
    assert!(text.contains(&pkgs));
    let follows = format!(
        "nixpkgs.follows = \"unstable/pkgs\"; inputs.unstable.url = \"{}\";",
        url(&fx, "unstable")
    );
    let text = text.replace(&pkgs, &follows);
    let text = text.replacen("{ self, nixpkgs }:", "{ self, nixpkgs, ... }:", 1);
    fs::write(&path, text).unwrap();
    assert_success(&jdix(&fx, &dir, &["lock"]).output().unwrap());
    assert_run(&fx, &dir);
}

/// The lock for Mesa has no input of the project but nixpkgs.
#[test]
fn an_input_of_nixpkgs_that_follows_one_of_the_project_must_be_what_it_declares() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let one = r#"inputs.nixpkgs.inputs.lib.follows = "mine";"#;
    let two = format!(r#"{one} inputs.nixpkgs.inputs.overlay.inputs.lib.follows = "mine";"#);
    let project = |mine: &str, follows: &str| {
        let fx = with_overlay();
        let inputs = format!(
            r#"inputs.lib.url = "{}"; inputs.overlay.url = "{}";"#,
            url(&fx, "lib"),
            url(&fx, "overlay")
        );
        add_inputs(&fx, &inputs);
        let mine = format!("inputs.mine.url = \"{}\"; {follows}", url(&fx, mine));
        let dir = project_with(&fx, &mine);
        (fx, dir)
    };
    for follows in [one, &two] {
        let (fx, dir) = project("lib", follows);
        assert_run(&fx, &dir);

        let (fx, dir) = project("other", follows);
        assert_success(&jdix(&fx, &dir, &["run"]).output().unwrap());
        let out = jdix(&fx, &dir, &["run", "--gpu"]).output().unwrap();
        assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
        let log = stderr(&out);
        let says = "the project has 'nixpkgs/lib' follow 'mine'";
        assert!(log.contains(says), "{log}");
        assert!(log.contains("without Mesa, leave out --gpu"), "{log}");
        // Not how to update the flake in the cache.
        assert!(!log.contains("run: jdix"), "{log}");
    }

    // Nor does it have what the project sets for inputs further down.
    let inside = r#"inputs.nixpkgs.inputs.overlay.inputs.lib.follows = "nixpkgs/lib";"#;
    let (fx, dir) = project("lib", inside);
    assert_success(&jdix(&fx, &dir, &["run"]).output().unwrap());
    let out = jdix(&fx, &dir, &["run", "--gpu"]).output().unwrap();
    assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
    let log = stderr(&out);
    let says = "but flake.lock has follows \"nixpkgs/lib\"";
    assert!(log.contains(says), "{log}");
}

/// `program` with a `/usr` of its own, which `add` can add to. Only Bubblewrap can do that
/// without root.
fn bwrap(fx: &Fixture, program: &str, add: impl Fn(&mut Command)) -> Command {
    let mut command = fx.command("/usr/bin/bwrap");
    command.args(["--unshare-user", "--proc", "/proc", "--dev", "/dev"]);
    command.args(["--dir", "/usr"]);
    for dir in [
        "/usr/bin",
        "/usr/lib",
        "/usr/lib64",
        "/etc",
        "/bin",
        "/lib",
        "/lib64",
    ] {
        command.args(["--ro-bind-try", dir, dir]);
    }
    let binary = Path::new(env!("CARGO_BIN_EXE_jdix"));
    command.arg("--ro-bind").args([binary, binary]);
    command.arg("--bind").args([&fx.base, &fx.base]);
    add(&mut command);
    command.args(["--", program]);
    command
}

/// Whether Bubblewrap can start a program here.
fn starts(mut command: Command) -> bool {
    let started = command.output();
    let works = started.as_ref().is_ok_and(|out| out.status.success());
    if !works {
        crate::support::skipped(&format!("no Bubblewrap: {started:?}"));
    }
    works
}

/// A package can have a link to the host's `/usr/lib64`, and its Mesa another one to that.
#[test]
fn a_driver_directory_that_leads_to_the_host_is_refused() {
    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = pkgs();
    let Node::Dir(mut tree) = mesa_tree() else {
        unreachable!()
    };
    let Node::Dir(lib) = &mut tree[0].1 else {
        unreachable!()
    };
    lib[0] = ("gbm", Node::Link("../lib64"));
    tree.insert(1, ("lib64", Node::Link("/usr/lib64")));
    fx.publish("mesa", &Node::Dir(tree), &fx.trusted);
    let mut jdix = fx.jdix();
    if !Path::new("/usr/lib64").is_dir() {
        // As on Ubuntu for ARM.
        let own = |program: &str| {
            bwrap(&fx, program, |command| {
                command.args(["--dir", "/usr/lib64"]);
            })
        };
        if !starts(own("/usr/bin/env")) {
            return;
        }
        jdix = own(env!("CARGO_BIN_EXE_jdix"));
    }
    let out = jdix.args(["run", "--gpu", ".#hello"]).output();
    let out = out.unwrap();
    assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
    let log = stderr(&out);
    let says = "/lib/gbm' leads to '/usr/lib";
    assert!(log.contains(says), "{log}");
}

/// The store itself can be below the host's libraries.
#[test]
#[cfg(target_os = "linux")]
fn a_store_below_the_hosts_libraries_has_its_own_mesa() {
    use std::os::unix::fs::PermissionsExt;

    if has_drivers() {
        crate::support::skipped("this system has its own drivers");
        return;
    }
    let fx = with_mesa();
    let store = fx.base.join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    let own = |program: &str| {
        let mut command = bwrap(&fx, program, |command| {
            command.arg("--bind").arg(&store).arg("/usr/lib32");
        });
        command.env("JDIX_ROOT", "/usr/lib32/jdix");
        command
    };
    if !starts(own("/usr/bin/env")) {
        return;
    }
    let out = own(env!("CARGO_BIN_EXE_jdix"))
        .args(["run", "--gpu", ".#hello"])
        .output()
        .unwrap();
    let [_, gbm, _, libraries] = values(&out);
    let gbm = gbm.unwrap();
    assert!(gbm.starts_with("/usr/lib32/jdix/"), "{gbm}");
    assert!(libraries.is_some());
}
