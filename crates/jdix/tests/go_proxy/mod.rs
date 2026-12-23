//! Grants for the public Go proxy, through the built `jdix`. A local server
//! stands in for `proxy.golang.org` and logs every request.
mod settings;

use crate::inputs::{Requests, archive, serve_as, sri};
use crate::support::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;
use zip::{ZipWriter, write::SimpleFileOptions};

const LIB: (&str, &str) = ("github.com/acme/lib", "v1.2.3");
const NEXT: (&str, &str) = ("github.com/acme/lib", "v1.3.0");
const PRIVATE: (&str, &str) = ("git.corp.example/secret/tool", "v0.1.0");

const PACKAGES: &str = r#"{
  outputs = { self }:
    let
      system = "@SYSTEM@";
      # Relocation needs room for the private prefix.
      pad = "padded-so-relocated-paths-fit-under-long-temporary-directories-on-macos";
      builder = "/nix/store/11111111111111111111111111111111-bash/bin/bash";
      vendor = name: src: outputHash: derivation {
        name = "${name}-${pad}-go-modules";
        inherit system builder src outputHash;
        args = [ "-e" (builtins.toFile "default-builder.sh" "") ];
        nativeBuildInputs = "/nix/store/33333333333333333333333333333333-go-1.25.4";
        outputHashMode = "recursive";
        outputHashAlgo = "sha256";
        dontFixup = "1";
        modRoot = "./";
        configurePhase = ''
          runHook preConfigure
          export GOCACHE=$TMPDIR/go-cache
          export GOPATH="$TMPDIR/go"
          cd "$modRoot"
          runHook postConfigure
        '';
        buildPhase = ''
          runHook preBuild

          if [ -d vendor ]; then
            echo "vendor folder exists, please set 'vendorHash = null;' in your expression"
            exit 10
          fi

          export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE
          if (( "''${NIX_DEBUG:-0}" >= 1 )); then
            goModVendorFlags+=(-v)
          fi
          go mod vendor "''${goModVendorFlags[@]}"

          mkdir -p vendor

          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall

          cp -r --reflink=auto vendor $out

          if ! [ "$(ls -A $out)" ]; then
            echo "vendor folder is empty, please set 'vendorHash = null;' in your expression"
            exit 10
          fi

          runHook postInstall
        '';
      };
    in {
      packages.${system} = rec {
        one = vendor "one" ./. "@ONE@";
        two = vendor "two" ./two "@TWO@";
        sh = derivation { name = "sh-${pad}"; inherit system; builder = "/never"; };
        stdenv = derivation {
          name = "stdenv-${pad}";
          inherit system;
          builder = "/never";
          shell = "${sh}/bin/sh";
        };
        both = derivation {
          name = "both-${pad}";
          inherit system stdenv one two;
          builder = "${sh}/bin/sh";
          args = [ "-c" "echo built > $out" ];
        };
      };
    };
}
"#;

/// How the storage of the proxy names an archive.
const STORED: &str = "/proxy-golang-org-prod/0123-github.com:acme:lib-v1.2.3.zip";

type Module = (&'static str, &'static str);

fn mod_text((path, _): Module) -> String {
    format!("module {path}\n\ngo 1.20\n")
}

fn h1(files: &[(String, String)]) -> String {
    let lines = files
        .iter()
        .map(|(name, text)| format!("{}  {name}\n", hex::encode(Sha256::digest(text))));
    format!("h1:{}", base64(&Sha256::digest(lines.collect::<String>())))
}

fn module_files(module: Module) -> Vec<(String, String)> {
    let (path, version) = module;
    vec![
        (format!("{path}@{version}/go.mod"), mod_text(module)),
        (format!("{path}@{version}/lib.go"), "package lib\n".into()),
    ]
}

fn go_sum(modules: &[Module]) -> String {
    let lines = modules.iter().map(|module| {
        let (path, version) = module;
        let zip = h1(&module_files(*module));
        let text = h1(&[("go.mod".into(), mod_text(*module))]);
        format!("{path} {version} {zip}\n{path} {version}/go.mod {text}\n")
    });
    lines.collect()
}

/// Write the sources of a Go program with these dependencies, and return the
/// hash of what `go mod vendor` makes.
fn write_go(dir: &Path, modules: &[Module]) -> String {
    fs::create_dir_all(dir).unwrap();
    let mut requires = String::new();
    let mut imports = String::new();
    let mut list = String::new();
    let mut tree = BTreeMap::new();
    for (path, version) in modules {
        requires += &format!("require {path} {version}\n");
        imports += &format!("import _ \"{path}\"\n");
        list += &format!("# {path} {version}\n## explicit; go 1.20\n{path}\n");
        let mut node = Node::Dir(vec![("lib.go", Node::File(b"package lib\n".into(), false))]);
        let (host, rest) = path.split_once('/').unwrap();
        for part in rest.rsplit('/') {
            node = Node::Dir(vec![(part, node)]);
        }
        tree.insert(host, node);
    }
    fs::write(
        dir.join("go.mod"),
        format!("module example.org/app\n\ngo 1.24\n\n{requires}"),
    )
    .unwrap();
    fs::write(dir.join("go.sum"), go_sum(modules)).unwrap();
    fs::write(
        dir.join("main.go"),
        format!("package main\n\n{imports}\nfunc main() {{}}\n"),
    )
    .unwrap();
    tree.insert("modules.txt", Node::File(list.into(), false));
    sri(&nar(&Node::Dir(tree.into_iter().collect())))
}

/// [PACKAGES] as a tarball, whose `one` needs two modules.
fn remote_flake() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let one = write_go(dir.path(), &[PRIVATE, LIB]);
    let two = write_go(&dir.path().join("two"), &[PRIVATE]);
    let flake = packages(&one, &two);
    let mut files = vec![("flake.nix".to_owned(), flake)];
    for name in ["go.mod", "go.sum", "main.go"] {
        for name in [name.to_owned(), format!("two/{name}")] {
            let text = fs::read_to_string(dir.path().join(&name)).unwrap();
            files.push((name, text));
        }
    }
    let files: Vec<_> = files
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    archive(&files)
}

fn packages(one: &str, two: &str) -> String {
    PACKAGES
        .replace("@SYSTEM@", &system())
        .replace("@ONE@", one)
        .replace("@TWO@", two)
}

struct Go {
    fx: Fixture,
    proxy: String,
    requests: Requests,
}

impl Go {
    /// `one` needs these modules, and `two` [PRIVATE].
    fn new(modules: &[Module]) -> Self {
        Self::redirecting(modules, None)
    }

    /// As if [LIB] were large: its archive is on another host.
    fn redirecting(modules: &[Module], to: Option<&str>) -> Self {
        let fx = Fixture::new();
        let mut files = BTreeMap::new();
        for module in [LIB, NEXT, PRIVATE] {
            let (path, version) = module;
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            for (name, text) in module_files(module) {
                zip.start_file(name, SimpleFileOptions::default()).unwrap();
                zip.write_all(text.as_bytes()).unwrap();
            }
            let base = format!("/{path}/@v/{version}");
            let zip = zip.finish().unwrap().into_inner();
            match to {
                Some(host) if module == LIB => {
                    let line = format!("location: https://{host}{STORED}");
                    files.insert(format!("{base}.zip"), line.into());
                    files.insert(STORED.into(), zip);
                }
                _ => {
                    files.insert(format!("{base}.zip"), zip);
                }
            }
            files.insert(format!("{base}.mod"), mod_text(module).into());
        }
        files.insert("/flake.tar.gz".into(), remote_flake());
        let (proxy, requests) = serve_as(
            &["proxy.golang.org", "storage.googleapis.com", "evil.example"],
            files,
            &fx.base.join("ca.pem"),
        );
        let go = Self {
            fx,
            proxy,
            requests,
        };
        go.write(modules);
        go
    }

    fn write(&self, modules: &[Module]) {
        let one = write_go(&self.fx.flake, modules);
        let two = write_go(&self.fx.flake.join("two"), &[PRIVATE]);
        let text = packages(&one, &two);
        fs::write(self.fx.flake.join("flake.nix"), text).unwrap();
    }

    fn command(&self, program: &str) -> std::process::Command {
        let mut command = self.fx.command(program);
        command
            .env("SSL_CERT_FILE", self.fx.base.join("ca.pem"))
            .env("https_proxy", &self.proxy);
        command
    }

    fn jdix(&self, args: &[&str]) -> Output {
        let mut command = self.command(env!("CARGO_BIN_EXE_jdix"));
        command.args(args).output().unwrap()
    }

    /// With a pseudo-terminal, where `answer` is typed. None without script(1).
    fn terminal(&self, args: &str, answer: &str) -> Option<Output> {
        if !["/usr/bin/script", "/bin/script"]
            .iter()
            .any(|path| Path::new(path).exists())
        {
            eprintln!("skipped: no script(1)");
            return None;
        }
        let jdix = env!("CARGO_BIN_EXE_jdix");
        let mut command = self.command("script");
        if cfg!(target_os = "macos") {
            command
                .args(["-q", "/dev/null", jdix])
                .args(args.split(' '));
        } else {
            command.args(["-q", "-e", "-c", &format!("'{jdix}' {args}"), "/dev/null"]);
        }
        let mut child = command
            .env("TERM", "dumb")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(answer.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        Some(out)
    }

    /// Put what `both` is built with in the cache. False without a sandbox.
    fn can_build(&self) -> bool {
        let Some(shell) = crate::sandbox_shell() else {
            eprintln!("skipped: no sandbox or static shell");
            return false;
        };
        let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
        let sh = Node::Dir(vec![("bin", bin)]);
        self.fx.publish("sh", &sh, &self.fx.trusted);
        self.fx
            .publish("stdenv", &Node::Dir(vec![]), &self.fx.trusted);
        true
    }

    /// Everything the server got since the last call, without repeats.
    fn sent(&self) -> Vec<String> {
        let mut sent = std::mem::take(&mut *self.requests.lock().unwrap());
        sent.sort();
        sent.dedup();
        sent
    }

    /// Run the command that an error printed.
    fn run_printed(&self, line: &str) {
        for command in line.trim().split(" && ") {
            let words = command.split_whitespace();
            let words: Vec<&str> = words.map(|word| word.trim_matches('\'')).collect();
            assert_eq!(words[0], "jdix", "{line}");
            assert_success(&self.jdix(&words[1..]));
        }
    }

    fn digest(&self, file: &str) -> String {
        let text = fs::read(self.fx.flake.join(file)).unwrap();
        format!("go-proxy=sha256:{}", hex::encode(Sha256::digest(text)))
    }

    fn root(&self) -> String {
        self.fx.flake.display().to_string()
    }

    /// The refusal of `args`, which sends nothing, and its last line.
    fn refused(&self, args: &[&str]) -> (String, String) {
        let out = self.jdix(args);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(stdout(&out), "");
        let err = stderr(&out);
        assert!(err.contains("No module name was sent"), "{err}");
        assert!(!err.contains("[y/N]"), "{err}");
        assert_eq!(self.sent(), [""; 0]);
        let command = err.lines().last().unwrap().trim().to_owned();
        (err, command)
    }
}

fn urls(modules: &[Module], kinds: &[&str]) -> Vec<String> {
    let mut urls = vec!["proxy.golang.org:443".to_owned()];
    for (path, version) in modules {
        for kind in kinds {
            urls.push(format!("/{path}/@v/{version}.{kind}"));
        }
    }
    urls.sort();
    urls
}

#[test]
fn modules_are_fetched_only_with_a_grant_for_this_go_sum() {
    let go = Go::new(&[LIB]);
    let root = go.root();
    let sum = go.digest("go.sum");

    let (err, command) = go.refused(&["build", ".#one"]);
    assert_eq!(
        command,
        format!("jdix trust {root} && jdix trust --allow {sum} {root}")
    );
    assert!(
        err.contains("learn the name and version of 1 Go module:"),
        "{err}"
    );
    assert!(err.contains("github.com (1)"), "{err}");
    // Agreeing to everything else is no answer to this.
    go.refused(&["nix", "build", "--accept-flake-config", ".#one"]);
    go.refused(&["run", ".#one"]);
    go.refused(&["--offline", "build", ".#one"]);

    // A pin alone is not enough: the project has to be trusted too.
    assert_success(&go.jdix(&["trust", "--allow", &sum]));
    go.refused(&["build", ".#one"]);
    assert_success(&go.jdix(&["trust", "--revoke", "go-proxy"]));

    go.run_printed(&command);
    assert_eq!(go.sent(), [""; 0]);
    assert_success(&go.jdix(&["build", ".#one"]));
    let sent = go.sent();
    assert!(
        sent == urls(&[LIB], &["zip"]) || sent == urls(&[LIB], &["zip", "mod"]),
        "{sent:?}"
    );

    // A no counts more than the grants that an earlier release adds beside it.
    let store = jdix_trust::TrustStore::new(go.fx.base.join("xdg-state/jdix/trust")).unwrap();
    for flag in ["--ignore", "--untrust"] {
        assert_success(&go.jdix(&["trust", flag]));
        let pin = sum.trim_start_matches("go-proxy=sha256:");
        for grant in [
            jdix_trust::Grant::Project,
            jdix_trust::Grant::go_proxy_sum(pin).unwrap(),
        ] {
            store.allow(&go.fx.flake, grant, "jdix trust").unwrap();
        }
        let out = go
            .command(env!("CARGO_BIN_EXE_jdix"))
            .env("JDIX_ROOT", go.fx.base.join("refused"))
            .args(["build", ".#one"])
            .output()
            .unwrap();
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("No module name was sent"), "{err}");
        assert_eq!(err.contains("is ignored: you chose"), flag == "--ignore");
        assert_eq!(go.sent(), [""; 0]);
    }
    // Whose project it is matters to whoever reads that.
    let flake = go.fx.flake.join("flake.nix");
    let mode = |mode| fs::set_permissions(&flake, fs::Permissions::from_mode(mode)).unwrap();
    for (bits, named) in [(0o666, true), (0o600, false)] {
        mode(bits);
        let out = go
            .command(env!("CARGO_BIN_EXE_jdix"))
            .env("JDIX_ROOT", go.fx.base.join("refused"))
            .args(["build", ".#one"])
            .output()
            .unwrap();
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert_eq!(err.contains("other accounts can write to"), named, "{err}");
        #[cfg(target_os = "linux")]
        let mut script = go.command("script");
        #[cfg(target_os = "linux")]
        script.env("JDIX_ROOT", go.fx.base.join("refused"));
        #[cfg(target_os = "linux")]
        if let Some(text) = crate::trust::strict::on_terminal(
            script,
            &format!("'{}' build .#one", env!("CARGO_BIN_EXE_jdix")),
            "Allow them for this project?",
            Some("n"),
            || {},
        ) {
            let (before, _) = text.split_once("Allow them for this project?").unwrap();
            assert_eq!(before.contains("other accounts can write to"), named);
        }
    }
    assert_success(&go.jdix(&["trust"]));

    // Another go.sum is another list, and its old grant says nothing about it.
    go.write(&[NEXT]);
    let next = go.digest("go.sum");
    let (_, command) = go.refused(&["build", ".#one"]);
    // The project is trusted by now.
    assert_eq!(command, format!("jdix trust --allow {next} {root}"));
    let out = go.jdix(&["trust", "--allow", &sum]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(&format!("current: {next}")),
        "{}",
        stderr(&out)
    );
    go.run_printed(&command);
    assert_success(&go.jdix(&["build", ".#one"]));
    assert!(
        go.sent()
            .contains(&"/github.com/acme/lib/@v/v1.3.0.zip".into())
    );

    // Taking it back applies to the next fetch.
    go.write(&[LIB]);
    assert_success(&go.jdix(&["trust", "--revoke", "go-proxy"]));
    let out = go
        .command(env!("CARGO_BIN_EXE_jdix"))
        .env("JDIX_ROOT", go.fx.base.join("other"))
        .args(["build", ".#one"])
        .output()
        .unwrap();
    assert!(
        stderr(&out).contains("No module name was sent"),
        "{}",
        stderr(&out)
    );
    assert_eq!(go.sent(), [""; 0]);
}

/// The storage of the proxy is named in the question, and no other host is.
#[test]
fn only_the_two_named_hosts_get_a_module_name() {
    for host in ["storage.googleapis.com", "evil.example"] {
        let go = Go::redirecting(&[LIB], Some(host));
        let (err, command) = go.refused(&["build", ".#one"]);
        let named =
            "proxy.golang.org and storage.googleapis.com, where it keeps large modules, may";
        assert!(err.contains(named), "{err}");
        go.run_printed(&command);
        let out = go.jdix(&["build", ".#one"]);
        let sent = go.sent();
        assert!(sent.contains(&"/github.com/acme/lib/@v/v1.2.3.zip".into()));
        let allowed = host == "storage.googleapis.com";
        assert_eq!(out.status.success(), allowed, "{}", stderr(&out));
        // Not even a connection to the other.
        assert_eq!(sent.contains(&format!("{host}:443")), allowed, "{sent:?}");
        assert_eq!(sent.contains(&STORED.into()), allowed, "{sent:?}");
        let refusal = "to evil.example:443: only proxy.golang.org and storage.googleapis.com may";
        assert_eq!(stderr(&out).contains(refusal), !allowed, "{}", stderr(&out));
    }
}

#[test]
fn private_modules_come_first_and_patterns_must_cover_all() {
    let go = Go::new(&[PRIVATE, LIB]);
    let (err, _) = go.refused(&["build", ".#one"]);
    let at = |text: &str| err.find(text).unwrap_or_else(|| panic!("{err}"));
    assert!(at("name and version of 2 Go modules") < at("1 not on a well-known public host:"));
    assert!(at("1 not on") < at("git.corp.example/secret/tool@v0.1.0"));
    assert!(at("secret/tool@v0.1.0") < at("1 on public hosts"));
    assert_success(&go.jdix(&["trust"]));
    assert_success(&go.jdix(&["trust", "--allow", "go-proxy:module=github.com/*"]));
    go.refused(&["build", ".#one"]);
    let private = "go-proxy:module=git.corp.example/secret/*";
    assert_success(&go.jdix(&["trust", "--allow", private]));
    assert_success(&go.jdix(&["build", ".#one"]));
    assert_eq!(
        go.sent().iter().filter(|url| url.ends_with(".zip")).count(),
        2
    );
}

#[test]
fn two_go_derivations_are_one_question() {
    let go = Go::new(&[LIB]);
    if !go.can_build() {
        return;
    }
    let root = go.root();
    let [one, two] = [go.digest("go.sum"), go.digest("two/go.sum")];
    let (err, command) = go.refused(&["build", ".#both"]);
    assert!(err.contains("name and version of 2 Go modules"), "{err}");
    assert!(err.contains(&one["go-proxy=".len()..]), "{err}");
    assert_eq!(
        command,
        format!(
            "jdix trust {root} && jdix trust --allow {one} {root} && jdix trust --allow {two} {root}/two"
        )
    );
    // One of the two is not enough, and only the other is asked about.
    let grant = command.rsplit_once(" && ").unwrap().0;
    go.run_printed(grant);
    let (err, command) = go.refused(&["build", ".#both"]);
    assert!(!err.contains(&one["go-proxy=".len()..]), "{err}");
    assert_eq!(command, format!("jdix trust --allow {two} {root}/two"));
    go.run_printed(&command);
    assert_success(&go.jdix(&["build", ".#both"]));
}

#[test]
fn a_person_is_asked_once_and_the_answer_is_kept() {
    let go = Go::new(&[LIB]);
    if !go.can_build() {
        return;
    }
    // Enter is no.
    let Some(out) = go.terminal("build .#both", "\n") else {
        return;
    };
    let text = stdout(&out);
    assert!(!out.status.success(), "{text}");
    assert_eq!(
        text.matches("may learn the name and version").count(),
        1,
        "{text}"
    );
    assert!(text.contains("No module name was sent"), "{text}");
    assert_eq!(go.sent(), [""; 0]);

    // A yes would fetch nothing here.
    let out = go.terminal("--offline build .#both", "y\n").unwrap();
    let text = stdout(&out);
    assert!(!out.status.success(), "{text}");
    assert!(!text.contains("[y/N]"), "{text}");
    assert_eq!(go.sent(), [""; 0]);

    assert_success(&go.jdix(&["trust"]));
    let out = go.terminal("build .#both", "y\n").unwrap();
    let text = stdout(&out);
    assert_eq!(
        text.matches("may learn the name and version").count(),
        1,
        "{text}"
    );
    let zips = |sent: Vec<String>| sent.iter().filter(|url| url.ends_with(".zip")).count();
    assert_eq!(zips(go.sent()), 2, "{text}");
    // Recorded for both, so nobody is asked again.
    for package in [".#one", ".#two"] {
        assert_success(&go.jdix(&["build", package]));
    }
}

#[test]
fn trust_shows_and_pins_the_modules() {
    let go = Go::new(&[LIB, PRIVATE]);
    let sum = go.digest("go.sum");
    // Before any build, from the project's own go.sum.
    let out = go.jdix(&["trust", "--show", "go-proxy"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains(
            "lists 2 Go modules. proxy.golang.org and storage.googleapis.com, where it keeps large \
             modules, may learn their names and versions:\n  git.corp.example/secret/tool@v0.1.0\n  \
             github.com/acme/lib@v1.2.3\n"
        ),
        "{text}"
    );
    assert!(text.contains(&sum), "{text}");
    let out = go.jdix(&["trust", "--allow", "go-proxy"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("needs a terminal"));
    let two = go.digest("two/go.sum");
    let out = go.jdix(&["trust", "--allow", &two]);
    assert_eq!(out.status.code(), Some(1), "no build asked about it");
    go.refused(&["build", ".#two"]);
    // A build did, so the project's root is enough now.
    assert_success(&go.jdix(&["trust", "--allow", &two]));

    if let Some(out) = go.terminal("trust --allow go-proxy", "y\n") {
        assert_success(&out);
        let grants = stdout(&go.jdix(&["trust", "--show"]));
        assert!(grants.contains(&sum), "{grants}");
    }
    assert_eq!(go.sent(), [""; 0]);
}

#[test]
fn a_remote_flake_names_every_module_and_no_secret() {
    let go = Go::new(&[LIB]);
    let url = "https://proxy.golang.org/flake.tar.gz?token=s3cret#one";
    let out = go.jdix(&["build", url]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    for text in [
        "git.corp.example/secret/tool@v0.1.0",
        "github.com/acme/lib@v1.2.3",
        "No module name was sent",
        "Clone it",
    ] {
        assert!(err.contains(text), "{text}: {err}");
    }
    assert!(!err.contains("s3cret"), "{err}");
    let sent = go.sent();
    assert!(sent.contains(&"/flake.tar.gz".into()), "{sent:?}");
    assert!(!sent.iter().any(|url| url.contains("/@v/")), "{sent:?}");
}

/// The grants of a source belong to it, also if it is no project by itself.
#[test]
fn a_flake_below_its_source_gets_a_command_that_works() {
    let go = Go::new(&[LIB]);
    let sub = go.fx.flake.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::rename(go.fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
    let text = fs::read_to_string(sub.join("flake.nix")).unwrap();
    let text = text.replace("./.", "./..").replace("./two", "../two");
    fs::write(sub.join("flake.nix"), text).unwrap();
    // So the plain path of the source would mean another project.
    fs::write(go.fx.base.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
    let source = format!("path:{}?dir=sub", go.root());
    for package in ["one", "two"] {
        let package = format!("{source}#{package}");
        let (_, command) = go.refused(&["build", &package]);
        assert!(command.contains(&source), "{command}");
        go.run_printed(&command);
        assert_success(&go.jdix(&["build", &package]));
        assert!(go.sent().iter().any(|url| url.ends_with(".zip")));
    }
}

/// With strict trust, the commands about modules allow those and no code, also
/// after a no and for an answer on a terminal.
#[test]
fn a_message_about_go_modules_allows_no_code() {
    let go = Go::new(&[LIB]);
    let config = go.fx.config.join("jdix");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "strict-trust = true\n").unwrap();
    let store = crate::trust::store(&go.fx);
    let base = format!("jdix trust --allow project {}", go.root());
    let no_code = || {
        let grants = store.load(&go.fx.flake).unwrap();
        assert!(grants.project().is_some());
        assert_eq!(store.answer(&go.fx.flake).unwrap(), None);
    };
    for untrusted in [false, true] {
        if untrusted {
            assert_success(&go.jdix(&["trust", "--untrust"]));
        }
        let (_, command) = go.refused(&["build", ".#one"]);
        assert!(command.starts_with(&base), "{command}");
        go.run_printed(&command);
        no_code();
    }
    assert_success(&go.jdix(&["trust", "--untrust"]));
    if let Some(out) = go.terminal("build .#one", "y\n") {
        let text = stdout(&out) + &stderr(&out);
        let (_, command) = text
            .split_once("once the project is trusted: ")
            .expect(&text);
        go.run_printed(command.lines().next().unwrap());
        no_code();
    } else {
        let (_, command) = go.refused(&["build", ".#one"]);
        go.run_printed(&command);
    }
    assert_success(&go.jdix(&["build", ".#one"]));
}
