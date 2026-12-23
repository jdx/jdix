//! `GOPRIVATE`, `GONOPROXY` and `GOPROXY` of the user, through the built `jdix`.
use super::*;
use jdix_flake::nix_config::Applied;
use jdix_flake::realise::{Purpose, Session};
use jdix_flake::source::Flake;
use jdix_flake::store::AutoGcPolicy;
use jdix_flake::{Quiet, Settings, TrustPolicy, http};
use jdix_nix_build::{GoProxyRequest, Installable};

const NOTHING_SENT: &str = "is private (GOPRIVATE), and jdix gets Go modules only from \
                            proxy.golang.org. No module name was sent. Vendor it: run 'go mod \
                            vendor', add 'vendor' to Git, and set 'vendorHash = null' in \
                            buildGoModule.";
const GRANT_LIB: &str = "go-proxy:module=github.com/acme/*";
const GRANT_PRIVATE: &str = "go-proxy:module=git.corp.example/*";

impl Go {
    fn with(&self, vars: &[(&str, &str)], args: &[&str]) -> Output {
        let mut command = self.command(env!("CARGO_BIN_EXE_jdix"));
        command.envs(vars.iter().copied()).args(args);
        command.output().unwrap()
    }

    /// Refused without a question or a single request.
    fn kept(&self, vars: &[(&str, &str)], args: &[&str]) -> String {
        let out = self.with(vars, args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{vars:?}: {err}");
        assert_eq!(self.sent(), [""; 0], "{vars:?}: {err}");
        assert!(!err.contains("may learn the name and version"), "{err}");
        err
    }

    /// Where `go env -w` writes for the user of the tests.
    fn env_file(&self) -> std::path::PathBuf {
        let dir = match cfg!(target_os = "macos") {
            true => self.fx.base.join("home/Library/Application Support"),
            false => self.fx.config.clone(),
        };
        fs::create_dir_all(dir.join("go")).unwrap();
        dir.join("go/env")
    }

    fn allow(&self, grants: &[&str]) {
        assert_success(&self.jdix(&["trust"]));
        for grant in grants {
            assert_success(&self.jdix(&["trust", "--allow", grant]));
        }
    }
}

/// `both` needs a public module that has a grant, and a private one.
#[test]
fn a_private_module_stops_the_build_before_any_request() {
    let go = Go::new(&[LIB]);
    if !go.can_build() {
        return;
    }
    go.allow(&[GRANT_LIB]);
    let private = [("GOPRIVATE", "*.corp.example")];
    let expected = format!("error: git.corp.example/secret/tool@v0.1.0 {NOTHING_SENT}\n");
    for args in [
        &["build", ".#both"][..],
        // Again, after an attempt that was refused.
        &["build", ".#both"],
        &["run", ".#both"],
        &["nix", "build", "--max-jobs", "4", ".#both"],
        &["--offline", "build", ".#both"],
    ] {
        let err = go.kept(&private, args);
        assert!(err.ends_with(&expected), "{args:?}: {err}");
    }
    if let Some(out) = {
        fs::write(go.env_file(), "GOPRIVATE=git.corp.example\n").unwrap();
        go.terminal("build .#both", "y\n")
    } {
        let text = stdout(&out);
        assert!(!out.status.success() && !text.contains("[y/N]"), "{text}");
        assert!(text.contains("No module name was sent"), "{text}");
        assert_eq!(go.sent(), [""; 0]);
    }

    // The old grant of that module is a yes to its name, and then the settings
    // say nothing more about it.
    go.allow(&[GRANT_PRIVATE]);
    let vars = [("GOPRIVATE", "*"), ("GOPROXY", "off")];
    assert_success(&go.with(&vars, &["build", ".#both"]));
    let zips = go.sent().iter().filter(|url| url.ends_with(".zip")).count();
    assert_eq!(zips, 2);

    // All is there, so nothing has to be sent or allowed.
    assert_success(&go.jdix(&["trust", "--revoke", "go-proxy"]));
    let unreadable = [("GOENV", "relative")];
    for vars in [&vars[..], &private, &unreadable] {
        assert_success(&go.with(vars, &["build", ".#both"]));
        assert_eq!(go.sent(), [""; 0]);
    }
}

#[test]
fn each_setting_of_the_user_counts() {
    let go = Go::new(&[PRIVATE, LIB]);
    let file = go.env_file();
    let other = go.fx.base.join("other-env");
    fs::write(&other, "GONOPROXY=git.corp.example\n").unwrap();
    let other = other.to_str().unwrap();
    let proxy = "https://user:s3cret@proxy.corp.example/go,direct";
    for (vars, text, expected) in [
        (&[("GOPRIVATE", "git.corp.example")][..], "", "(GOPRIVATE)"),
        (&[("GONOPROXY", "git.corp.example")], "", "(GONOPROXY)"),
        (&[], "GOPRIVATE=git.corp.example\n", "(GOPRIVATE)"),
        (
            &[("GOPRIVATE", "")],
            "GOPRIVATE=git.corp.example\n",
            "(GOPRIVATE)",
        ),
        (&[("GOENV", other)], "GONOPROXY=none\n", "(GONOPROXY)"),
        (&[("GOPRIVATE", "git.[")], "", "the pattern 'git.['"),
        (&[], "GOPROXY=off\n", "GOPROXY names 'off' first"),
        (
            &[("GOPROXY", "direct")],
            "GOPROXY=off\n",
            "names 'direct' first",
        ),
        (
            &[("GOPROXY", proxy)],
            "",
            "GOPROXY names https://***@proxy.corp.example first, and jdix gets Go modules only \
             from https://proxy.golang.org. No module name was sent. If the public proxy may \
             learn the 2 module names, run this again with GOPROXY=https://proxy.golang.org\n",
        ),
        (&[("GOENV", "go.env")], "", "the path has to be absolute"),
    ] {
        fs::write(&file, text).unwrap();
        let err = go.kept(vars, &["build", ".#one"]);
        assert!(err.contains(expected), "{vars:?} {text}: {err}");
        assert!(!err.contains("s3cret"), "{err}");
    }
    // These leave the decision to the question.
    for (vars, text) in [
        (
            &[("GONOPROXY", "none")][..],
            "GOPRIVATE=git.corp.example\nGOPROXY=https://proxy.golang.org,direct\n",
        ),
        (&[("GOENV", "off")], "GOPRIVATE=git.corp.example\n"),
        (&[("GOPROXY", "https://proxy.golang.org")], "GOPROXY=off\n"),
        (&[("GOPRIVATE", "corp.example")], "GONOSUMDB=*\n"),
    ] {
        fs::write(&file, text).unwrap();
        let err = stderr(&go.with(vars, &["build", ".#one"]));
        assert!(err.contains("may learn the name and version"), "{err}");
        assert_eq!(go.sent(), [""; 0]);
    }
}

/// Its files, its `nixConfig` and its derivations say nothing about it.
#[test]
fn a_project_cannot_change_the_settings() {
    let go = Go::new(&[PRIVATE]);
    let set = |private: &str, proxy: &str| {
        let text = format!("GOPRIVATE={private}\nGONOPROXY={private}\nGOPROXY={proxy}\n");
        fs::create_dir_all(go.fx.flake.join("go")).unwrap();
        for file in ["go.env", ".env", "env", "go/env"] {
            fs::write(go.fx.flake.join(file), &text).unwrap();
        }
        let hash = write_go(&go.fx.flake, &[PRIVATE]);
        let flake = packages(&hash, &hash).replace(
            "dontFixup = \"1\";",
            &format!(
                "dontFixup = \"1\"; GOPRIVATE = \"{private}\"; GONOPROXY = \"{private}\"; \
                 GOPROXY = \"{proxy}\";"
            ),
        );
        fs::write(go.fx.flake.join("flake.nix"), flake).unwrap();
    };
    set("none", "https://proxy.golang.org");
    let private = [("GOPRIVATE", "git.corp.example")];
    for args in [
        &["build", ".#one"][..],
        &["nix", "build", "--accept-flake-config", ".#one"],
    ] {
        let err = go.kept(&private, args);
        assert!(err.contains(NOTHING_SENT), "{err}");
    }
    // No such setting is known, so it is an error by itself.
    let file = go.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    let config = "{\n  nixConfig.gonoproxy = \"none\";\n";
    fs::write(&file, text.replacen("{\n", config, 1)).unwrap();
    let args = ["nix", "build", "--accept-flake-config", ".#one"];
    let err = go.kept(&private, &args);
    assert!(
        err.contains("ignores the flake configuration setting 'gonoproxy'"),
        "{err}"
    );

    set("*", "off");
    let err = stderr(&go.jdix(&["build", ".#one"]));
    assert!(err.contains("may learn the name and version"), "{err}");
    assert_eq!(go.sent(), [""; 0]);
}

#[test]
fn a_flake_from_elsewhere_is_no_exception() {
    let go = Go::new(&[LIB]);
    fs::write(go.env_file(), "GOPRIVATE=git.corp.example\n").unwrap();
    let url = "https://proxy.golang.org/flake.tar.gz#one";
    let check = |text: String| {
        assert!(
            text.contains("tool@v0.1.0 is private (GOPRIVATE)"),
            "{text}"
        );
        assert!(!text.contains("[y/N]"), "{text}");
        let sent = go.sent();
        assert!(!sent.iter().any(|url| url.contains("/@v/")), "{sent:?}");
    };
    check(stderr(&go.jdix(&["build", url])));
    if let Some(out) = go.terminal(&format!("build {url}"), "y\n") {
        check(stdout(&out));
    }

    // A flake that is an input of the project has no settings of its own either.
    let parent = go.fx.base.join("parent");
    fs::create_dir(&parent).unwrap();
    let text = "{ inputs.sub.url = \"https://proxy.golang.org/flake.tar.gz\"; \
                outputs = { self, sub }: { inherit (sub) packages; }; }";
    fs::write(parent.join("flake.nix"), text).unwrap();
    assert_success(&go.jdix(&["lock", parent.to_str().unwrap()]));
    let nested = format!("path:{}#two", parent.display());
    check(stderr(&go.jdix(&["build", &nested])));
}

/// `go.sum` keeps lines of modules that nothing needs any more.
#[test]
fn an_old_line_of_a_private_module_does_not_stop_the_build() {
    let go = Go::new(&[LIB]);
    let sum = go.fx.flake.join("go.sum");
    fs::write(&sum, go_sum(&[PRIVATE, LIB])).unwrap();
    let private = [("GOPRIVATE", "git.corp.example")];
    let named = "1 that the build does not seem to need, and that GOPRIVATE keeps private:\n";
    let refused = |mod_text: &str| {
        fs::write(go.fx.flake.join("go.mod"), mod_text).unwrap();
        let out = go.with(&private, &["build", ".#one"]);
        assert_eq!(go.sent(), [""; 0]);
        stderr(&out)
    };
    let text = fs::read_to_string(go.fx.flake.join("go.mod")).unwrap();
    let required = format!("require {} {}\n", PRIVATE.0, PRIVATE.1);
    // It is needed, also as a replacement, or `go.mod` does not tell.
    for text in [
        format!("{text}{required}"),
        format!("{text}replace {} => {} {}\n", LIB.0, PRIVATE.0, PRIVATE.1),
        text.replace("go 1.24", "go 1.16"),
    ] {
        let err = refused(&text);
        assert!(err.contains(NOTHING_SENT), "{text}: {err}");
    }
    let err = refused(&format!("{text}{required}replace {} => ./two\n", PRIVATE.0));
    assert!(err.contains(named), "{err}");
    let err = refused(&text);
    assert!(err.contains(named), "{err}");
    assert!(
        err.contains("git.corp.example/secret/tool@v0.1.0\n"),
        "{err}"
    );
    let command = err.lines().last().unwrap().to_owned();

    // Every way to the grant names it.
    let show = go.with(&private, &["trust", "--show", "go-proxy"]);
    let kept = "GOPRIVATE keeps these private. A grant for the whole go.sum covers their names \
                too:\n  git.corp.example/secret/tool@v0.1.0\n";
    assert!(stdout(&show).contains(kept), "{}", stdout(&show));
    let pin = go.digest("go.sum");
    let unknown = go.with(&[("GOENV", "relative")], &["trust", "--allow", &pin]);
    assert_eq!(unknown.status.code(), Some(1));
    let allowed = go.with(&private, &["trust", "--allow", &pin]);
    assert_success(&allowed);
    assert!(stderr(&allowed).contains(kept), "{}", stderr(&allowed));
    assert_success(&go.jdix(&["trust", "--revoke", "go-proxy"]));
    fs::write(go.env_file(), "GOPRIVATE=git.corp.example\n").unwrap();
    if let Some(out) = go.terminal("trust --allow go-proxy", "n\n") {
        let text = stdout(&out).replace('\r', "");
        assert!(text.contains(kept), "{text}");
    }
    assert_eq!(go.sent(), [""; 0]);

    go.run_printed(&command);
    assert_success(&go.with(&private, &["build", ".#one"]));
    let sent = go.sent();
    assert!(
        sent.iter().any(|url| url.ends_with("/v1.2.3.zip")),
        "{sent:?}"
    );
    assert!(!sent.iter().any(|url| url.contains("secret")), "{sent:?}");
}

/// `go mod download` can ask for modules that `go.mod` does not list, so there
/// a line of the `go.sum` is enough to stop.
#[test]
fn a_private_module_that_is_only_listed_stops_a_download() {
    let go = Go::new(&[LIB]);
    fs::write(go.fx.flake.join("go.sum"), go_sum(&[PRIVATE, LIB])).unwrap();
    let flake = go.fx.flake.join("flake.nix");
    let mut text = fs::read_to_string(&flake).unwrap();
    let mut replace = |from: &str, to: &str, new: &str| {
        let start = text.find(from).unwrap();
        let end = start + text[start..].find(to).unwrap();
        text.replace_range(start..end, new);
    };
    replace(
        "if (( ",
        "mkdir -p vendor",
        "mkdir -p \"$GOPATH/pkg/mod/cache/download\"\ngo mod download\n",
    );
    replace(
        "cp -r --reflink=auto vendor $out",
        "\n",
        "rm -rf \"$GOPATH/pkg/mod/cache/download/sumdb\"\n\
         cp -r --reflink=auto \"$GOPATH/pkg/mod/cache/download\" $out",
    );
    fs::write(&flake, text).unwrap();
    let err = stderr(&go.with(&[("GOPRIVATE", "git.corp.example")], &["build", ".#one"]));
    assert!(
        err.contains("git.corp.example/secret/tool@v0.1.0 is private (GOPRIVATE)"),
        "{err}"
    );
    assert!(err.contains(NOTHING_SENT), "{err}");
    assert_eq!(go.sent(), [""; 0]);
}

/// A shell is planned on another path than a package.
#[cfg(target_os = "linux")]
#[test]
fn a_development_shell_respects_the_settings() {
    let go = Go::new(&[LIB]);
    if !go.can_build() {
        return;
    }
    let file = go.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    let system = system();
    let shell = format!("{{\n    devShells.{system}.default = self.packages.{system}.both;\n");
    let text = text.replacen("in {\n", &format!("in {shell}"), 1);
    fs::write(&file, text).unwrap();
    go.allow(&[GRANT_LIB]);
    let commands = [
        &["dev", "--", "true"][..],
        &["env"],
        &["env", "--json"],
        &["x", "--", "true"],
        &["nix", "develop", "-c", "true"],
        &["nix", "print-dev-env"],
    ];
    for args in commands {
        let err = go.kept(&[("GOPRIVATE", "git.corp.example")], args);
        assert!(err.contains(NOTHING_SENT), "{args:?}: {err}");
        let err = go.kept(&[("GOPROXY", "off")], args);
        assert!(err.contains("GOPROXY names 'off' first"), "{args:?}: {err}");
    }
    // It is these settings that stopped them, and a grant overrules them.
    go.allow(&[GRANT_PRIVATE]);
    let out = go.with(&[("GOPRIVATE", "*"), ("GOPROXY", "off")], commands[1]);
    let err = stderr(&out);
    assert!(
        !err.contains("GOPRIVATE") && !err.contains("GOPROXY"),
        "{err}"
    );
    let zips = go.sent().iter().filter(|url| url.ends_with(".zip")).count();
    assert_eq!(zips, 2, "{err}");
}

/// Another package of the same command can already have been fetched.
#[test]
fn a_refusal_does_not_deny_earlier_requests() {
    let go = Go::new(&[LIB]);
    go.allow(&[GRANT_LIB]);
    let private = [("GOPRIVATE", "git.corp.example")];
    let out = go.with(&private, &["build", ".#one", ".#two"]);
    let err = stderr(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("is private (GOPRIVATE)"), "{err}");
    assert!(!err.contains("No module name was sent"), "{err}");
    let sent = go.sent();
    assert!(!sent.iter().any(|url| url.contains("secret")), "{sent:?}");
}

/// Allows every module that it is asked about.
struct Always;

impl TrustPolicy for Always {
    fn decide(&self, _: &Flake, _: &BTreeMap<String, String>) -> jdix_flake::Result<Applied> {
        Ok(Applied::default())
    }

    fn go_modules(&self, _: &Flake, _: &[GoProxyRequest]) -> jdix_flake::Result<bool> {
        Ok(true)
    }
}

/// Without a word about these settings, a library user gets them respected.
#[test]
fn the_library_respects_the_settings_by_default() {
    const CHILD: &str = "JDIX_TEST_GO_SETTINGS_CHILD";
    const NAME: &str = "go_proxy::settings::the_library_respects_the_settings_by_default";
    // The environment is that of a whole process.
    let Some(private) = std::env::var_os(CHILD) else {
        for private in ["git.corp.example", "other.example"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"])
                .env(CHILD, private)
                .env("GOENV", "off")
                .env("GOPRIVATE", private)
                .env_remove("GONOPROXY")
                .env_remove("GOPROXY")
                .status()
                .unwrap();
            assert!(status.success(), "{private}");
        }
        return;
    };
    let go = Go::new(&[PRIVATE]);
    let settings = Settings {
        root: go.fx.root.clone(),
        cache_dir: go.fx.base.join("cache-dir"),
        substituters: Vec::new(),
        trusted_public_keys: Vec::new(),
        offline: false,
        connect_timeout: 5,
        system: None,
        warn_dirty: false,
        proxy: Some(http::Proxy {
            url: go.proxy.clone(),
            no_proxy: Vec::new(),
        }),
        home: None,
        cores: None,
        access_tokens: Vec::new(),
        auto_gc: AutoGcPolicy::default(),
    };
    jdix_flake::fs::private_dir(&go.fx.root).unwrap();
    let session = Session::new(settings, Box::new(Quiet), Box::new(Always)).unwrap();
    let flake = jdix_flake::flakeref::parse_flake(&go.root(), None).unwrap();
    let fetches = session.fetches();
    let evaluation = session
        .evaluate(&flake, Installable::Package("one"), &fetches)
        .unwrap();
    let result = session.realise_evaluation(&evaluation, Purpose::Build("out"), &fetches);
    // The certificate of the server is unknown here, so no request succeeds.
    let error = result.map(|_| ()).unwrap_err().to_string();
    let refused = private == "git.corp.example";
    assert_eq!(error.contains("is private (GOPRIVATE)"), refused, "{error}");
    assert_eq!(go.sent().is_empty(), refused, "{error}");
}
