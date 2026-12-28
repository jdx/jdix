//! A lock that disagrees with a flake.nix. Each command that a message names is
//! run as it stands there, and the flake then evaluates.
use super::*;
use serde_json::{Value, json};

const HOST: &str = "https://src.example";
const NIXPKGS: &str = "github:NixOS/nixpkgs/1111111111111111111111111111111111111111";
/// The value of `leaf` and that of `nixpkgs`.
const BOTH: &str = r#""${inputs.leaf.v} ${inputs.nixpkgs.v}""#;

struct Project {
    fx: Fixture,
    ca: PathBuf,
    proxy: String,
}

/// A flake whose `v` is that of `value`, an input or a quoted text.
fn flake(inputs: &str, value: &str) -> String {
    let value = match value.starts_with('"') {
        true => value.to_owned(),
        false => format!("inputs.{value}.v"),
    };
    format!("{{ {inputs} outputs = inputs: {{ v = {value}; }}; }}")
}

/// `flake` with an input `nixpkgs` that only the arguments of `outputs` name.
fn with_argument(flake: &str) -> String {
    flake.replace("= inputs:", "= inputs@{ nixpkgs, ... }:")
}

fn input(path: &str, url: &str) -> String {
    let path = path.replace('/', ".inputs.");
    format!(r#"inputs.{path}.url = "{HOST}/{url}.tar.gz"; "#)
}

fn follows(path: &str, target: &str) -> String {
    let path = path.replace('/', ".inputs.");
    format!(r#"inputs.{path}.follows = "{target}"; "#)
}

impl Project {
    /// The leaves `a` and `b`; `mid`, with the input `leaf`; `dep`, with the
    /// input `x`; `app`, which gives its own `x` to `dep`; and `top` above both.
    fn new() -> Self {
        let fx = Fixture::new();
        let ca = fx.base.join("ca.pem");
        let app = input("x", "b") + &input("dep", "dep") + &follows("dep/x", "x");
        let top = input("mid", "mid") + &input("app", "app") + &input("app/x", "a");
        let files = [
            ("/a.tar.gz", flake("", r#""a""#)),
            ("/b.tar.gz", flake("", r#""b""#)),
            ("/mid.tar.gz", flake(&input("leaf", "a"), "leaf")),
            ("/dep.tar.gz", flake(&input("x", "a"), "x")),
            ("/app.tar.gz", flake(&app, "dep")),
            ("/top.tar.gz", flake(&top, "app")),
            (
                "/arg.tar.gz",
                with_argument(&flake(&input("leaf", "a"), BOTH)),
            ),
        ];
        let files = files.into_iter().map(|(name, text)| (name, tarball(&text)));
        let mut files: BTreeMap<_, _> = files.map(|(k, v)| (k.to_owned(), v)).collect();
        let nixpkgs = NIXPKGS
            .replace("github:", "/")
            .replace("pkgs/", "pkgs/archive/");
        let source = tarball(&flake("", r#""nixpkgs""#));
        files.insert(format!("{nixpkgs}.tar.gz"), source);
        let (proxy, _) = serve_as(&["src.example", "github.com"], files, &ca);
        Self { fx, ca, proxy }
    }

    fn jdix(&self, dir: &Path, args: &[&str]) -> Output {
        run(self
            .fx
            .jdix()
            .current_dir(dir)
            .env("SSL_CERT_FILE", &self.ca)
            .env("https_proxy", &self.proxy)
            .args(args))
    }

    fn write(&self, inputs: &str, value: &str) {
        fs::write(self.fx.flake.join("flake.nix"), flake(inputs, value)).unwrap();
    }

    fn lock(&self) {
        let _ = fs::remove_file(self.fx.flake.join("flake.lock"));
        assert_success(&self.jdix(&self.fx.flake, &["lock"]));
    }

    fn edit(&self, change: impl FnOnce(&mut Value)) {
        let path = self.fx.flake.join("flake.lock");
        let mut lock: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        change(&mut lock["nodes"]);
        fs::write(path, lock.to_string()).unwrap();
    }

    fn error(&self) -> String {
        let out = self.jdix(&self.fx.flake, &["eval", "--raw", ".#v"]);
        assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
        stderr(&out)
    }

    /// The error names `command`, which makes `v` evaluate to `value`.
    fn repaired(&self, says: &str, command: &str, value: &str) {
        let error = self.error();
        assert!(error.contains(&says.replace("HOST", HOST)), "{error}");
        let (_, named) = error.split_once(", run: jdix ").expect(&error);
        assert_eq!(named.trim_end(), command, "{error}");
        let args: Vec<&str> = named.split_whitespace().collect();
        assert_success(&self.jdix(&self.fx.flake, &args));
        let out = self.jdix(&self.fx.flake, &["eval", "--raw", ".#v"]);
        assert_success(&out);
        assert_eq!(stdout(&out), value, "{says}");
    }
}

#[test]
fn a_command_repairs_the_lock_of_an_input_of_the_root() {
    let project = Project::new();
    let leaf = |url| input("leaf", url);

    project.write(&leaf("a"), "leaf");
    project.lock();
    project.write(&leaf("b"), "leaf");
    project.repaired(
        r#"input "leaf" does not match its lock declaration: flake.nix has "HOST/b.tar.gz", but flake.lock has "HOST/a.tar.gz""#,
        "lock",
        "b",
    );

    // Neither flake.lock nor flake.nix alone has an input.
    project.write(&(leaf("b") + &input("more", "a")), "more");
    project.repaired(
        r#"flake.nix has "HOST/a.tar.gz", but flake.lock does not have it"#,
        "lock",
        "a",
    );
    project.write(&leaf("b"), "leaf");
    project.repaired(
        r#"flake.nix does not declare it, but flake.lock has "HOST/a.tar.gz""#,
        "lock",
        "b",
    );
    fs::remove_file(project.fx.flake.join("flake.lock")).unwrap();
    project.repaired("flake.lock does not have it", "lock", "b");

    let mid = input("mid", "mid") + &input("own", "b");
    project.write(&mid, "mid");
    project.lock();
    project.write(&(mid.clone() + &follows("mid/leaf", "own")), "mid");
    project.repaired(
        r#"input "mid/leaf" does not match its lock declaration: flake.nix has follows "own", but flake.lock has "HOST/a.tar.gz""#,
        "lock",
        "b",
    );
    project.write(&(mid + &input("mid/leaf", "a")), "mid");
    project.repaired(
        r#"flake.nix has "HOST/a.tar.gz", but flake.lock has follows "own""#,
        "lock",
        "a",
    );
}

/// Most flakes name their inputs as the arguments of `outputs`, which a lock without
/// them can't fill either.
#[test]
fn a_command_repairs_a_lock_that_lacks_arguments() {
    let project = Project::new();
    let write = |inputs: &str, arguments: &str, value: &str| {
        let text = flake(inputs, "\"\"").replace("= inputs:", &format!("= {{ {arguments} }}:"));
        let text = text.replace("v = \"\"", &format!("v = {value}.v"));
        fs::write(project.fx.flake.join("flake.nix"), text).unwrap();
    };
    let (leaf, more) = (input("leaf", "a"), input("more", "b"));
    let missing = r#"flake.nix has "HOST/a.tar.gz", but flake.lock does not have it"#;

    // No lock at all.
    write(&leaf, "self, leaf", "leaf");
    for args in [
        &["build"][..],
        &["run"],
        &["env"],
        &["dev"],
        &["ls"],
        &["nix", "build"],
    ] {
        let error = stderr(&project.jdix(&project.fx.flake, args));
        assert!(error.contains(", run: jdix lock\n"), "{args:?}: {error}");
    }
    project.repaired(missing, "lock", "a");
    fs::remove_file(project.fx.flake.join("flake.lock")).unwrap();
    write(&leaf, "leaf, ...", "leaf");
    project.repaired(missing, "lock", "a");

    // An input that is new, and then one that is gone.
    let both = leaf.clone() + &more;
    write(&both, "self, leaf, more", "more");
    project.repaired(
        r#"flake.nix has "HOST/b.tar.gz", but flake.lock does not have it"#,
        "lock",
        "b",
    );
    write(&leaf, "self, leaf", "leaf");
    project.repaired(
        r#"flake.nix does not declare it, but flake.lock has "HOST/b.tar.gz""#,
        "lock",
        "a",
    );

    // A new lock does not help with a name that needs a registry.
    write(&leaf, "self, leaf, other", "leaf");
    let error = project.error();
    assert!(error.contains("implicit flake inputs"), "{error}");
    assert!(!error.contains("jdix lock"), "{error}");
}

/// Nix 2.36.0 evaluates all of these with what the lock has.
#[test]
fn a_command_repairs_the_lock_of_an_input_of_an_input() {
    let project = Project::new();

    // An override that the root no longer has.
    project.write(&(input("mid", "mid") + &input("mid/leaf", "b")), "mid");
    project.lock();
    project.write(&input("mid", "mid"), "mid");
    let says = r#"input "mid/leaf" does not match its lock declaration: the flake.nix of "mid" has "HOST/a.tar.gz", but flake.lock has "HOST/b.tar.gz""#;
    project.repaired(says, "update mid", "a");

    // Without a `follows` of the root, `mid` can stay as it is.
    let own = input("mid", "mid") + &input("own", "b");
    project.write(&(own.clone() + &follows("mid/leaf", "own")), "mid");
    project.lock();
    project.write(&own, "mid");
    let says = r#"the flake.nix of "mid" has "HOST/a.tar.gz", but flake.lock has follows "own""#;
    project.repaired(says, "lock", "a");

    // An input that no longer follows another one.
    project.write(&input("app", "app"), "app");
    project.lock();
    let lost = |nodes: &mut Value, source: &str| {
        let source = &nodes[source];
        nodes["other"] = json!({"locked": source["locked"], "original": source["original"]});
        nodes["dep"]["inputs"]["x"] = json!("other");
    };
    project.edit(|nodes| lost(nodes, "x"));
    let says = r#"input "app/dep/x" does not match its lock declaration: the flake.nix of "app" has follows "app/x", but flake.lock has "HOST/b.tar.gz""#;
    project.repaired(says, "update app", "b");

    project.edit(|nodes| {
        nodes["app"]["inputs"].as_object_mut().unwrap().remove("x");
        nodes["dep"]["inputs"]["x"] = json!(["app", "dep"]);
        nodes.as_object_mut().unwrap().remove("x");
    });
    project.repaired(
        r#"the flake.nix of "app" has "HOST/b.tar.gz", but flake.lock does not have it"#,
        "update app",
        "b",
    );

    // The update keeps what the flakes above override: `top` gives `a` to `app`.
    project.write(&input("top", "top"), "top");
    project.lock();
    project.edit(|nodes| lost(nodes, "mid"));
    project.repaired(
        r#"the flake.nix of "top/app" has follows "top/app/x""#,
        "update top/app",
        "a",
    );
}

/// Only the arguments of `outputs` name `nixpkgs`. jdix keeps the entry that Nix wrote.
#[test]
fn a_command_keeps_an_input_that_only_an_argument_names() {
    let project = Project::new();
    let nixpkgs = |path: &str| {
        let path = path.replace('/', ".inputs.");
        format!(r#"inputs.{path}.url = "{NIXPKGS}"; "#)
    };
    let named = |nodes: &mut Value| {
        nodes["nixpkgs"]["original"] = json!({"type": "indirect", "id": "nixpkgs"});
    };
    let write = |inputs: &str| {
        let text = with_argument(&flake(inputs, BOTH));
        fs::write(project.fx.flake.join("flake.nix"), text).unwrap();
    };
    write(&(input("leaf", "a") + &nixpkgs("nixpkgs")));
    project.lock();
    project.edit(named);
    write(&input("leaf", "b"));
    project.repaired(
        r#"flake.nix has "HOST/b.tar.gz", but flake.lock has "HOST/a.tar.gz""#,
        "lock",
        "b nixpkgs",
    );
    // The lock has an input that flake.nix does not declare.
    write(&(input("leaf", "b") + &input("more", "a")));
    assert_success(&project.jdix(&project.fx.flake, &["lock"]));
    write(&input("leaf", "b"));
    project.repaired(
        r#"flake.nix does not declare it, but flake.lock has "HOST/a.tar.gz""#,
        "lock",
        "b nixpkgs",
    );

    // Below an input.
    let arg = input("arg", "arg");
    project.write(
        &(arg.clone() + &nixpkgs("arg/nixpkgs") + &input("arg/leaf", "b")),
        "arg",
    );
    project.lock();
    project.edit(named);
    project.write(&arg, "arg");
    let says = r#"the flake.nix of "arg" has "HOST/a.tar.gz", but flake.lock has "HOST/b.tar.gz""#;
    project.repaired(says, "update arg", "a nixpkgs");

    // An override of the root gives it a source.
    for source in [
        nixpkgs("own") + &follows("arg/nixpkgs", "own"),
        nixpkgs("arg/nixpkgs"),
    ] {
        project.write(&(arg.clone() + &source + &input("arg/leaf", "b")), "arg");
        project.lock();
        project.write(&(arg.clone() + &source), "arg");
        project.repaired(says, "update arg", "a nixpkgs");
    }
    // Without the override, that entry is not one of a registry.
    project.write(&arg, "arg");
    let error = project.error();
    let says = r#"input "arg/nixpkgs" does not match its lock declaration"#;
    assert!(error.contains(says), "{error}");
}

#[test]
fn a_command_repairs_a_flake_in_the_same_source() {
    let project = Project::new();
    let sub = project.fx.flake.join("sub");
    fs::create_dir(&sub).unwrap();
    let own = |url: &str| fs::write(sub.join("flake.nix"), flake(&input("leaf", url), "leaf"));
    own("a").unwrap();
    project.write(r#"inputs.sub.url = "path:./sub";"#, "sub");
    project.lock();
    own("b").unwrap();
    let says = r#"the flake.nix of "sub" has "HOST/b.tar.gz", but flake.lock has "HOST/a.tar.gz""#;
    project.repaired(says, "update sub", "b");
}

#[test]
fn a_command_names_a_flake_in_another_directory() {
    let project = Project::new();
    let (flake, base) = (&project.fx.flake, &project.fx.base);
    let reference = format!("{}#v", flake.display());
    let sub = flake.join("sub");
    fs::create_dir(&sub).unwrap();
    for (before, after, command, option) in [
        (input("leaf", "a"), input("leaf", "b"), "lock", ""),
        (
            input("mid", "mid") + &input("mid/leaf", "b"),
            input("mid", "mid"),
            "update mid",
            " --flake",
        ),
    ] {
        let value = if option.is_empty() { "leaf" } else { "mid" };
        project.write(&before, value);
        project.lock();
        project.write(&after, value);
        // Both commands search upward.
        let error = stderr(&project.jdix(&sub, &["eval", "--raw", ".#v"]));
        assert!(
            error.ends_with(&format!("run: jdix {command}\n")),
            "{error}"
        );
        let error = stderr(&project.jdix(base, &["eval", "--raw", &reference]));
        let named = error.trim_end().split_once("run: jdix ").unwrap().1;
        assert_eq!(named, format!("{command}{option} {}", flake.display()));
        let args: Vec<&str> = named.split(' ').collect();
        assert_success(&project.jdix(base, &args));
        assert_success(&project.jdix(base, &["eval", "--raw", &reference]));
    }
}

/// A command that would not help is not named.
#[test]
fn other_mismatches_name_no_command() {
    let project = Project::new();
    let refused = |says: &str| {
        let error = project.error();
        assert!(error.contains(says), "{error}");
        assert!(!error.contains("run: jdix"), "{error}");
    };
    // The input has no such input.
    let mid = input("mid", "mid");
    project.write(&mid, "mid");
    project.lock();
    project.write(&(mid.clone() + &input("mid/other", "b")), "mid");
    refused(r#"input "mid/other" does not match its lock declaration"#);

    // `jdix lock` looks up no registry, and `follows` names no URL.
    project.write(&input("leaf", "a"), "leaf");
    project.lock();
    let locked = format!(r#"but flake.lock has "{HOST}/a.tar.gz""#);
    for (declared, shown) in [
        (r#"inputs.leaf.url = "nixpkgs/main";"#, "nixpkgs/main"),
        (r#"inputs.leaf.url = "flake:nixpkgs";"#, "flake:nixpkgs"),
        (
            r#"inputs.leaf = { type = "indirect"; id = "nixpkgs"; };"#,
            "flake:nixpkgs",
        ),
    ] {
        project.write(declared, "leaf");
        refused(&format!(r#"flake.nix has "{shown}", {locked}"#));
        let out = project.jdix(&project.fx.flake, &["lock"]);
        assert!(stderr(&out).contains("flake registry lookups"), "{out:?}");
    }
    // Without a source, the name is one of a registry.
    let sourceless = input("own", "b") + &follows("mid/leaf", "own");
    project.write(&(mid.clone() + &sourceless), "mid");
    project.lock();
    project.write(&sourceless, "mid");
    refused(r#"input "mid" does not match its lock declaration: flake.nix has "flake:mid", but"#);
    let out = project.jdix(&project.fx.flake, &["lock"]);
    assert!(stderr(&out).contains("flake registry lookups"), "{out:?}");
    project.write(&input("leaf", "a"), "leaf");
    project.lock();
    project.write(
        &(input("leaf", "a") + r#"inputs.more.url = "nixpkgs";"#),
        "leaf",
    );
    refused(r#"flake.nix has "nixpkgs", but flake.lock does not have it"#);
    project.write(r#"inputs.leaf.type = "indirect";"#, "leaf");
    refused(&format!(
        "flake.nix does not fully say where it comes from, {locked}"
    ));

    // The lock is not the user's to change, or the command would need the same option.
    project.write(&(mid.clone() + &input("mid/leaf", "b")), "mid");
    project.lock();
    project.write(&mid, "mid");
    let url = format!("path:{}/a", project.fx.base.display());
    fs::create_dir(project.fx.base.join("a")).unwrap();
    fs::write(project.fx.base.join("a/flake.nix"), flake("", r#""local""#)).unwrap();
    project.write(&(mid + &input("more", "a")), "mid");
    let args = ["eval", ".#v", "--override-input", "more", &url];
    let error = stderr(&project.jdix(&project.fx.flake, &args));
    assert!(
        error.contains(r#"input "mid/leaf" does not match"#),
        "{error}"
    );
    assert!(!error.contains("run: jdix"), "{error}");
}

#[test]
fn a_mismatch_shows_no_credentials() {
    let project = Project::new();
    project.write(&input("leaf", "a"), "leaf");
    project.lock();
    for url in [
        "https://user:hunter2@src.example/b.tar.gz",
        "https://src.example/b.tar.gz?token=hunter2",
        "git+https://hunter2@src.example/b?ref=main",
    ] {
        project.write(&format!(r#"inputs.leaf.url = "{url}";"#), "leaf");
        let error = project.error();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("src.example/b"), "{error}");
    }

    // `follows` where `url` was meant, and names from both files.
    let url = "https://user:hunter2@src.example/b";
    let refused = |inputs: &str, value: &str, says: &str| {
        project.write(inputs, value);
        let error = project.error();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains(says), "{error}");
        assert!(!error.contains("run: jdix"), "{error}");
    };
    let hidden = r#"flake.nix has follows "https://***@src.example/b", but flake.lock"#;
    refused(&follows("leaf", url), "leaf", hidden);
    let short = follows("leaf", "user:hunter2@src.example/b");
    refused(&short, "leaf", "flake.nix has follows \"***");
    let named = format!(r#"inputs."{url}".follows = "leaf"; "#);
    let input_name = r#"input "https://***@src.example/b" does not match"#;
    refused(&(input("leaf", "a") + &named), "leaf", input_name);

    let mid = input("mid", "mid");
    project.write(&mid, "mid");
    project.lock();
    refused(&(mid.clone() + &follows("mid/leaf", url)), "mid", hidden);
}
