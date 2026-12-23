use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

const TEAM: (&str, &str) = ("corp.example/team/x", "v1.2.0");
const LIB: (&str, &str) = ("github.com/acme/lib", "v1.0.0");

fn refusal(proxy: &str, private: &str, no_proxy: &str) -> Option<GoRefusal> {
    let settings = GoSettings::new(proxy, private, no_proxy);
    settings.check([LIB, TEAM]).err()
}

/// Whether Go 1.27.5 asked its proxy for `corp.example/team/x`.
#[test]
fn patterns_match_as_in_go() {
    for (private, no_proxy, asked) in [
        ("", "", true),
        ("corp.example", "", false),
        ("corp.example/", "", false),
        ("corp.example//", "", true),
        ("corp.example/team", "", false),
        ("corp.example/te", "", true),
        ("corp.example/*", "", false),
        ("corp.example/*/x", "", false),
        ("corp.example/team/x/y", "", true),
        ("*.example", "", false),
        ("*", "", false),
        ("Corp.example", "", true),
        ("a.example,corp.example", "", false),
        (",,corp.example", "", false),
        ("a.example|corp.example", "", true),
        ("corp.[d-f]xample", "", false),
        ("corp.example", "none", true),
        ("corp.example", "b.example", true),
        ("corp.example", ",", true),
        ("b.example", "corp.example", false),
        ("", "corp.example", false),
    ] {
        let refused = refusal("", private, no_proxy);
        assert_eq!(
            refused.is_none(),
            asked,
            "{private} {no_proxy}: {refused:?}"
        );
        let setting = if no_proxy.is_empty() {
            "GOPRIVATE"
        } else {
            "GONOPROXY"
        };
        if let Some(refused) = refused {
            let every = usize::from(private == "*");
            let first = if every == 1 { LIB } else { TEAM };
            let module = format!("{}@{}", first.0, first.1);
            assert_eq!(
                refused,
                GoRefusal::Private {
                    module,
                    others: every,
                    setting
                }
            );
        }
    }
}

/// Go asks its proxy with either of these.
#[test]
fn a_typing_mistake_keeps_a_name_private() {
    for list in ["a.example, corp.example", "corp.example\r", " corp.example"] {
        let refused = refusal("", list, "").unwrap();
        assert!(matches!(refused, GoRefusal::Private { .. }), "{refused}");
    }
    for (private, no_proxy, setting) in [
        ("corp.[example", "", "GOPRIVATE"),
        ("corp.[example,corp.example", "", "GOPRIVATE"),
        ("corp.example", "a.example,corp.[example", "GONOPROXY"),
        ("corp.example\\", "", "GOPRIVATE"),
    ] {
        let text = refusal("", private, no_proxy).unwrap().to_string();
        assert!(
            text.starts_with(&format!("{setting} has the pattern 'corp.")),
            "{text}"
        );
    }
    // Not in use, so nothing depends on it.
    assert_eq!(refusal("", "corp.[example", "none"), None);
}

#[test]
fn only_the_public_proxy_may_be_first() {
    for proxy in [
        "",
        "https://proxy.golang.org,direct",
        "https://proxy.golang.org|https://proxy.corp.example",
        "https://proxy.golang.org/",
        "proxy.golang.org",
        ",, https://proxy.golang.org |off",
        "https://proxy.golang.org\r",
    ] {
        assert_eq!(refusal(proxy, "", ""), None, "{proxy}");
    }
    for (proxy, shown) in [
        ("off", "'off'"),
        ("direct", "'direct'"),
        ("off,https://proxy.golang.org", "'off'"),
        ("direct|https://proxy.golang.org", "'direct'"),
        ("OFF", "'OFF'"),
        (",", "no proxy"),
        (" ", "no proxy"),
        (
            "https://proxy.corp.example,https://proxy.golang.org",
            "https://proxy.corp.example",
        ),
        (
            "proxy.corp.example:8443|direct",
            "https://proxy.corp.example:8443",
        ),
        ("http://proxy.golang.org", "http://proxy.golang.org"),
        (
            "https://proxy.golang.org/cached-only",
            "another path on proxy.golang.org",
        ),
        (
            "https://proxy.golang.org.corp.example",
            "https://proxy.golang.org.corp.example",
        ),
        (
            "HTTPS://Proxy.Golang.Org/cached-only",
            "another path on proxy.golang.org",
        ),
        (
            "http://proxy.golang.org/x",
            "another path on proxy.golang.org",
        ),
        (
            "https://proxy.golang.org:443/x",
            "https://proxy.golang.org:443",
        ),
        ("http://[::1]:8080/x", "http://[::1]:8080"),
        ("file:///srv/modules", "a local directory"),
        ("FILE:///srv/modules", "a local directory"),
        ("file:/srv/modules", "a local directory"),
        ("/srv/modules", "a local directory"),
        ("ftp://proxy.corp.example", "another proxy"),
        ("of", "another proxy"),
    ] {
        let refused = refusal(proxy, "", "").unwrap();
        let proxy = shown.to_owned();
        assert_eq!(refused, GoRefusal::Proxy { proxy, modules: 2 });
    }
}

#[test]
fn a_secret_of_a_proxy_is_not_shown() {
    for proxy in [
        "https://user:s3cret@proxy.corp.example/go",
        "user:s3cret@proxy.corp.example",
        "https://s3cret@proxy.corp.example",
        "https://proxy.corp.example/s3cret/go/",
        "https://proxy.corp.example/go?token=s3cret",
        "https://proxy.corp.example#s3cret",
        "https://user:s3cret,more@proxy.corp.example",
        "https://user:12,s3cret@proxy.corp.example",
        "https://user:s3cret/x@proxy.corp.example",
        "https://user:12/s3cret@proxy.corp.example",
        "user:12?s3cret@proxy.corp.example",
        "user:s3cret,1@proxy.corp.example,https://proxy.golang.org",
        "https://user:s3cret@proxy.golang.org",
        "https://proxy.golang.org/s3cret",
        "https://proxy.golang.org//s3cret/",
        "https://proxy.golang.org?s3cret",
        "https://proxy.golang.org:s3cret/x",
        "https://user:s3cret@proxy.golang.org/s3cret",
        "HTTPS://PROXY.GOLANG.ORG/s3cret",
        "http://proxy.golang.org/s3cret",
        "proxy.golang.org/s3cret",
        "PROXY.CORP.EXAMPLE:8443/s3cret",
        "https://proxy.corp.example:8443/s3cret",
        "https://proxy.corp.example\\s3cret",
        "https:///s3cret",
        "https:/s3cret",
        "https:s3cret",
        "file:///srv/s3cret",
        "file://host/s3cret",
        "FILE:///s3cret",
        "file:/s3cret",
        "file:s3cret",
        "/srv/s3cret",
        "C:\\s3cret\\x",
        "./s3cret",
        "user:s3cret",
        "s3cret",
        "s3cret,more@proxy.corp.example",
        "s3cret://proxy.corp.example",
        "ftp://proxy.corp.example/s3cret",
        "https://proxy.corp.example/a|https://proxy.corp.example/s3cret",
    ] {
        let settings = GoSettings::new(proxy, "", "");
        let refused = settings.check([LIB]).unwrap_err();
        let texts = format!("{refused} {refused:?} {settings:?}");
        assert!(!texts.contains("s3cret"), "{proxy}: {texts}");
        assert!(!texts.contains("user:12"), "{proxy}: {texts}");
    }
}

/// Odd values, with a secret in any place but that of the host.
#[test]
fn no_value_of_a_proxy_panics_or_shows_a_secret() {
    const SCHEMES: [&str; 14] = [
        "",
        "https://",
        "HTTPS://",
        "http://",
        "https?long://",
        "https#://",
        "ftp://",
        "file://",
        "https:",
        "://",
        "é://",
        " https://",
        "s3cret://",
        "***://",
    ];
    const HOSTS: [&str; 5] = [
        "proxy.golang.org",
        "PROXY.GOLANG.ORG",
        "corp.example",
        "[::1]",
        "é",
    ];
    const NOISE: [&str; 14] = [
        "", ",", "|", " ", "/", "?", "#", ":", "\\", "%2", "é", "12", "://", "@",
    ];
    const ENDS: [&str; 6] = ["/", "?", "#", ":", "\\", ":8080/"];
    let mut state = 7_u64;
    let mut pick = |from: &[&'static str]| {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        from[(state % from.len() as u64) as usize]
    };
    for _ in 0..200_000 {
        let mut proxy = pick(&SCHEMES).to_owned();
        if pick(&["user", ""]) == "user" {
            for from in [&NOISE[..], &["s3cret"], &NOISE, &NOISE, &["@"]] {
                proxy += pick(from);
            }
        }
        proxy += pick(&HOSTS);
        if pick(&["path", ""]) == "path" {
            // After an `@`, it would be the host.
            for from in [&ENDS[..], &NOISE[..13], &["s3cret"], &NOISE[..13]] {
                proxy += pick(from);
            }
        }
        let settings = GoSettings::new(&proxy, "", "");
        assert_eq!(settings.check_proxy(0), Ok(()));
        let texts = format!("{settings:?} {:?}", settings.check([LIB]));
        assert!(!texts.contains("s3cret"), "{proxy}: {texts}");
    }
    let settings = GoSettings::new("https?longscheme://corp.example", "", "");
    let shown = settings.check([LIB]).unwrap_err().to_string();
    assert!(
        shown.starts_with("GOPROXY names another proxy first"),
        "{shown}"
    );
}

#[test]
fn a_refusal_says_what_to_do() {
    assert_eq!(
        refusal("off", "corp.example", "").unwrap().to_string(),
        "corp.example/team/x@v1.2.0 is private (GOPRIVATE), and jdix gets Go modules only from \
         proxy.golang.org. Vendor it: run 'go mod vendor', add 'vendor' to Git, and set \
         'vendorHash = null' in buildGoModule."
    );
    assert_eq!(
        refusal("", "", "*").unwrap().to_string(),
        "github.com/acme/lib@v1.0.0 and 1 more module are private (GONOPROXY), and jdix gets Go \
         modules only from proxy.golang.org. Vendor them: run 'go mod vendor', add 'vendor' to Git, \
         and set 'vendorHash = null' in buildGoModule."
    );
    assert_eq!(
        refusal("https://proxy.corp.example,direct", "", "")
            .unwrap()
            .to_string(),
        "GOPROXY names https://proxy.corp.example first, and jdix gets Go modules only from \
         https://proxy.golang.org. If the public proxy may learn the 2 module names, run this \
         again with GOPROXY=https://proxy.golang.org"
    );
}

#[test]
fn nothing_to_send_is_never_refused() {
    let settings = GoSettings::new("off", "[", "");
    assert_eq!(settings.check([]), Ok(()));
    assert_eq!(settings.check_proxy(0), Ok(()));
    assert!(settings.check_proxy(1).is_err());
    // A host that shows what is private has to know that it cannot tell.
    assert!(settings.private_modules([]).is_err());
}

/// Where Go 1.27.5 looks for its file, by `go env GOENV` on Linux and macOS and
/// by `os.UserConfigDir` on Windows.
#[test]
fn the_file_is_in_the_configuration_directory() {
    let find = |os: &str, vars: &[(&str, &str)]| {
        let vars: BTreeMap<_, _> = vars.iter().copied().collect();
        let var = |name: &str| vars.get(name).map(OsString::from);
        env_file(os, &var).map(|path| path.to_str().unwrap().replace('\\', "/"))
    };
    let home = ("HOME", "/home/me");
    let xdg = ("XDG_CONFIG_HOME", "/xdg");
    let data = ("AppData", "C:/Users/me/AppData/Roaming");
    for (os, vars, path) in [
        ("linux", vec![home], Some("/home/me/.config/go/env")),
        ("linux", vec![home, xdg], Some("/xdg/go/env")),
        ("linux", vec![home, ("XDG_CONFIG_HOME", "rel")], None),
        ("linux", vec![], None),
        (
            "macos",
            vec![home, xdg],
            Some("/home/me/Library/Application Support/go/env"),
        ),
        (
            "windows",
            vec![home, data],
            Some("C:/Users/me/AppData/Roaming/go/env"),
        ),
        ("windows", vec![home], None),
        ("windows", vec![data, ("GOENV", "off")], None),
        ("linux", vec![home, ("GOENV", "/a/b")], Some("/a/b")),
    ] {
        if os != "windows" && cfg!(windows) {
            continue;
        }
        assert_eq!(find(os, &vars).as_deref(), path, "{os} {vars:?}");
    }
}

type Vars = &'static [(&'static str, &'static str)];

/// The environment and the text of the file, with what Go 1.27.5 makes of it.
const SET: &[(Vars, &str, [&str; 3])] = &[
    (&[], "GOPRIVATE=a\n", ["", "a", ""]),
    (&[], "GOPRIVATE=a", ["", "a", ""]),
    (&[("GOPRIVATE", "")], "GOPRIVATE=a\n", ["", "a", ""]),
    (&[("GOPRIVATE", "b")], "GOPRIVATE=a\n", ["", "b", ""]),
    (&[("GOPRIVATE", "b")], "GONOPROXY=none\n", ["", "b", "none"]),
    (
        &[("GONOPROXY", "")],
        "GOPRIVATE=a\nGONOPROXY=c\n",
        ["", "a", "c"],
    ),
    (&[], "GOPRIVATE=a\nGOPRIVATE=b\n", ["", "b", ""]),
    (&[], "GOPRIVATE=a\nGOPRIVATE=\n", ["", "", ""]),
    (
        &[],
        "# GOPRIVATE=a\n GOPRIVATE=a\nGOPRIVATE =a\n",
        ["", "", ""],
    ),
    (
        &[],
        "GOPRIVATE=\"a\"\nXGOPRIVATE=b\nGOPRIVATEX=c\n",
        ["", "\"a\"", ""],
    ),
    (&[], "GOENV=off\nGOPRIVATE=a=b\n", ["", "a=b", ""]),
    (&[("GOPROXY", "")], "GOPROXY=off\n", ["off", "", ""]),
    (
        &[("GOPROXY", "direct")],
        "GOPROXY=off\n",
        ["direct", "", ""],
    ),
    (&[("GOENV", "off")], "GOPRIVATE=a\n", ["", "", ""]),
    (&[("GOENV", "")], "GOPRIVATE=a\n", ["", "a", ""]),
    (&[("GOENV", "/nonexistent")], "GOPRIVATE=a\n", ["", "", ""]),
];

/// A home whose file has `text`.
fn home(text: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let vars = |name: &str| (name == "HOME" || name == "AppData").then(|| home.path().into());
    let file = env_file(std::env::consts::OS, &vars).unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
    home
}

fn set(home: &Path, vars: &[(&str, &str)]) -> Result<GoSettings, BuildError> {
    GoSettings::from_vars(|name| match name {
        "HOME" | "AppData" => Some(home.into()),
        name => vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.into()),
    })
}

#[test]
fn the_environment_comes_before_the_file() {
    for (vars, file, [goproxy, goprivate, gonoproxy]) in SET {
        let settings = set(home(file).path(), vars).unwrap();
        let expected = GoSettings::new(goproxy, goprivate, gonoproxy);
        assert_eq!(settings, expected, "{vars:?} {file:?}");
    }
}

#[test]
fn a_file_that_cannot_be_read_is_an_error() {
    let home = home("GOPRIVATE=a\n");
    let failed = |vars: &[(&str, &str)]| set(home.path(), vars).unwrap_err().to_string();
    // Go reads that below the current directory.
    assert!(failed(&[("GOENV", "go.env")]).contains("go.env: the path has to be absolute"));
    let dir = home.path().to_str().unwrap();
    assert!(failed(&[("GOENV", dir)]).contains(dir));
    let large = home.path().join("large");
    std::fs::write(&large, vec![b'\n'; MAX_FILE as usize + 1]).unwrap();
    assert!(failed(&[("GOENV", large.to_str().unwrap())]).contains("too large"));
    let odd = home.path().join("odd");
    std::fs::write(&odd, b"GOPRIVATE=\xff\n").unwrap();
    assert!(failed(&[("GOENV", odd.to_str().unwrap())]).contains("GOPRIVATE is not valid UTF-8"));
    #[cfg(unix)]
    {
        let link = home.path().join("link");
        let mut kinds = vec![
            home.path().to_owned(),
            "/dev/zero".into(),
            "/dev/../dev/null".into(),
        ];
        let pipe = home.path().join("pipe");
        let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        kinds.push(pipe);
        for path in kinds {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&path, &link).unwrap();
            for path in [&path, &link] {
                let error = failed(&[("GOENV", path.to_str().unwrap())]);
                assert!(error.contains("not a regular file"), "{error}");
            }
        }
        // Only this very path is empty, as for Go.
        let found = set(home.path(), &[("GOENV", "/dev/null")]).unwrap();
        assert_eq!(found, GoSettings::default());
        let good = home.path().join("good");
        std::fs::write(&good, "GOPRIVATE=b\n").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let found = set(home.path(), &[("GOENV", link.to_str().unwrap())]).unwrap();
        assert_eq!(found, GoSettings::new("", "b", ""));
    }
    // Nothing is below a file, as with `HOME=/dev/null`.
    let below = large.join("env");
    assert!(set(home.path(), &[("GOENV", below.to_str().unwrap())]).is_ok());
}

/// Print random patterns and names, with what `path.Match` says.
const MATCH: &str = r#"package main

import ("fmt"; "math/rand"; "path")

func main() {
	pattern := []string{"a", "b", "c", "-", ".", "/", "*", "?", "[", "]", "^", "\\", "é", "[a-b]", "[^a]", "*a", "[]"}
	name := []string{"a", "b", "c", "-", ".", "/", "é", "a", "b", "]", "^"}
	random := rand.New(rand.NewSource(7))
	pick := func(from []string, n int) (s string) {
		for i := random.Intn(n); i > 0; i-- { s += from[random.Intn(len(from))] }
		return
	}
	for i := 0; i < 400000; i++ {
		p, n := pick(pattern, 8), pick(name, 7)
		ok, err := path.Match(p, n)
		fmt.Printf("%s\t%s\t%v\t%v\n", p, n, ok, err != nil)
	}
}
"#;

/// What nobody is asked about: public modules, and never a private name that is
/// only listed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn approves_what_is_needed_and_not_private() {
    use crate::GoProxyRequest;
    let [lib, secret, old] = [
        ("example.org/lib", "v1.0.0"),
        ("corp.example/secret", "v1.0.0"),
        ("corp.example/old", "v1.0.0"),
    ];
    let vendor = GoProxyRequest::of(&[lib, secret, old], Some(&[lib.0]));
    let needs_secret = GoProxyRequest::of(&[lib, secret], Some(&[lib.0, secret.0]));
    let nobody_knows = GoProxyRequest::of(&[lib, old], None);
    let none = |_: &str, _: &str| false;
    let approve = |[proxy, private]: [&str; 2], requests: &[GoProxyRequest], granted: &[&str]| {
        let settings = GoSettings::new(proxy, private, "");
        let approved = settings.approve(requests, |path, _| granted.contains(&path));
        approved.map(|list| {
            let modules = list.modules().map(|(path, _)| path.to_owned());
            modules.collect::<Vec<_>>()
        })
    };
    let private = ["", "corp.example"];
    let all = [old.0, secret.0, lib.0];
    let vendor = std::slice::from_ref(&vendor);
    assert_eq!(approve(["", ""], vendor, &[]).unwrap(), all);
    assert_eq!(approve(private, vendor, &[]).unwrap(), [lib.0]);
    // Another output of the same build needs it.
    let both = [vendor[0].clone(), needs_secret];
    let refused = |result: Result<Vec<String>, GoRefusal>| result.unwrap_err().to_string();
    let error = refused(approve(private, &both, &[]));
    assert!(
        error.starts_with("corp.example/secret@v1.0.0 is private"),
        "{error}"
    );
    let error = refused(approve(private, &[nobody_knows], &[]));
    assert!(
        error.starts_with("corp.example/old@v1.0.0 is private"),
        "{error}"
    );
    // A grant is for one name.
    assert_eq!(
        approve(private, &both, &[secret.0]).unwrap(),
        [secret.0, lib.0]
    );
    assert_eq!(approve(["off", "["], vendor, &all).unwrap(), all);

    let error = refused(approve(["off", "corp.example"], vendor, &[]));
    assert!(error.contains("may learn the module name, run"), "{error}");
    let error = refused(approve(["off", ""], vendor, &[lib.0]));
    assert!(
        error.contains("may learn the 2 module names, run"),
        "{error}"
    );
    // Nothing of it would be sent.
    let one = approve(["off", "corp.example"], vendor, &[lib.0]);
    assert_eq!(one.unwrap(), [lib.0]);
    assert!(refused(approve(["", "["], vendor, &[])).contains("cannot read"));
    assert!(GoSettings::default().approve(&[], none).is_ok());
}

/// A host can only leave out modules of the request.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_host_allows_no_more_than_it_names() {
    use crate::{GoProxyRequest, PublicGoProxy};
    let [lib, old, other] = ["a.example/lib", "a.example/old", "a.example/other"];
    let version = "v1.0.0";
    let request = GoProxyRequest::of(&[(lib, version), (old, version)], Some(&[lib]));
    let allowed = PublicGoProxy::new([(lib, version), (other, version)]).unwrap();
    let mut policy = PublicGoProxy::default();
    policy.approve(&request, &allowed);
    assert_eq!(policy.modules().collect::<Vec<_>>(), [(lib, version)]);
}

/// Set `MISE_PKG_TEST_GO` to a `go` program. It sends nothing.
#[test]
#[ignore = "needs Go"]
fn go_agrees() {
    let go = std::env::var_os("MISE_PKG_TEST_GO").unwrap();
    let run = |home: &Path, vars: &[(&str, &str)], args: &[&str]| {
        let mut command = Command::new(&go);
        command.env_clear().current_dir(home).args(args);
        command.env("PATH", "/usr/bin:/bin").env("HOME", home);
        command.env("GOTOOLCHAIN", "local").env("GOPATH", home);
        let out = command.envs(vars.iter().copied()).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    for (vars, file, [goproxy, goprivate, gonoproxy]) in SET {
        let shown = run(
            home(file).path(),
            vars,
            &["env", NAMES[0], NAMES[1], NAMES[2]],
        );
        let or = |value: &&str, default: &str| match *value {
            "" => default.to_owned(),
            value => value.to_owned(),
        };
        let expected = [
            or(goproxy, "https://proxy.golang.org,direct"),
            goprivate.to_string(),
            or(gonoproxy, goprivate),
        ];
        assert_eq!(
            shown.lines().collect::<Vec<_>>(),
            expected,
            "{vars:?} {file:?}"
        );
    }
    let home = home("");
    let vars = |name: &str| (name == "HOME").then(|| home.path().into());
    let file = env_file(std::env::consts::OS, &vars).unwrap();
    let shown = run(home.path(), &[], &["env", "GOENV"]);
    assert_eq!(Path::new(shown.trim_end()), file);

    std::fs::write(home.path().join("main.go"), MATCH).unwrap();
    let cache = home.path().join("cache");
    let vars = [("GOCACHE", cache.to_str().unwrap()), ("GOPROXY", "off")];
    let mut matched = 0;
    for line in run(home.path(), &vars, &["run", "main.go"]).lines() {
        let [pattern, name, ok, malformed] =
            line.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let ours = Pattern::new(pattern);
        assert_eq!(ours.is_none().to_string(), malformed, "{line}");
        let chars: Vec<char> = name.chars().collect();
        let ours = ours.is_some_and(|pattern| pattern.matches_all(&chars));
        assert_eq!(ours.to_string(), ok, "{line}");
        matched += usize::from(ours);
    }
    assert!(matched > 5000, "{matched}");
}
