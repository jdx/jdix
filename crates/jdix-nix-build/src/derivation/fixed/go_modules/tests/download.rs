//! What `go mod download` writes, compared with a real Go in one test.
use super::*;
use crate::derivation::fixed::go_modules::download;

const DOWNLOADS: &str = "
-- example.org/new@v1.0.0/go.mod --
module example.org/new

go 1.17

require (
	example.org/deep v1.1.0
	example.org/unlisted v1.0.0
)
-- example.org/new@v1.0.0/new.go --
package new
-- example.org/old@v1.5.0/go.mod --
module example.org/old

require (
	example.org/deep v1.0.0
	example.org/excluded v1.0.0
	example.org/app v0.1.0
)
-- example.org/app@v0.1.0/go.mod --
module example.org/app

require example.org/oldest v0.9.0
-- example.org/oldest@v0.9.0/go.mod --
module example.org/oldest
-- example.org/deep@v1.0.0/go.mod --
module example.org/deep
-- example.org/deep@v1.1.0/go.mod --
module example.org/deep
-- example.org/excluded@v1.0.0/go.mod --
module example.org/excluded
-- example.org/unlisted@v1.0.0/go.mod --
module example.org/unlisted
-- example.org/Upper@v0.0.0-20200102030405-abcdefabcdef/go.mod --
module example.org/Upper
-- example.org/pre@v1.0.0-RC1/go.mod --
module example.org/pre
-- example.org/fork@v0.0.9/go.mod --
module example.org/fork
";

const MAIN_MOD: &str = "
require (
	example.org/new v1.0.0
	example.org/old v1.5.0
	example.org/deep v1.1.0 // indirect
	example.org/oldest v0.9.0 // indirect
	example.org/Upper v0.0.0-20200102030405-abcdefabcdef
	example.org/pre v1.0.0-RC1
	example.org/gone v1.0.0
	example.org/gone/too v1.0.0
	example.org/local v0.0.0
)
exclude example.org/excluded v1.0.0
replace (
	example.org/gone => example.org/fork v0.0.9
	example.org/gone/too v1.0.0 => example.org/fork v0.0.9
	example.org/local => ./local
)
";

const UPPER: &str = "example.org/!upper/@v/v0.0.0-20200102030405-abcdefabcdef";

/// The proxy, with metadata like that of the public one.
fn proxy() -> (BTreeMap<String, Vec<u8>>, String) {
    let (mut proxy, sums) = proxy_of(DOWNLOADS);
    for (path, info) in [
        (
            "example.org/new/@v/v1.0.0",
            r#"{"Version":"v1.0.0","Time":"2021-02-03T04:05:06Z","Origin":{"VCS":"git","URL":"https://example.org/new","Subdir":"a/b","Hash":"0123","TagPrefix":"p/","TagSum":"t1:x","Ref":"refs/tags/v1.0.0","RepoSum":"r1:x"},"More":1}"#,
        ),
        (
            UPPER,
            r#"{ "Version": "v0.0.0-20200102030405-abcdefabcdef", "Time": "2020-01-02T03:04:05.67Z", "Origin": {"VCS":"git", "Ref":"refs/heads/main", "Hash":"abcdefabcdef"} }"#,
        ),
        (
            "example.org/old/@v/v1.5.0",
            r#"{"Version":"v1.5.0","Time":"2019-01-01T00:00:00Z","Origin":{}}"#,
        ),
    ] {
        proxy.insert(format!("{path}.info"), info.into());
    }
    (proxy, sums)
}

struct Download {
    case: Case,
    proxy: BTreeMap<String, Vec<u8>>,
}

type Files = BTreeMap<String, Vec<u8>>;

impl Download {
    fn new(go: u32, directive: &str) -> Self {
        let mut case = Case::with_go(go, &format!("{directive}{MAIN_MOD}"));
        let (proxy, sums) = proxy();
        case.modules.command = Command::Download;
        case.policy = approved_in(DOWNLOADS);
        case.write("go.sum", &sums);
        case.write(
            "local/go.mod",
            "module example.org/local\n\nrequire example.org/oldest v0.9.0\n",
        );
        Self { case, proxy }
    }

    /// The files, and the modules whose metadata has no hash.
    fn run(&mut self) -> Result<(Files, Vec<String>), String> {
        let out = self.case.dir.path().join("out");
        let _ = fs::remove_dir_all(&out);
        let (proxy, requests) = (&self.proxy, &mut self.case.requests);
        requests.clear();
        let mut upstream = Upstream::Get(Box::new(|url: &str| {
            let path = url.strip_prefix("https://proxy.golang.org/").unwrap();
            requests.push(path.to_owned());
            let body = proxy.get(path).ok_or(io::ErrorKind::NotFound)?.clone();
            Ok(Box::new(Cursor::new(body)) as Box<dyn io::Read>)
        }));
        let source = self.case.dir.path().join("src");
        let (modules, policy) = (&self.case.modules, &self.case.policy);
        let result = download::download(modules, &source, &out, policy, &mut upstream);
        result
            .map(|modules| (contents(&out), modules))
            .map_err(|stop| match stop {
                Stop::Reason(reason) | Stop::Limit(reason) => reason,
                Stop::Unapproved(module) => format!("unapproved {module}"),
                Stop::Error(error) => error.to_string(),
            })
    }
}

fn contents(root: &Path) -> Files {
    let mut files = Files::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                files.insert(name.to_owned(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

#[test]
fn downloads_the_modules_and_the_graph() {
    let mut case = Download::new(25, "go 1.24\n");
    let (files, modules) = case.run().unwrap();
    let names: Vec<_> = files.keys().map(String::as_str).collect();
    let full = |path: &str| {
        ["info", "lock", "mod", "zip", "ziphash"].map(|kind| format!("example.org/{path}.{kind}"))
    };
    let mut expected: Vec<_> = [
        "!upper/@v/v0.0.0-20200102030405-abcdefabcdef",
        "deep/@v/v1.1.0",
        "fork/@v/v0.0.9",
        "new/@v/v1.0.0",
        "old/@v/v1.5.0",
        "oldest/@v/v0.9.0",
        "pre/@v/v1.0.0-!r!c1",
    ]
    .into_iter()
    .flat_map(full)
    .collect();
    let list = |name| format!("example.org/{name}/@v/list");
    expected.extend(
        [
            "!upper", "deep", "fork", "new", "old", "oldest", "pre", "app",
        ]
        .map(list),
    );
    // `old` does not list what it needs indirectly, so Go reads those files, but
    // no archives. It does not look for `unlisted`, which `new` lists.
    expected.push("example.org/deep/@v/v1.0.0.mod".into());
    expected.push("example.org/app/@v/v0.1.0.mod".into());
    expected.sort();
    assert_eq!(names, expected);

    let text = |name: &str| String::from_utf8(files[name].clone()).unwrap();
    assert_eq!(text("example.org/deep/@v/list"), "v1.0.0\nv1.1.0\n");
    assert_eq!(text("example.org/pre/@v/list"), "");
    assert_eq!(text("example.org/new/@v/v1.0.0.lock"), "");
    let sums = fs::read_to_string(case.case.source().join("go.sum")).unwrap();
    let hash = text("example.org/new/@v/v1.0.0.ziphash");
    assert!(sums.contains(&format!("example.org/new v1.0.0 {hash}\n")));
    let zip = "example.org/new/@v/v1.0.0.zip";
    assert_eq!(files[zip], case.proxy[zip]);
    assert_eq!(
        text("example.org/oldest/@v/v0.9.0.info"),
        r#"{"Version":"v0.9.0","Time":"0001-01-01T00:00:00Z"}"#
    );

    // Each request once, and metadata only of the modules that are downloaded.
    let requests: BTreeSet<_> = case.case.requests.iter().cloned().collect();
    assert_eq!(requests.len(), case.case.requests.len());
    let infos = requests.iter().filter(|path| path.ends_with(".info"));
    assert_eq!((infos.count(), modules.len()), (7, 7));
    assert!(modules.contains(&"example.org/fork@v0.0.9".to_owned()));
    assert!(download::unpinned(&modules).contains("example.org/fork@v0.0.9, example.org/new@"));
}

#[test]
fn metadata_has_the_form_of_each_go() {
    let info = |go, name: &str| {
        let version = name.rsplit('/').next().unwrap();
        download::info(&proxy().0[&format!("{name}.info")], version, go).unwrap()
    };
    let new = "example.org/new/@v/v1.0.0";
    let start = r#"{"Version":"v1.0.0","Time":"2021-02-03T04:05:06Z""#;
    let origin = r#","Origin":{"VCS":"git","URL":"https://example.org/new","Subdir":"a/b","#;
    let (hash, tag) = (r#""Hash":"0123""#, r#""Ref":"refs/tags/v1.0.0""#);
    let sum = r#""RepoSum":"r1:x""#;
    for (go, expected) in [
        (18, format!("{start}}}")),
        (19, format!("{start}{origin}{tag},{hash},{sum}}}}}")),
        (21, format!("{start}{origin}{tag},{hash},{sum}}}}}")),
        (22, format!("{start}{origin}{hash},{tag},{sum}}}}}")),
        (26, format!("{start}{origin}{hash},{tag}}}}}")),
    ] {
        assert_eq!(info(go, new), expected, "{go}");
    }
    assert_eq!(
        info(25, UPPER),
        r#"{"Version":"v0.0.0-20200102030405-abcdefabcdef","Time":"2020-01-02T03:04:05.67Z","Origin":{"VCS":"git","Hash":"abcdefabcdef"}}"#
    );
    for version in [
        "v0.0.0-20200102030405-abcdefabcdef",
        "v1.2.4-0.20200102030405-abcdefabcdef",
        "v1.2.3-pre.0.20200102030405-abcdefabcdef",
        "v2.0.1-0.20200102030405-abcdefabcdef+incompatible",
    ] {
        let text = format!(r#"{{"Version":"{version}","Origin":{{"Ref":"x"}}}}"#);
        let info = download::info(text.as_bytes(), version, 25).unwrap();
        assert!(info.ends_with(r#""Origin":{}}"#), "{info}");
    }
    for version in [
        "v1.2.0-20200102030405-abcdefabcdef",
        "v1.2.3-pre.20200102030405-abcdefabcdef",
        "v1.2.3-rc.1",
        "v1.2.3",
    ] {
        let text = format!(r#"{{"Version":"{version}","Origin":{{"Ref":"x"}}}}"#);
        let info = download::info(text.as_bytes(), version, 25).unwrap();
        assert!(info.ends_with(r#""Origin":{"Ref":"x"}}"#), "{info}");
    }
}

#[test]
fn refuses_metadata_that_go_would_write_differently() {
    for (text, reason) in [
        ("[]", "is not the metadata"),
        ("{}", "is not the metadata"),
        (r#"{"Version":"v1.0.1"}"#, "is not for version v1.0.0"),
        (
            r#"{"Version":"v1.0.0","Time":"2021-02-03T04:05:06+01:00"}"#,
            "unsupported time",
        ),
        (
            r#"{"Version":"v1.0.0","Time":"2021-02-03T04:05:06.10Z"}"#,
            "unsupported time",
        ),
        (
            r#"{"Version":"v1.0.0","Origin":{"URL":"a\"b"}}"#,
            "unsupported URL",
        ),
        (
            r#"{"Version":"v1.0.0","Origin":{"URL":"a&b"}}"#,
            "unsupported URL",
        ),
    ] {
        let error = download::info(text.as_bytes(), "v1.0.0", 25).unwrap_err();
        assert!(error.contains(reason), "{text}: {error}");
    }
    let mut case = Download::new(25, "go 1.24\n");
    let info = "example.org/new/@v/v1.0.0.info";
    let long = format!(r#"{{"Version":"v1.0.0"{}}}"#, " ".repeat(64 << 10));
    case.proxy.insert(info.into(), long.into());
    assert!(case.run().unwrap_err().contains("exceeds the limits"));
}

/// Without a hash or an approval nothing of the module is requested.
#[test]
fn downloads_only_what_go_sum_and_the_host_allow() {
    let without = |line: &str| {
        let (_, sums) = proxy();
        let lines = sums.lines().filter(|text| !text.starts_with(line));
        lines.map(|line| format!("{line}\n")).collect::<String>()
    };
    for (line, reason, refused) in [
        (
            "example.org/new v1.0.0 ",
            "go.sum has no hash for example.org/new@v1.0.0",
            vec!["zip", "info"],
        ),
        (
            "example.org/new v1.0.0/go.mod ",
            "go.sum has no hash for the go.mod of example.org/new@v1.0.0",
            vec!["mod", "zip", "info"],
        ),
    ] {
        let mut case = Download::new(25, "go 1.24\n");
        case.case.write("go.sum", &without(line));
        let error = case.run().unwrap_err();
        assert!(error.contains(reason), "{error}");
        for kind in refused {
            let path = format!("example.org/new/@v/v1.0.0.{kind}");
            assert!(!case.case.requests.contains(&path), "{path}");
        }
    }

    let mut case = Download::new(25, "go 1.24\n");
    let others = DOWNLOADS.replace("example.org/new@", "example.org/other@");
    case.case.policy = approved_in(&others);
    assert_eq!(case.run().unwrap_err(), "unapproved example.org/new@v1.0.0");
    assert!(!case.case.requests.iter().any(|path| path.contains("new")));

    for kind in ["zip", "mod"] {
        let mut case = Download::new(25, "go 1.24\n");
        let path = format!("example.org/new/@v/v1.0.0.{kind}");
        let other = case.proxy[&format!("example.org/deep/@v/v1.1.0.{kind}")].clone();
        case.proxy.insert(path, other);
        assert!(case.run().is_err(), "{kind}");
        let info = "example.org/new/@v/v1.0.0.info".to_owned();
        assert!(!case.case.requests.contains(&info), "{kind}");
    }
}

#[test]
fn stops_where_go_would_not_download_what_go_mod_says() {
    let mut case = Download::new(25, "go 1.24\n");
    let older = MAIN_MOD.replace("deep v1.1.0", "deep v1.0.0");
    let older = format!("module example.org/app\ngo 1.24\n{older}");
    case.case.write("go.mod", &older);
    let error = case.run().unwrap_err();
    assert!(
        error.contains("requires example.org/deep@v1.0.0, but"),
        "{error}"
    );
    case.case
        .write("go.mod", "module example.org/app\ngo 1.24\n");
    assert!(
        case.run()
            .unwrap_err()
            .contains("no dependencies to download")
    );
}

#[test]
#[ignore = "requires MISE_PKG_TEST_GO with the path of Go 1.16 or newer"]
fn downloads_what_go_downloads() {
    let go = std::env::var_os("MISE_PKG_TEST_GO").unwrap();
    let version = std::process::Command::new(&go)
        .args(["env", "GOVERSION"])
        .env("GOTOOLCHAIN", "local")
        .output();
    let version = String::from_utf8(version.unwrap().stdout).unwrap();
    let minor: u32 = version.split('.').nth(1).unwrap().trim().parse().unwrap();
    for directive in ["go 1.20\n", "go 1.17\n", "go 1.16\n", "go 1.13\n"] {
        let mut case = Download::new(minor, directive);
        let shared = tempfile::tempdir().unwrap();
        for (path, bytes) in &case.proxy {
            let file = shared.path().join("proxy").join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        let (ours, _) = case.run().unwrap();
        let output = std::process::Command::new(&go)
            .args(["mod", "download"])
            .current_dir(case.case.source())
            .env_clear()
            .env("HOME", shared.path())
            .env("GOTOOLCHAIN", "local")
            .env("GONOSUMDB", "*")
            .env("GOFLAGS", "-modcacherw")
            .env(
                "GOPROXY",
                format!("file://{}/proxy", shared.path().display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{directive}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let theirs = contents(&shared.path().join("go/pkg/mod/cache/download"));
        let names = |files: &Files| files.keys().cloned().collect::<Vec<_>>();
        assert_eq!(names(&ours), names(&theirs), "{directive}");
        for (name, bytes) in &theirs {
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            assert!(
                ours[name] == *bytes,
                "{directive}{name}: {} {}",
                text(&ours[name]),
                text(bytes)
            );
        }
    }
}
