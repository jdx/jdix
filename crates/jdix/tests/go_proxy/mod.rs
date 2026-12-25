//! Grants for the public Go proxy, through the built `jdix`. A local server
//! stands in for `proxy.golang.org` and logs every request.
mod builders;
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

    /// The refusal of `args` when every module is private, which sends nothing,
    /// and its last line.
    fn refused(&self, args: &[&str]) -> (String, String) {
        let out = self.with(PRIVATE_ALL, args);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(stdout(&out), "");
        let err = stderr(&out);
        assert!(err.contains("No module name was sent"), "{err}");
        assert_eq!(self.sent(), [""; 0]);
        let command = err.lines().last().unwrap().trim().to_owned();
        (err, command)
    }

    /// Without what earlier builds left.
    fn fresh(&self, vars: &[(&str, &str)], args: &[&str]) -> Output {
        let private = fs::Permissions::from_mode(0o700);
        let mut root = tempfile::Builder::new();
        let root = root.permissions(private).tempdir_in(&self.fx.base).unwrap();
        let mut vars = vars.to_vec();
        vars.push(("JDIX_ROOT", root.path().to_str().unwrap()));
        self.with(&vars, args)
    }

    /// How many modules were fetched since the last look.
    fn zips(&self) -> usize {
        let sent = self.sent();
        sent.iter().filter(|url| url.ends_with(".zip")).count()
    }
}

const PRIVATE_ALL: &[(&str, &str)] = &[("GOPRIVATE", "*")];

fn getting(modules: &str, whose: &str) -> String {
    format!(
        "jdix: getting {modules} from proxy.golang.org, which learns {whose}. GOPRIVATE keeps names \
         private.\n"
    )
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

/// A `jdix` can outlive its test, if that is killed at its time limit. By then
/// this proxy can have the port of the old one, and gets what that `jdix` sends.
#[test]
fn a_request_of_another_test_does_not_count() {
    let (go, other) = (Go::new(&[LIB]), Go::new(&[LIB]));
    let (_, port) = go.proxy.rsplit_once(':').unwrap();
    let (host, _) = other.proxy.rsplit_once(':').unwrap();
    let late = format!("{host}:{port}");
    let out = other.with(&[("https_proxy", &late)], &["build", ".#one"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("getting"), "{err}");
    assert_eq!(go.sent(), [""; 0], "{err}");

    // One that does not say whose it is counts, as the one of this test does.
    let unknown = format!("http://127.0.0.1:{port}");
    for proxy in [&go.proxy, &unknown] {
        assert_success(&go.fresh(&[("https_proxy", proxy)], &["build", ".#one"]));
        let sent = go.sent();
        assert!(sent.contains(&"proxy.golang.org:443".into()), "{sent:?}");
    }
}

/// Nobody is asked, wherever the command runs. One line says so, and a build that
/// has everything says and sends nothing.
#[test]
fn public_modules_are_fetched_without_a_question() {
    let go = Go::new(&[LIB]);
    let line = getting("1 Go module", "its name");
    for vars in [&[][..], &[("CI", "true")], &[("CLAUDECODE", "1")]] {
        let out = go.fresh(vars, &["build", ".#one"]);
        assert_success(&out);
        assert_eq!(stderr(&out).matches(&line).count(), 1, "{}", stderr(&out));
        let sent = go.sent();
        assert!(
            sent == urls(&[LIB], &["zip"]) || sent == urls(&[LIB], &["zip", "mod"]),
            "{sent:?}"
        );
    }
    // Nothing is recorded.
    assert!(!crate::trust::store(&go.fx).dir().exists());

    // Offline there is nothing to get, and nothing to say about it.
    let out = go.fresh(&[], &["--offline", "build", ".#one"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!stderr(&out).contains("getting"), "{}", stderr(&out));
    assert_eq!(go.sent(), [""; 0]);

    // One line for all of a run, and each command of another run has its own.
    let out = go.fresh(&[], &["build", ".#one", ".#two"]);
    assert_success(&out);
    assert_eq!(
        stderr(&out).matches("getting").count(),
        1,
        "{}",
        stderr(&out)
    );
    assert_eq!(go.zips(), 2);
    if go.can_build() {
        let out = go.jdix(&["nix", "build", "--no-link", ".#both"]);
        assert_success(&out);
        let line = getting("2 Go modules", "their names");
        assert_eq!(stderr(&out).matches(&line).count(), 1, "{}", stderr(&out));
        assert_eq!(go.zips(), 2);
        for args in [
            &["build", ".#both"][..],
            &["nix", "build", "--no-link", ".#both"],
            &["--offline", "build", ".#both"],
        ] {
            let out = go.jdix(args);
            assert_success(&out);
            assert_eq!(go.sent(), [""; 0], "{args:?}");
            assert!(!stderr(&out).contains("getting"), "{}", stderr(&out));
        }
        // The modules of this one are in that build of the same project.
        let out = go.jdix(&["build", ".#two"]);
        assert_success(&out);
        assert_eq!(go.sent(), [""; 0]);
        assert!(!stderr(&out).contains("getting"), "{}", stderr(&out));
    }
    let go = Go::new(&[LIB]);
    if let Some(out) = go.terminal("build .#two", "") {
        let text = stdout(&out).replace('\r', "");
        assert!(out.status.success(), "{text}");
        assert!(!text.contains('?') && text.contains(&line), "{text}");
        assert_eq!(go.zips(), 1);
    }
}

/// A project gets its public modules without a yes, unless the user ignores it.
/// Then nothing is sent, also with the grants that an earlier release added.
#[test]
fn only_an_ignored_project_gets_no_modules() {
    let go = Go::new(&[LIB]);
    let store = crate::trust::store(&go.fx);
    let flake = go.fx.flake.join("flake.nix");
    let mode = |mode| fs::set_permissions(&flake, fs::Permissions::from_mode(mode)).unwrap();
    let pin = go.digest("go.sum");
    let pin = pin.trim_start_matches("go-proxy=sha256:");
    for (flag, bits) in [
        ("--untrust", 0o600),
        ("--untrust", 0o666),
        ("--ignore", 0o600),
    ] {
        mode(bits);
        assert_success(&go.jdix(&["trust", flag]));
        for grant in [
            jdix_trust::Grant::Project,
            jdix_trust::Grant::go_proxy_sum(pin).unwrap(),
        ] {
            store.allow(&go.fx.flake, grant, "jdix trust").unwrap();
        }
        // These grants don't count beside a no.
        let private = go.fresh(PRIVATE_ALL, &["build", ".#one"]);
        assert_eq!(private.status.code(), Some(1));
        assert_eq!(go.sent(), [""; 0]);
        let err = stderr(&private);
        assert_eq!(
            err.contains("other accounts can write to"),
            bits == 0o666,
            "{err}"
        );
        for vars in [&[][..], &[("CI", "true")]] {
            let out = go.fresh(vars, &["build", ".#one"]);
            let err = stderr(&out);
            if flag == "--untrust" {
                assert_success(&out);
                assert_eq!(go.zips(), 1);
                continue;
            }
            assert_eq!(out.status.code(), Some(1), "{err}");
            assert!(err.contains("No module name was sent"), "{err}");
            assert!(err.contains("is ignored: you chose"), "{err}");
            assert_eq!(go.sent(), [""; 0]);
        }
    }
    // The ignore could be in a place that can't be used.
    let out = go.fresh(&[("JDIX_TRUST_DIR", "relative")], &["build", ".#one"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("JDIX_TRUST_DIR is set, but"));
    assert_eq!(go.sent(), [""; 0]);
    // Damaged grants allow nothing, which public modules don't need. But nobody
    // can tell what a refusal says that others can write to.
    let id = jdix_trust::project_id(&go.fx.flake).unwrap();
    let file = |dir: &str| store.dir().join(format!("v1/{dir}/{id}.json"));
    let refusal = file("refusals");
    fs::set_permissions(&refusal, fs::Permissions::from_mode(0o666)).unwrap();
    let out = go.fresh(&[], &["build", ".#one"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(go.sent(), [""; 0]);
    fs::set_permissions(&refusal, fs::Permissions::from_mode(0o600)).unwrap();
    assert_success(&go.jdix(&["trust"]));
    fs::write(file("projects"), "{").unwrap();
    assert_success(&go.fresh(&[], &["build", ".#one"]));
    assert_eq!(go.zips(), 1);
}

/// No other host than the proxy and its storage gets a name.
#[test]
fn only_the_two_named_hosts_get_a_module_name() {
    for host in ["storage.googleapis.com", "evil.example"] {
        let go = Go::redirecting(&[LIB], Some(host));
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

/// The hash of the output is wrong, or that of a module.
#[test]
fn a_module_with_another_hash_fails() {
    let go = Go::new(&[LIB]);
    let flake = go.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let good = write_go(&go.fx.flake, &[LIB]);
    let other = write_go(&go.fx.base.join("elsewhere"), &[NEXT]);
    fs::write(&flake, text.replace(&good, &other)).unwrap();
    let out = go.jdix(&["build", ".#one"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("hash mismatch"), "{}", stderr(&out));
    fs::write(&flake, text).unwrap();
    let sum = go.fx.flake.join("go.sum");
    let text = fs::read_to_string(&sum).unwrap();
    let hash = h1(&module_files(LIB));
    fs::write(&sum, text.replace(&hash, &h1(&module_files(NEXT)))).unwrap();
    let out = go.jdix(&["build", ".#one"]);
    let err = stderr(&out);
    assert!(err.contains("does not match its hash in go.sum"), "{err}");
}

/// The printed command allows exactly the names that the build needs.
#[test]
fn the_command_for_private_modules_works() {
    let go = Go::new(&[PRIVATE, LIB]);
    let root = go.root();
    let private = "go-proxy:module=git.corp.example/secret/tool@v0.1.0";
    let lib = "go-proxy:module=github.com/acme/lib@v1.2.3";
    let (err, command) = go.refused(&["build", ".#one"]);
    let expected = "git.corp.example/secret/tool@v0.1.0 and 1 more module are private (GOPRIVATE)";
    assert!(err.contains(expected), "{err}");
    assert!(
        err.contains("If the public proxy may learn these names, run:"),
        "{err}"
    );
    assert_eq!(
        command,
        format!("jdix trust {root} && jdix trust --allow {private} --allow {lib} {root}")
    );
    for args in [
        &["nix", "build", "--accept-flake-config", ".#one"][..],
        &["run", ".#one"],
        &["--offline", "build", ".#one"],
    ] {
        go.refused(args);
    }
    // One of them is not enough, and only the other is named.
    assert_success(&go.jdix(&["trust"]));
    assert_success(&go.jdix(&["trust", "--allow", lib]));
    let (err, command) = go.refused(&["build", ".#one"]);
    assert!(!err.contains("more module"), "{err}");
    assert_eq!(command, format!("jdix trust --allow {private} {root}"));
    go.run_printed(&command);
    assert_success(&go.with(PRIVATE_ALL, &["build", ".#one"]));
    assert_eq!(go.zips(), 2);

    // A pattern and the pin of a go.sum still work, and say that nobody needs
    // them for public modules. Taking them back applies to the next fetch.
    for grants in [
        vec![
            "go-proxy:module=github.com/*".to_owned(),
            "go-proxy:module=git.corp.example/*".into(),
        ],
        vec![go.digest("go.sum")],
    ] {
        assert_success(&go.jdix(&["trust", "--revoke", "go-proxy"]));
        go.fresh_refusal();
        for grant in &grants {
            let out = go.jdix(&["trust", "--allow", grant]);
            assert_success(&out);
            // Not where a script reads what was allowed.
            assert!(!stdout(&out).contains("no grant any more"));
            let text = stderr(&out);
            assert_eq!(
                text.matches("public Go modules need no grant any more")
                    .count(),
                1
            );
        }
        let vars = [("GOPRIVATE", "*"), ("GOPROXY", "off")];
        assert_success(&go.fresh(&vars, &["build", ".#one"]));
        assert_eq!(go.zips(), 2);
    }
    // Another go.sum is another list, and the old grant says nothing about it.
    go.write(&[NEXT]);
    go.refused(&["build", ".#one"]);
}

impl Go {
    fn fresh_refusal(&self) {
        let out = self.fresh(PRIVATE_ALL, &["build", ".#one"]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(self.sent(), [""; 0]);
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
    assert_eq!(out.status.code(), Some(1), "no build was refused for it");
    go.refused(&["build", ".#two"]);
    // A build was, so the project's root is enough now.
    assert_success(&go.jdix(&["trust", "--allow", &two]));

    if let Some(out) = go.terminal("trust --allow go-proxy", "y\n") {
        assert_success(&out);
        let grants = stdout(&go.jdix(&["trust", "--show"]));
        assert!(grants.contains(&sum), "{grants}");
    }
    assert_eq!(go.sent(), [""; 0]);
}

#[test]
fn a_remote_flake_gets_public_modules() {
    let go = Go::new(&[LIB]);
    let url = "https://proxy.golang.org/flake.tar.gz?token=s3cret#two";
    let out = go.fresh(&[], &["build", url]);
    assert_success(&out);
    let err = stderr(&out);
    assert_eq!(
        err.matches(&getting("1 Go module", "its name")).count(),
        1,
        "{err}"
    );
    assert!(!err.contains("s3cret"), "{err}");
    assert_eq!(go.zips(), 1);
    let out = go.fresh(PRIVATE_ALL, &["build", url]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("No module name was sent"), "{err}");
    // Nothing could hold a grant for it.
    assert!(
        !err.contains("jdix trust") && !err.contains("s3cret"),
        "{err}"
    );
    let sent = go.sent();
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
        assert_success(&go.with(PRIVATE_ALL, &["build", &package]));
        assert_eq!(go.zips(), 1);
    }
}

/// With strict trust, the commands about modules allow those and no code, also
/// after a no.
#[test]
fn a_message_about_go_modules_allows_no_code() {
    let go = Go::new(&[LIB]);
    let config = go.fx.config.join("jdix");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "strict-trust = true\n").unwrap();
    let store = crate::trust::store(&go.fx);
    let base = format!("jdix trust --allow project {}", go.root());
    // Public modules are no code of the project.
    assert_success(&go.fresh(&[], &["build", ".#one"]));
    assert_eq!(go.zips(), 1);
    for untrusted in [false, true] {
        if untrusted {
            assert_success(&go.jdix(&["trust", "--untrust"]));
        }
        let (_, command) = go.refused(&["build", ".#one"]);
        assert!(command.starts_with(&base), "{command}");
        go.run_printed(&command);
        let grants = store.load(&go.fx.flake).unwrap();
        assert!(grants.project().is_some());
        assert_eq!(store.answer(&go.fx.flake).unwrap(), None);
    }
    assert_success(&go.with(PRIVATE_ALL, &["build", ".#one"]));
}
