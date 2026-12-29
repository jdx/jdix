use super::budget::{Budget, ITEM, MAX_PATH, OPEN, STEP};
use super::*;
use crate::derivation::fixed::Upstream;
use crate::derivation::fixed::go_proxy::GoModule;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::PathBuf;
use std::rc::Rc;
use zip::{ZipWriter, write::SimpleFileOptions};

mod download;
mod patches;

/// The files of every module, each after a line with its version and path.
const MODULES: &str = r#"
-- example.org/a@v1.2.0/go.mod --
module example.org/a

go 1.18

require (
	example.org/b v1.1.0
	example.org/testonly v1.0.0
)
-- example.org/a@v1.2.0/LICENSE --
license of a
-- example.org/a@v1.2.0/a.go --
// Package a is described here.
package a

import (
	"embed"
	_ "example.org/b/sub"
	"fmt"
)

//go:embed data/*.txt "with space.txt"
//go:embed all:tree
var files embed.FS

func A() { fmt.Println(files) }
-- example.org/a@v1.2.0/a_windows.go --
package a

import _ "example.org/win/deep/er"
-- example.org/a@v1.2.0/a_test.go --
package a

import _ "example.org/testonly"
-- example.org/a@v1.2.0/generate.go --
//go:build ignore

package main

import _ "example.org/nowhere"
-- example.org/a@v1.2.0/old.go --
// +build ignore

package main
-- example.org/a@v1.2.0/both.go --
//go:build linux && !linux

package a
-- example.org/a@v1.2.0/cgo.go --
//go:build cgo && (darwin || !go1.5)

package a

import "C"
-- example.org/a@v1.2.0/asm.s --
TEXT
-- example.org/a@v1.2.0/_hidden.go --
package broken import
-- example.org/a@v1.2.0/syntax_error.txt --
text
-- example.org/a@v1.2.0/with space.txt --
space
-- example.org/a@v1.2.0/data/one.txt --
one
-- example.org/a@v1.2.0/data/two.md --
two
-- example.org/a@v1.2.0/tree/.hidden --
hidden
-- example.org/a@v1.2.0/tree/deep/_under --
under
-- example.org/a@v1.2.0/tree/deep/file --
file
-- example.org/a@v1.2.0/unused/unused.go --
package unused
-- example.org/a@v1.2.0/used/used.go --
package used
-- example.org/a@v1.2.0/used/used_test.go --
package used

import (
	_ "embed"
)

//go:embed testdata/golden
var golden string
-- example.org/a@v1.2.0/used/testdata/golden --
golden
-- example.org/a@v1.1.0/go.mod --
module example.org/a

go 1.18
-- example.org/a@v1.1.0/a.go --
package a
-- example.org/b@v1.1.0/go.mod --
module example.org/b

require example.org/win v1.4.0
-- example.org/b@v1.1.0/b.go --
package b
-- example.org/b@v1.1.0/NOTICE --
notice of b
-- example.org/b@v1.1.0/COPYING.md --
copying of b
-- example.org/b@v1.1.0/sub/sub.go --
package sub
-- example.org/b@v1.1.0/sub/go.sum --
a sum
-- example.org/win@v1.4.0/go.mod --
module example.org/win

go 1.20
-- example.org/win@v1.4.0/PATENTS --
patents of win
-- example.org/win@v1.4.0/deep/LICENSE.txt --
license of deep
-- example.org/win@v1.4.0/deep/LICENSES/x --
not copied
-- example.org/win@v1.4.0/deep/er/er.go --
package er

import _ "appengine/urlfetch"
-- example.org/win@v1.3.0/go.mod --
module example.org/win
-- example.org/win@v1.3.0/deep/er/er.go --
package er
-- example.org/win/deep@v0.1.0/go.mod --
module example.org/win/deep
-- example.org/win/deep@v0.1.0/other.go --
package deep
-- example.org/win/deep@v0.2.0/go.mod --
module example.org/win/deep
-- example.org/win/deep@v0.2.0/er/er.go --
package er
-- example.org/testonly@v1.0.0/go.mod --
module example.org/testonly
-- example.org/testonly@v1.0.0/testonly.go --
package testonly
-- example.org/Upper/v2@v2.0.0-pre.1/go.mod --
module example.org/Upper/v2

go 1.17
-- example.org/Upper/v2@v2.0.0-pre.1/lib/lib.go --
package lib
-- example.org/old@v3.0.0+incompatible/go.mod --
module example.org/old
-- example.org/old@v3.0.0+incompatible/old.go --
package old
-- example.org/fork@v0.0.9/go.mod --
module example.org/fork

go 1.15
-- example.org/fork@v0.0.9/old.go --
package old
-- example.org/fork@v0.0.9/fork.txt --
fork
-- example.org/cmd@v1.0.0/go.mod --
module example.org/cmd
-- example.org/cmd@v1.0.0/run/main.go --
package main

func main() {}
"#;

/// The main module without its `go.mod`.
const MAIN: &str = r#"
-- main.go --
package main

import (
	_ "example.org/Upper/v2/lib"
	_ "example.org/a"
	_ "example.org/app/internal"
	"example.org/old"
)

func main() {}
-- main_test.go --
package main

import _ "example.org/testonly"
-- internal/internal.go --
package internal

import _ "example.org/a/used"
-- local/go.mod --
module example.org/local

go 1.19
-- local/pkg/pkg.go --
package pkg
-- local/pkg/pkg_test.go --
package pkg

import _ "example.org/nowhere"
-- local/AUTHORS --
authors of local
-- nested/go.mod --
module example.org/nested
-- nested/nested.go --
package nested

import _ "example.org/nowhere"
-- _tools/tools.go --
package tools

import _ "example.org/nowhere"
-- cmd/x/testdata/x.go --
package x

import _ "example.org/nowhere"
-- cmd/x/main.go --
package main

import _ "example.org/local/pkg"

func main() {}
-- cmd/x/ignored.go --
//go:build ignore

package main

import _ "example.org/nowhere"
"#;

const REQUIRED: &str = "
require (
	example.org/a v1.2.0
	example.org/b v1.1.0 // indirect
	example.org/local v0.0.0
	example.org/old v3.0.0+incompatible
	\"example.org/Upper/v2\" v2.0.0-pre.1
	example.org/testonly v1.0.0
	example.org/win v1.4.0 // indirect
	example.org/win/deep v0.1.0 // indirect
)
replace (
	example.org/local => ./local
	example.org/old v3.0.0+incompatible => example.org/fork v0.0.9
	example.org/none v1.0.0 => ../none
	example.org/any => example.org/fork v0.0.9
)
";

fn files(text: &str) -> Vec<(String, String)> {
    let mut files = Vec::<(String, String)>::new();
    for line in text.split_inclusive('\n') {
        let name = line
            .strip_prefix("-- ")
            .and_then(|line| line.strip_suffix(" --\n"));
        match (name, files.last_mut()) {
            (Some(name), _) => files.push((name.into(), String::new())),
            (None, Some((_, text))) => text.push_str(line),
            (None, None) => {}
        }
    }
    files
}

/// What the files say for a Go that does not know `//go:build` lines or
/// patterns with `all:`.
fn for_go(minor: u32, text: &str) -> String {
    if minor >= 18 {
        return text.to_owned();
    }
    let mut text = text.replace("//go:embed all:tree", "//go:embed tree");
    for (build, plus) in [
        ("ignore", "// +build ignore\n"),
        ("linux && !linux", "// +build linux\n// +build !linux\n"),
        (
            "cgo && (darwin || !go1.5)",
            "// +build cgo\n// +build darwin !go1.5\n",
        ),
    ] {
        let line = format!("//go:build {build}\n");
        text = text.replace(&line, &format!("{line}{plus}"));
    }
    text
}

/// The proxy's files by their path in it, and a `go.sum` for all of them.
fn proxy() -> (BTreeMap<String, Vec<u8>>, String) {
    proxy_for(25)
}

fn proxy_for(minor: u32) -> (BTreeMap<String, Vec<u8>>, String) {
    proxy_of(&for_go(minor, MODULES))
}

fn proxy_of(modules: &str) -> (BTreeMap<String, Vec<u8>>, String) {
    let texts = files(modules);
    let mut modules = BTreeMap::<(String, String), Vec<(String, String)>>::new();
    for (name, text) in texts {
        let (path, rest) = name.split_once('@').unwrap();
        let (version, _) = rest.split_once('/').unwrap();
        let module = (path.to_owned(), version.to_owned());
        modules.entry(module).or_default().push((name, text));
    }
    let mut proxy = BTreeMap::new();
    let mut sums = String::new();
    for ((path, version), files) in modules {
        let module = GoModule::new(&path, &version).unwrap();
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in &files {
            let options = SimpleFileOptions::default();
            zip.start_file(name.as_str(), options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
            if name.ends_with("/go.mod") {
                let sum = sum("go.mod", text);
                sums += &format!("{path} {version}/go.mod {sum}\n");
                let at = module.proxy_path();
                proxy.insert(format!("{at}.mod"), text.clone().into_bytes());
                let info = format!("{{\"Version\":\"{version}\"}}");
                proxy.insert(format!("{at}.info"), info.into_bytes());
            }
        }
        let zip = zip.finish().unwrap().into_inner();
        let mut names: Vec<_> = files.iter().collect();
        names.sort();
        let lines = names.iter().map(|(name, text)| line(name, text));
        sums += &format!("{path} {version} {}\n", h1(&lines.collect::<String>()));
        proxy.insert(format!("{}.zip", module.proxy_path()), zip);
    }
    (proxy, sums)
}

fn line(name: &str, text: &str) -> String {
    format!("{}  {name}\n", hex::encode(Sha256::digest(text)))
}

fn h1(lines: &str) -> String {
    use base64::prelude::*;
    format!("h1:{}", BASE64_STANDARD.encode(Sha256::digest(lines)))
}

fn sum(name: &str, text: &str) -> String {
    h1(&line(name, text))
}

fn approved() -> PublicGoProxy {
    approved_in(MODULES)
}

fn approved_in(modules: &str) -> PublicGoProxy {
    let names: BTreeSet<_> = files(modules)
        .into_iter()
        .map(|(name, _)| {
            let (path, rest) = name.split_once('@').unwrap();
            let version = rest.split('/').next().unwrap();
            (path.to_owned(), version.to_owned())
        })
        .collect();
    PublicGoProxy::new(names.iter().map(|(a, b)| (a.as_str(), b.as_str()))).unwrap()
}

struct Case {
    dir: tempfile::TempDir,
    modules: GoModules,
    policy: PublicGoProxy,
    requests: Vec<String>,
}

impl Case {
    fn new(go_mod: &str) -> Self {
        Self::with_go(25, go_mod)
    }

    fn with_go(minor: u32, go_mod: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let case = Self {
            dir,
            modules: GoModules {
                command: Command::Vendor,
                src: SourceInput {
                    input: Input::Source(String::new()),
                    name: String::new(),
                },
                dir: String::new(),
                patches: Vec::new(),
                patch_dir: String::new(),
                delete_vendor: false,
                ignore_workspace: false,
                go: Some(minor),
                hooks: Vec::new(),
            },
            policy: approved(),
            requests: Vec::new(),
        };
        for (name, text) in files(&for_go(minor, MAIN)) {
            case.write(&name, &text);
        }
        case.write("go.mod", &format!("module example.org/app\n{go_mod}"));
        case.write("go.sum", &proxy_for(minor).1);
        case
    }

    fn source(&self) -> PathBuf {
        self.dir.path().join("src")
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.source().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn vendor(&mut self) -> Result<BTreeMap<String, String>, String> {
        self.vendor_within(&Rc::new(Budget::new()))
    }

    fn vendor_within(&mut self, budget: &Rc<Budget>) -> Result<BTreeMap<String, String>, String> {
        let (proxy, _) = proxy_for(self.modules.go.unwrap_or(25));
        let out = self.dir.path().join("out");
        let _ = fs::remove_dir_all(&out);
        let requests = &mut self.requests;
        requests.clear();
        let mut upstream = Upstream::Get(Box::new(|url: &str| {
            let path = url.strip_prefix("https://proxy.golang.org/").unwrap();
            requests.push(path.to_owned());
            let body = proxy.get(path).ok_or(io::ErrorKind::NotFound)?.clone();
            Ok(Box::new(Cursor::new(body)) as Box<dyn io::Read>)
        }));
        let source = self.dir.path().join("src");
        let result = vendor::vendor_within(
            &self.modules,
            &source,
            &out,
            &self.policy,
            &mut upstream,
            budget.clone(),
        );
        result.map(|()| tree(&out)).map_err(|stop| match stop {
            Stop::Reason(reason) | Stop::Limit(reason) => reason,
            Stop::Unapproved(module) => format!("unapproved {module}"),
            Stop::Error(error) => error.to_string(),
        })
    }
}

/// The files below `root` with their contents, and its empty directories.
fn tree(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        let mut empty = true;
        for entry in fs::read_dir(&dir).unwrap() {
            empty = false;
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            files.insert(name.to_owned(), fs::read_to_string(&path).unwrap());
        }
        if empty {
            let name = dir.strip_prefix(root).unwrap().to_str().unwrap();
            files.insert(format!("{name}/"), String::new());
        }
    }
    files
}

/// `go` directives for which Go vendors differently.
fn cases() -> Vec<(&'static str, String)> {
    let tool = "tool example.org/cmd/run\nrequire example.org/cmd v1.0.0\n";
    let ignore = "ignore (\n\t./cmd\n\tnested\n)\n";
    // Before Go 1.17 what only another module needs is not listed.
    let old = REQUIRED
        .replace("\texample.org/win v1.4.0 // indirect\n", "")
        .replace("\texample.org/b v1.1.0 // indirect\n", "");
    vec![
        ("tool", format!("go 1.24\n{tool}{REQUIRED}")),
        ("ignore", format!("go 1.25.0\n{ignore}{REQUIRED}")),
        ("1.22", format!("go 1.22\n{REQUIRED}")),
        ("1.21", format!("go 1.21\n{REQUIRED}")),
        ("1.17", format!("go 1.17\n{REQUIRED}")),
        ("1.16", format!("go 1.16\n{old}")),
        ("1.13", format!("go 1.13\n{old}")),
        ("none", old),
    ]
}

/// Compare with a real Go, which reads the same modules from files.
#[test]
#[ignore = "requires MISE_PKG_TEST_GO with the path of Go 1.16 or newer"]
fn vendors_what_go_vendors() {
    let go = std::env::var_os("MISE_PKG_TEST_GO").unwrap();
    let version = std::process::Command::new(&go)
        .args(["env", "GOVERSION"])
        .env("GOTOOLCHAIN", "local")
        .output();
    let version = String::from_utf8(version.unwrap().stdout).unwrap();
    let minor: u32 = version.split('.').nth(1).unwrap().trim().parse().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let mut versions = BTreeMap::<String, String>::new();
    for (path, bytes) in proxy_for(minor).0 {
        let file = shared.path().join("proxy").join(&path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
        if let Some((module, version)) = path.split_once("/@v/")
            && let Some(version) = version.strip_suffix(".info")
        {
            *versions.entry(module.to_owned()).or_default() += &format!("{version}\n");
        }
    }
    for (module, list) in versions {
        let file = shared.path().join("proxy").join(module).join("@v/list");
        fs::write(file, list).unwrap();
    }
    let mut different = Vec::new();
    for (name, go_mod) in cases() {
        let needs = match name {
            "tool" => 24,
            "ignore" => 25,
            _ => 22,
        };
        // Older ones have no newer language version to vendor for.
        if minor < needs && !matches!(name, "1.21" | "1.17" | "1.16" | "1.13" | "none") {
            continue;
        }
        // Refused, see below.
        let refused = match minor {
            16..=20 => name == "none",
            _ => false,
        };
        if refused {
            continue;
        }
        let mut case = Case::with_go(minor, &go_mod);
        let ours = case.vendor();
        let output = std::process::Command::new(&go)
            .args(["mod", "vendor"])
            .current_dir(case.source())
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
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let theirs = tree(&case.source().join("vendor"));
        if ours.as_ref() != Ok(&theirs) {
            different.push(format!("{name}\nours: {ours:#?}\ntheirs: {theirs:#?}"));
        }
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
}

fn go_1_22() -> String {
    format!("go 1.22\n{REQUIRED}")
}

/// `vendors_what_go_vendors` shows that Go writes the same files.
#[test]
fn vendors_the_packages_that_are_imported() {
    let mut case = Case::new(&go_1_22());
    let mut vendored = case.vendor().unwrap();
    let list = "\
# example.org/Upper/v2 v2.0.0-pre.1
## explicit; go 1.17
example.org/Upper/v2/lib
# example.org/a v1.2.0
## explicit; go 1.18
example.org/a
example.org/a/used
# example.org/b v1.1.0
## explicit
example.org/b/sub
# example.org/local v0.0.0 => ./local
## explicit; go 1.19
example.org/local/pkg
# example.org/old v3.0.0+incompatible => example.org/fork v0.0.9
## explicit; go 1.15
example.org/old
# example.org/testonly v1.0.0
## explicit
example.org/testonly
# example.org/win v1.4.0
## explicit; go 1.20
example.org/win/deep/er
# example.org/win/deep v0.1.0
## explicit
# example.org/local => ./local
# example.org/none v1.0.0 => ../none
# example.org/any => example.org/fork v0.0.9
";
    assert_eq!(vendored.remove("modules.txt").as_deref(), Some(list));
    let names = [
        "Upper/v2/lib/lib.go",
        "a/LICENSE",
        "a/_hidden.go",
        "a/a.go",
        "a/a_windows.go",
        "a/asm.s",
        "a/both.go",
        "a/cgo.go",
        "a/data/one.txt",
        "a/syntax_error.txt",
        "a/tree/.hidden",
        "a/tree/deep/_under",
        "a/tree/deep/file",
        "a/used/used.go",
        "a/with space.txt",
        "b/COPYING.md",
        "b/NOTICE",
        "b/sub/sub.go",
        "local/AUTHORS",
        "local/pkg/pkg.go",
        "old/fork.txt",
        "old/old.go",
        "testonly/testonly.go",
        "win/PATENTS",
        "win/deep/LICENSE.txt",
        "win/deep/er/er.go",
    ];
    let names = names.map(|name| format!("example.org/{name}"));
    assert_eq!(vendored.keys().collect::<Vec<_>>(), Vec::from_iter(&names));
    let modules: BTreeMap<_, _> = files(MODULES).into_iter().collect();
    for (name, module) in [
        ("a/a.go", "a@v1.2.0/a.go"),
        ("old/old.go", "fork@v0.0.9/old.go"),
        ("win/deep/er/er.go", "win@v1.4.0/deep/er/er.go"),
    ] {
        let module = format!("example.org/{module}");
        assert_eq!(vendored[&format!("example.org/{name}")], modules[&module]);
    }
    // Each file is asked for once, and those of unused versions never.
    let mut requests = case.requests.clone();
    requests.sort();
    requests.dedup();
    assert_eq!(requests.len(), case.requests.len());
    assert!(!requests.iter().any(|path| path.contains("v1.3.0")));

    // No package can be in this module, so only its `go.mod` is needed.
    let mut case = Case::new(&format!("{}require example.org/cmd v1.0.0\n", go_1_22()));
    case.vendor().unwrap();
    let requests = case.requests.iter();
    let of_cmd: Vec<_> = requests.filter(|path| path.contains("/cmd/")).collect();
    assert_eq!(of_cmd, ["example.org/cmd/@v/v1.0.0.mod"]);
}

#[test]
fn asks_the_proxy_only_for_approved_modules() {
    let mut case = Case::new(&go_1_22());
    case.policy = PublicGoProxy::default();
    let unapproved = case.vendor().unwrap_err();
    assert!(unapproved.starts_with("unapproved example.org/"));
    assert!(case.requests.is_empty(), "{:?}", case.requests);

    case.policy = PublicGoProxy::new([("example.org/a", "v1.2.0")]).unwrap();
    assert!(case.vendor().unwrap_err().starts_with("unapproved "));
    let only_a = |path: &String| path.starts_with("example.org/a/@v/v1.2.0.");
    assert!(case.requests.iter().all(only_a), "{:?}", case.requests);
}

/// The hash of `line` in the `go.sum`, replaced by one of nothing.
fn wrong_sum(module: &str) -> String {
    let (_, sums) = proxy();
    let lines = sums.lines().map(|line| match line.strip_prefix(module) {
        Some(_) => format!("{module}{}\n", h1("")),
        None => format!("{line}\n"),
    });
    lines.collect()
}

#[test]
fn stops_where_go_or_the_builder_would() {
    let sums = proxy().1;
    let without = |module: &str| {
        let lines = sums.lines().filter(|line| !line.starts_with(module));
        lines.map(|line| format!("{line}\n")).collect::<String>()
    };
    let deep = go_1_22().replace("win/deep v0.1.0", "win/deep v0.2.0");
    let import = |path: &str| format!("package main\nimport _ \"{path}\"\n");
    let nothing = "module example.org/app\ngo 1.22\n".to_owned();
    for (name, text, reason) in [
        (
            "go.sum",
            without("example.org/a v1.2.0 "),
            "go.sum has no hash for example.org/a@v1.2.0",
        ),
        (
            "go.sum",
            wrong_sum("example.org/a v1.2.0 "),
            "https://proxy.golang.org/example.org/a/@v/v1.2.0.zip does not match its hash in go.sum",
        ),
        (
            "go.sum",
            wrong_sum("example.org/a v1.2.0/go.mod "),
            "https://proxy.golang.org/example.org/a/@v/v1.2.0.mod does not match its hash in go.sum",
        ),
        (
            "go.mod",
            format!("module example.org/app\n{deep}"),
            "more than one module has the package example.org/win/deep/er",
        ),
        (
            "new.go",
            import("example.org/nowhere"),
            "no required module has the package example.org/nowhere",
        ),
        (
            "new.go",
            import("example.org/none/x"),
            "no required module has the package example.org/none/x",
        ),
        (
            "go.mod",
            format!("module example.org/app\n{}", go_1_22()).replace("=> ./local", "=> ../local"),
            "the replacement ../local is no directory",
        ),
        (
            "go.mod",
            nothing,
            "no required module has the package example.org/",
        ),
        (
            "vendor/modules.txt",
            String::new(),
            "src has a vendor directory",
        ),
        (
            "go.work",
            "go 1.22\nuse .\n".to_owned(),
            "the workspace go.work is unsupported",
        ),
    ] {
        let mut case = Case::new(&go_1_22());
        case.write(name, &text);
        let stop = case.vendor().unwrap_err();
        assert!(stop.starts_with(reason), "{name}: {stop}");
    }

    // Both a main module's file and that of a replacement have a limit, and so
    // does every Go file.
    for (name, limit) in [("go.mod", 16), ("local/go.mod", 16), ("main.go", 64)] {
        let mut case = Case::new(&go_1_22());
        let mut file = fs::OpenOptions::new();
        let file = file.write(true).open(case.source().join(name)).unwrap();
        file.set_len((limit << 20) + 1).unwrap();
        let stop = case.vendor().unwrap_err();
        let (_, file) = name.rsplit_once('/').unwrap_or(("", name));
        let reason = format!("{file} exceeds {limit} MiB");
        assert!(stop.ends_with(&reason), "{name}: {stop}");
    }

    let mut case = Case::new(&go_1_22());
    let expected = case.vendor().unwrap();
    case.modules.delete_vendor = true;
    let stop = case.vendor().unwrap_err();
    assert_eq!(stop, "src has no vendor directory for deleteVendor");
    case.write("vendor/example.org/a/a.go", "package broken");
    assert_eq!(case.vendor().as_ref(), Ok(&expected));
    case.write("go.work", "go 1.22\n");
    case.modules.ignore_workspace = true;
    assert_eq!(case.vendor(), Ok(expected));

    let mut case = Case::new(&go_1_22());
    case.modules.go = Some(21);
    let stop = case.vendor().unwrap_err();
    assert_eq!(
        stop,
        "go.mod requires go >= 1.22, but the builder has Go 1.21"
    );
    assert!(case.requests.is_empty());
    case.modules.hooks.push("postPatch");
    assert!(case.vendor().is_ok());

    let mut case = Case::with_go(20, REQUIRED);
    let stop = case.vendor().unwrap_err();
    assert_eq!(stop, "go.mod has no go directive");
    assert!(case.requests.is_empty());
    let old = go_1_22().replace("go 1.22", "go 1.16");
    let vendored = Case::with_go(16, &old).vendor();
    assert!(vendored.is_ok());
    let newer = old.replace("go 1.16", "go 1.17");
    assert_eq!(Case::with_go(16, &newer).vendor(), vendored);
    assert_ne!(Case::with_go(17, &newer).vendor(), vendored);
    for (minor, stops) in [(16, true), (17, false)] {
        let mut case = Case::with_go(minor, &old);
        for hidden in ["_only.go", ".only.go"] {
            case.write(
                &format!("local/pkg/{hidden}"),
                "//go:build ignore\n\npackage pkg\n",
            );
        }
        let vendored = case.vendor().unwrap();
        for hidden in ["_only.go", ".only.go"] {
            let file = format!("example.org/local/pkg/{hidden}");
            // Go 1.17 leaves them out, because it reads the line.
            assert_eq!(format!("{vendored:?}").contains(&file), minor == 16);
        }
        case.write("local/pkg/only.go", "//go:build ignore\n\npackage pkg\n");
        let stop = "Go 1.16 needs a // +build line in example.org/local/pkg/only.go";
        assert_eq!(case.vendor().err().as_deref(), stops.then_some(stop));
    }

    let mut case = Case::new("go 1.22\n");
    for (name, _) in files(MAIN) {
        fs::remove_file(case.source().join(name)).unwrap();
    }
    case.write("main.go", "package main\nimport _ \"fmt\"\n");
    let stop = case.vendor().unwrap_err();
    assert_eq!(stop, "there are no dependencies to vendor");
}

/// Go 1.21, 1.22, 1.24 and 1.25 vendor the same files of these modules.
#[test]
fn vendors_unusual_files_like_go() {
    const EMBED: &str = "package pkg\n\nimport _ \"embed\"\n\n//go:embed";
    let project = |files: &[(&str, &str)], links: &[(&str, &str)]| {
        let require = "require example.org/dep v0.0.0\nreplace example.org/dep => ./dep\n";
        let mut case = Case::new(&format!("go 1.21\n{require}"));
        fs::remove_dir_all(case.source()).unwrap();
        let go_mod = format!("module example.org/app\ngo 1.21\n{require}");
        case.write("go.mod", &go_mod);
        case.write(
            "main.go",
            "package main\nimport _ \"example.org/dep/pkg\"\n",
        );
        case.write("dep/go.mod", "module example.org/dep\ngo 1.21\n");
        case.write("dep/pkg/a.go", &format!("{EMBED} data\nvar A string\n"));
        case.write("dep/pkg/data/a.txt", "a");
        case.write("dep/other/other.go", "package other\n");
        for (name, text) in files {
            case.write(name, text);
        }
        for (name, target) in links {
            std::os::unix::fs::symlink(target, case.source().join(name)).unwrap();
        }
        let vendored = case.vendor()?;
        let names = vendored.into_keys().filter(|name| name != "modules.txt");
        let names = names.map(|name| name.replace("example.org/dep/", ""));
        Ok::<_, String>(names.collect::<Vec<_>>())
    };

    // What a file embeds is copied even if no build has the file.
    let ignored = |build: &str, pattern: &str| format!("{build}{EMBED} {pattern}\nvar B string\n");
    for build in ["//go:build ignore\n\n", "// +build ignore\n\n"] {
        let file = ignored(build, "extra/x.txt");
        let files = [("dep/pkg/b.go", &*file), ("dep/pkg/extra/x.txt", "x")];
        assert_eq!(
            project(&files, &[]).unwrap(),
            ["pkg/a.go", "pkg/data/a.txt", "pkg/extra/x.txt"]
        );
        let stop = project(&files[..1], &[]).unwrap_err();
        assert!(stop.contains("extra/x.txt"), "{stop}");
    }

    // Symbolic links are never copied, but the imports of one to a Go file count.
    // A pattern may match one inside a directory, but not name it.
    let files = [
        (
            "dep/src/linked.go",
            "package pkg\nimport _ \"example.org/dep/other\"\n",
        ),
        ("dep/src/text", "text"),
        ("dep/PATENTS", "patents"),
    ];
    let links = [
        ("dep/pkg/linked.go", "../src/linked.go"),
        ("dep/pkg/note.txt", "../src/text"),
        ("dep/pkg/data/linked.txt", "../../src/text"),
        ("dep/LICENSE", "src/text"),
    ];
    assert_eq!(
        project(&files, &links).unwrap(),
        ["PATENTS", "other/other.go", "pkg/a.go", "pkg/data/a.txt"]
    );

    let embeds = format!("{EMBED} data/linked.txt\nvar B string\n");
    let files = [("dep/pkg/b.go", &*embeds), ("dep/src/text", "text")];
    let stop = project(&files, &links[2..3]).unwrap_err();
    assert!(stop.contains("cannot embed irregular file"), "{stop}");

    // Names need Unicode letters: U+093E is alphabetic, but a mark. Go 1.25 and
    // 1.27 leave such a directory or hidden file out, and refuse others.
    let embeds = format!("{EMBED} all:data\nvar B string\n");
    let files = [
        ("dep/pkg/b.go", &*embeds),
        ("dep/pkg/data/\u{e01}.txt", "letter"),
        ("dep/pkg/data/x\u{93e}/a.txt", "mark"),
        ("dep/pkg/data/_\u{93e}.txt", "mark"),
        ("dep/pkg/data/\u{93e}.txt", "mark"),
    ];
    assert_eq!(
        project(&files[..4], &[]).unwrap(),
        [
            "pkg/a.go",
            "pkg/b.go",
            "pkg/data/a.txt",
            "pkg/data/\u{e01}.txt"
        ]
    );
    let stop = project(&files[1..], &[]).unwrap_err();
    assert!(
        stop.contains("cannot embed data/\u{93e}.txt: invalid name"),
        "{stop}"
    );

    // A nested `vendor` directory is a package, but those below it are not.
    let files = [
        (
            "sub/vendor/v.go",
            "package vendor\nimport _ \"example.org/dep/other\"\n",
        ),
        (
            "sub/vendor/below/b.go",
            "package below\nimport _ \"example.org/dep/below\"\n",
        ),
        ("dep/below/below.go", "package below\n"),
    ];
    assert_eq!(
        project(&files, &[]).unwrap(),
        ["other/other.go", "pkg/a.go", "pkg/data/a.txt"]
    );
}

#[test]
fn reads_only_files_in_the_source() {
    let mut case = Case::new(&go_1_22());
    let outside = case.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("pkg.go"), "package pkg\n").unwrap();
    fs::remove_dir_all(case.source().join("local/pkg")).unwrap();
    std::os::unix::fs::symlink(&outside, case.source().join("local/pkg")).unwrap();
    let stop = case.vendor().unwrap_err();
    assert!(stop.ends_with("pkg leads out of src"), "{stop}");

    let mut case = Case::new(&go_1_22().replace("=> ./local", "=> ../local"));
    case.write("../local/go.mod", "module example.org/local\n");
    let stop = case.vendor().unwrap_err();
    assert_eq!(stop, "../local leads out of src");
}

/// Go 1.25 and 1.27 take `..` for the name before it, also after a link.
#[test]
fn a_replacement_is_the_directory_go_takes() {
    let mut case = Case::new(&go_1_22().replace("=> ./local", "=> ./link/.././local"));
    case.write("other/local/go.mod", "module example.org/local\n");
    case.write("other/local/pkg/wrong.go", "package pkg\n");
    fs::create_dir(case.source().join("other/dir")).unwrap();
    std::os::unix::fs::symlink("other/dir", case.source().join("link")).unwrap();
    let vendored = case.vendor().unwrap();
    assert!(vendored.contains_key("example.org/local/pkg/pkg.go"));
    assert!(!vendored.contains_key("example.org/local/pkg/wrong.go"));
    let line = "# example.org/local v0.0.0 => ./link/.././local\n";
    assert!(vendored["modules.txt"].contains(line));

    // Whether it is inside `vendor` depends on that directory too.
    let to = |path: &str| Case::new(&go_1_22().replace("=> ./local", &format!("=> {path}")));
    let vendored = to("./vendor/../local").vendor().unwrap();
    assert!(vendored.contains_key("example.org/local/pkg/pkg.go"));
    let line = "# example.org/local v0.0.0 => ./vendor/../local\n";
    assert!(vendored["modules.txt"].contains(line));
    for path in ["./vendor/local", "./local/../vendor/local"] {
        let mut case = to(path);
        case.write("vendor/local/go.mod", "module example.org/local\n");
        case.write("vendor/local/pkg/pkg.go", "package pkg\n");
        case.modules.delete_vendor = true;
        let stop = case.vendor().unwrap_err();
        assert_eq!(stop, format!("the replacement {path} is inside vendor"));
    }

    // More of them than names still leave the source.
    let mut case = Case::new(&go_1_22().replace("=> ./local", "=> ./local/../../local"));
    case.write("../local/go.mod", "module example.org/local\n");
    let stop = case.vendor().unwrap_err();
    assert_eq!(stop, "../local leads out of src");
}

/// A project with nothing but these files.
fn only(files: &[(&str, String)]) -> Case {
    let mut case = Case::new("");
    fs::remove_dir_all(case.source()).unwrap();
    for (name, text) in files {
        case.write(name, text);
    }
    case.modules.go = None;
    case
}

/// What a project costs. It is refused if there is any less.
fn cost(case: &mut Case) -> (usize, u64) {
    const ALL: (usize, u64) = (1 << 30, 1 << 40);
    let budget = Rc::new(Budget::with(ALL.0, ALL.1));
    let vendored = case.vendor_within(&budget).unwrap();
    let left = budget.left();
    let (kept, steps) = (ALL.0 - left.0, ALL.1 - left.1);
    let mut with = |kept, steps| case.vendor_within(&Rc::new(Budget::with(kept, steps)));
    assert_eq!(with(kept, steps).as_ref(), Ok(&vendored));
    let stop = with(kept - 1, steps).unwrap_err();
    assert!(stop.contains("needs over 256 MiB for the names"), "{stop}");
    let stop = with(kept, steps - 1).unwrap_err();
    assert!(stop.contains("takes too much work"), "{stop}");
    (kept, steps)
}

const DEP: &str = "module example.org/app\ngo 1.25\n\
                   require a.b/a v0.0.0\nreplace a.b/a => ./dep\n";

/// Everything that a few bytes can repeat counts each time.
#[test]
fn counts_what_a_source_can_repeat() {
    let numbers = |form: &str, count: usize| {
        let lines = (0..count).map(|i| form.replace('#', &format!("{i:03}")));
        lines.collect::<String>()
    };
    let import = |more: &str| format!("package a\nimport (\n\"embed\"\n\"a.b/a\"\n{more})\n");
    let base = |go_mod: &str, main: &str, dep: &str| {
        only(&[
            ("go.mod", format!("{DEP}{go_mod}")),
            ("main.go", import(main)),
            ("dep/go.mod", "module a.b/a\n".to_owned()),
            ("dep/a.go", dep.to_owned()),
        ])
    };
    let plain = "package a\n";
    let (kept, steps) = cost(&mut base("", "", plain));
    let check = |name: &str, case: &mut Case, more: usize, work: u64| {
        let (now_kept, now_steps) = cost(case);
        let (now_kept, now_steps) = (now_kept - kept, now_steps - steps);
        assert!(
            now_kept >= more && now_steps >= work,
            "{name}: {now_kept} {now_steps}"
        );
        (now_kept, now_steps)
    };

    // Imports: what is kept is for different ones, in all files.
    let hundred = numbers("\"x#\"\n", 100);
    let mut case = base("", &hundred, plain);
    let (all, _) = check("imports", &mut case, 100 * 2 * ITEM, 100 * STEP);
    case.write("dep/b.go", &format!("package a\nimport ({hundred})\n"));
    let (same, twice) = check("same imports", &mut case, all, 300 * STEP);
    // As many bytes without an import. Each counts for the choice of packages,
    // and again when the file is copied.
    let comment = hundred.replace(['"', '\n'], "/");
    case.write("dep/b.go", &format!("package a\nimport () //{comment}\n"));
    let (_, none) = check("a comment", &mut case, all, 0);
    assert!(twice - none > 199 * STEP, "{twice} {none}");
    // Only the file is new.
    assert!(same < all + 2 * ITEM);
    let mut case = base("", &"\"embed\"\n".repeat(100), plain);
    check("repeated import", &mut case, 0, 100 * STEP);

    // Patterns: one name, very often.
    let embed = format!(
        "package a\nimport _ \"embed\"\n//go:embed{}\n",
        " a.go".repeat(100)
    );
    let mut case = base("", "", &embed);
    check(
        "patterns",
        &mut case,
        0,
        2 * embed.len() as u64 + 100 * STEP,
    );

    // Each parent of an import can be a module.
    let deep = vec!["x"; 100].join("/");
    let mut case = base("", &format!("\"{deep}\"\n"), plain);
    let work = 100 * (STEP + deep.len() as u64);
    check("parents of an import", &mut case, 0, work);

    // A listing has every file.
    let mut case = base("", "", plain);
    for i in 0..100 {
        case.write(&format!("f{i}"), "");
    }
    check("entries", &mut case, 0, 2 * 100 * STEP);

    // Every file that a pattern names.
    let embed = "package a\nimport _ \"embed\"\n//go:embed d\n";
    let mut case = base("", "", embed);
    for i in 0..100 {
        case.write(&format!("dep/d/{i}"), "");
    }
    check("embedded", &mut case, 100 * 2 * ITEM, 100 * STEP);

    // Directives, with all copies that are made of them.
    let mut case = base(&numbers("exclude a.b/x v0.0.1#\n", 100), "", plain);
    check("exclude", &mut case, 100 * ITEM, 100 * STEP);
    let mut case = base(&numbers("replace a.b/x# => ./dep\n", 100), "", plain);
    check("replace", &mut case, 100 * 3 * ITEM, 100 * STEP);
    let modules = numbers("require a.b/b# v0.0.0\nreplace a.b/b# => ./dep\n", 20);
    let mut case = base(&modules, "", plain);
    check("require", &mut case, 20 * (9 * ITEM + 100), 40 * STEP);

    // One directory for many modules. Its `go.mod` file is read once.
    let text = format!("package a\n//{}\n", "x".repeat(10_000));
    let mut case = base(&modules, &numbers("\"a.b/b#\"\n", 20), &text);
    check("modules", &mut case, 20 * 2 * MAX_PATH, 40 * 10_000);
    let mut case = base(&modules, "", plain);
    let require = numbers("require a.b/c# v0.0.0\n", 1000);
    case.write("dep/go.mod", &format!("module a.b/a\n{require}"));
    let (kept_once, steps_once) = check("requirements", &mut case, 20 * ITEM, require.len() as u64);
    assert!(kept_once < 1000 * ITEM && steps_once < 10 * 1000 * STEP);

    // Before Go 1.17 what other modules require counts, but also just once.
    let old = |versions| {
        let case = base(&numbers("require a.b/a v0.0.1#\n", versions), "", plain);
        let go_mod = fs::read_to_string(case.source().join("go.mod")).unwrap();
        case.write("go.mod", &go_mod.replace("go 1.25", "go 1.16"));
        let require = numbers("require a.b/a v0.0.0 // #\n", 1000);
        case.write("dep/go.mod", &format!("module a.b/a\n{require}"));
        case
    };
    let (one, _) = check("old", &mut old(1), 1000 * ITEM, 1000 * STEP);
    let (nine, _) = check("old versions", &mut old(9), 1000 * ITEM, 1000 * STEP);
    assert!(nine < one + 1000 * ITEM);

    // Directories, and `ignore` for each of them.
    let mut case = base("", "", plain);
    for i in 0..50 {
        fs::create_dir_all(case.source().join(format!("d/{i}"))).unwrap();
    }
    let (_, dirs) = check("directories", &mut case, 50 * ITEM, 50 * STEP);
    case.write("go.mod", &format!("{DEP}{}", numbers("ignore x#\n", 100)));
    check("ignore", &mut case, 150 * ITEM, dirs + 50 * 100 * STEP);

    // Packages of the main module start with its path.
    let long = "m".repeat(1000);
    let mut case = base("", "", plain);
    case.write("go.mod", &DEP.replace("example.org/app", &long));
    for i in 0..10 {
        case.write(&format!("d{i}/a.go"), plain);
    }
    check("main path", &mut case, 10 * 5 * long.len(), 0);

    // The licenses above a package, each place with its path.
    let deep = vec!["p"; 100].join("/");
    let mut case = base("", &format!("\"a.b/a/{deep}\"\n"), plain);
    case.write(&format!("dep/{deep}/a.go"), plain);
    let work = 100 * 100 / 2 * 8 * STEP;
    check("parents", &mut case, 100 * (ITEM + deep.len() / 2), work);

    // The file of a link can be deeper than the link.
    let mut case = base("", "", plain);
    case.write(&format!("_x/{deep}/a.go"), plain);
    let target = format!("_x/{deep}/a.go");
    for i in 0..20 {
        let link = case.source().join(format!("l{i}.go"));
        std::os::unix::fs::symlink(&target, link).unwrap();
    }
    check("links", &mut case, 0, 2 * 20 * 100 * 8 * STEP);
}

/// `modules.txt` has the path of the replacement for each version.
#[test]
fn refuses_a_list_of_modules_that_is_too_long() {
    let count = (64 << 20) / 4000 + 1;
    let versions = (0..count).map(|i| format!("a.b/a v0.1.{i}\n"));
    let path = format!("./dep{}", "/.".repeat(1990));
    let go_mod = format!("{DEP}require (\n{})\n", versions.collect::<String>());
    let mut case = only(&[
        ("go.mod", go_mod.replace("./dep", &path)),
        ("main.go", "package a\nimport \"a.b/a\"\n".to_owned()),
        ("dep/go.mod", "module a.b/a\n".to_owned()),
        ("dep/a.go", "package a\n".to_owned()),
    ]);
    assert_eq!(case.vendor().unwrap_err(), "modules.txt exceeds 64 MiB");
    assert!(!case.dir.path().join("out").exists());
}

#[test]
fn refuses_long_paths_and_versions() {
    let long = "a".repeat(MAX_PATH);
    let files = |go_mod: &str, main: &str, dep: &str| {
        only(&[
            ("go.mod", go_mod.to_owned()),
            (
                "main.go",
                format!("package a\nimport (\n\"a.b/a\"\n{main})\n"),
            ),
            ("dep/go.mod", format!("module a.b/a\n{dep}")),
            ("dep/a.go", "package a\n".to_owned()),
        ])
    };
    files(
        &format!("{DEP}ignore {long}\n"),
        &format!("\"{long}\"\n"),
        "",
    )
    .vendor()
    .unwrap();
    for (go_mod, main, dep) in [
        (
            format!("{DEP}ignore b{long}\n"),
            String::new(),
            String::new(),
        ),
        (
            format!("{DEP}tool \"b{long}\"\n"),
            String::new(),
            String::new(),
        ),
        (DEP.replace("app", &long), String::new(), String::new()),
        (
            DEP.replace("=> .", &format!("=> ./{long}/..")),
            String::new(),
            String::new(),
        ),
        (
            DEP.replace("0.0.0", &format!("0.0.0-{long}")),
            String::new(),
            String::new(),
        ),
        (DEP.to_owned(), format!("\"b{long}\"\n"), String::new()),
        (
            DEP.to_owned(),
            String::new(),
            format!("go 1.{}\n", "1".repeat(MAX_PATH)),
        ),
    ] {
        let stop = files(&go_mod, &main, &dep).vendor().unwrap_err();
        assert!(stop.contains("has a name of over 4096 bytes: "), "{stop}");
        assert!(stop.len() < 200, "{stop}");
    }
}

const SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const PACKAGE: &str = "
runHook preBuild

if [ -d vendor ]; then
  echo \"vendor folder exists, please set 'vendorHash = null;' in your expression\"
  exit 10
fi

export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE
if (( \"${NIX_DEBUG:-0}\" >= 1 )); then
  goModVendorFlags+=(-v)
fi
go mod vendor \"${goModVendorFlags[@]}\"

mkdir -p vendor

runHook postBuild
";

const INSTALL: &str = "
runHook preInstall

cp -r --reflink=auto vendor $out

if ! [ \"$(ls -A $out)\" ]; then
  echo \"vendor folder is empty, please set 'vendorHash = null;' in your expression\"
  exit 10
fi

runHook postInstall
";

fn parse_with(changes: &[(&str, &str)]) -> Result<GoModules, String> {
    let configure = "
runHook preConfigure
export GOCACHE=$TMPDIR/go-cache
export GOPATH=\"$TMPDIR/go\"
cd \"$modRoot\"
runHook postConfigure
";
    let go = "/nix/store/33333333333333333333333333333333-go-1.25.4 /nix/store/33333333333333333333333333333333-git-2.51.2";
    let mut env: BTreeMap<String, String> = [
        ("buildPhase", PACKAGE),
        ("configurePhase", configure),
        ("installPhase", INSTALL),
        ("dontFixup", "1"),
        ("GO111MODULE", "on"),
        ("modRoot", "./"),
        ("nativeBuildInputs", go),
        ("src", SRC),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .into();
    for (key, value) in changes {
        env.insert((*key).to_owned(), (*value).to_owned());
    }
    let attrs = Attributes {
        env: &env,
        structured: None,
    };
    let patches = env.get("patches").map(String::as_str).unwrap_or_default();
    let inputs = std::iter::once(SRC)
        .chain(patches.split_whitespace())
        .map(|path| Input::Source(path["/nix/store/".len()..].into()))
        .collect();
    parse(&attrs, Method::Nar, &inputs, &BTreeMap::new())
}

#[test]
fn go_1_16_ignores_go_build_lines() {
    let only = "//go:build ignore\n\npackage a";
    let both = "//go:build ignore\n// +build ignore\n\npackage a";
    let plus = "//go:build linux\n// +build ignore\n\npackage a";
    for (text, before, since) in [
        (only, true, false),
        (both, false, false),
        (plus, false, true),
    ] {
        let can = |go| source::can_build(text.as_bytes(), go);
        assert_eq!(
            (can(Some(16)), can(Some(17)), can(None)),
            (before, since, since)
        );
    }
}

/// The phases of each time, and none that mix two of them.
#[test]
fn recognizes_the_phases_of_older_nixpkgs() {
    let both = |text: &str| {
        text.replace(
            "'vendorHash = null;'",
            "'vendorHash = null;' or 'vendorSha256 = null;'",
        )
    };
    let sha256 = |text: &str| text.replace("vendorHash", "vendorSha256");
    let certificates = "export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE\n";
    let build = PACKAGE.replace(certificates, "");
    let start = build.find("if ((").unwrap();
    let end = build.find("go mod vendor").unwrap();
    let plain = format!("{}{}", &build[..start], &build[end..]);
    let plain = plain.replace(" \"${goModVendorFlags[@]}\"", "");
    let install = "
runHook preInstall
cp -r --reflink=auto vendor $out
runHook postInstall
";
    let configure = "
runHook preConfigure
export GOCACHE=$TMPDIR/go-cache
export GOPATH=\"$TMPDIR/go\"
cd \"./\"
runHook postConfigure
";
    let go = "/nix/store/33333333333333333333333333333333-go-1.16.13";
    let builds = [&build, &both(&build), &sha256(&build), &sha256(&plain)];
    let installs = [INSTALL, &both(INSTALL), install];
    for (i, build) in builds.into_iter().enumerate() {
        for (j, install) in installs.into_iter().enumerate() {
            let result = parse_with(&[
                ("buildPhase", build),
                ("installPhase", install),
                ("configurePhase", configure),
                ("nativeBuildInputs", go),
            ]);
            match (i, j) {
                (0, 0) | (1, 1) | (1..=3, 2) => {
                    let modules = result.unwrap();
                    assert_eq!((modules.dir.as_str(), modules.go), ("", Some(16)));
                }
                _ => assert!(result.unwrap_err().contains("installPhase"), "{i} {j}"),
            }
        }
    }

    let old = "/nix/store/33333333333333333333333333333333-go-1.15.15";
    for (key, value, reason) in [
        ("buildPhase", plain.as_str(), "buildPhase"),
        ("buildPhase", &both(&plain), "buildPhase"),
        ("nativeBuildInputs", old, "Go 1.15 is unsupported"),
    ] {
        let error = parse_with(&[(key, value)]).unwrap_err();
        assert!(error.contains(reason), "{key}: {error}");
    }
    let older = |build: &str, go| {
        let phases = [("buildPhase", build), ("installPhase", install)];
        let error = parse_with(&[phases[0], phases[1], ("nativeBuildInputs", go)]);
        error.unwrap_err()
    };
    assert!(older(&sha256(PACKAGE), go).contains("buildPhase"));
    assert!(older(&sha256(&plain), "").contains("unknown version of Go"));
}

/// What `buildGoModule` of nixos-21.05 has for its defaults, blanks included.
#[test]
fn recognizes_the_phases_of_nixos_21_05() {
    let configure = "runHook preConfigure

export GOCACHE=$TMPDIR/go-cache
export GOPATH=\"$TMPDIR/go\"
cd \"./\"
runHook postConfigure
";
    let build = "runHook preBuild
  if [ -d vendor ]; then
    echo \"vendor folder exists, please set 'vendorSha256 = null;' in your expression\"
    exit 10
  fi

go mod vendor


  mkdir -p vendor

  runHook postBuild
";
    let install = "runHook preInstall

# remove cached lookup results and tiles
cp -r --reflink=auto vendor $out

runHook postInstall
";
    let parse = |build: &str, install: &str| {
        parse_with(&[
            ("configurePhase", configure),
            ("buildPhase", build),
            ("installPhase", install),
            (
                "nativeBuildInputs",
                "/nix/store/33333333333333333333333333333333-go-1.16.10",
            ),
        ])
    };
    let modules = parse(build, install).unwrap();
    assert_eq!((modules.dir.as_str(), modules.go), ("", Some(16)));

    let flags = build.replace(
        "go mod vendor\n",
        "if (( \"${NIX_DEBUG:-0}\" >= 1 )); then\n  goModVendorFlags+=(-v)\nfi
go mod vendor \"${goModVendorFlags[@]}\"\n",
    );
    for (build, install) in [
        // Only later phases have the flags, and they lack the comment.
        (flags.as_str(), install),
        (PACKAGE, install),
        // The comment would hide the command.
        (build, &install.replace("tiles\n", "tiles ")),
        (build, &install.replace("cached", "all")),
    ] {
        let error = parse(build, install).unwrap_err();
        assert!(error.contains("installPhase"), "{error}");
    }
    let plain = install.replace("# remove cached lookup results and tiles\n", "");
    assert!(parse(&flags, &plain).is_ok());
}

/// Those of `proxyVendor`, of each time, and none that mix two of them.
#[test]
fn recognizes_the_phases_of_proxy_vendor() {
    let certificates = "export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE\n";
    let build = |set: &str, certificates: &str, path: &str| {
        format!(
            "runHook preBuild
if [ -d vendor ]; then
  echo \"vendor folder exists, please set {set} in your expression\"
  exit 10
fi

{certificates}mkdir -p \"{path}/pkg/mod/cache/download\"
go mod download

mkdir -p vendor

runHook postBuild
"
        )
    };
    let install = |check: Option<&str>, path: &str| {
        let check = check.map(|set| {
            format!(
                "if ! [ \"$(ls -A $out)\" ]; then
  echo \"vendor folder is empty, please set {set} in your expression\"
  exit 10
fi
"
            )
        });
        format!(
            "runHook preInstall

rm -rf \"{path}/pkg/mod/cache/download/sumdb\"
cp -r --reflink=auto \"{path}/pkg/mod/cache/download\" $out

{}
runHook postInstall
",
            check.unwrap_or_default()
        )
    };
    let hash = "'vendorHash = null;'";
    let both = "'vendorHash = null;' or 'vendorSha256 = null;'";
    let sha256 = "'vendorSha256 = null;'";
    let (new, old) = ("$GOPATH", "${GOPATH}");
    let builds = [
        build(hash, certificates, new),
        build(hash, certificates, old),
        build(hash, "", old),
        build(both, "", old),
        build(sha256, "", old),
        // nixpkgs never had these.
        build(hash, "", new),
        build(both, certificates, old),
        build(sha256, certificates, old),
    ];
    let installs = [
        install(Some(hash), new),
        install(Some(hash), old),
        install(Some(both), old),
        install(None, old),
        INSTALL.to_owned(),
        install(None, new),
    ];
    for (i, build) in builds.iter().enumerate() {
        for (j, install) in installs.iter().enumerate() {
            let result = parse_with(&[("buildPhase", build), ("installPhase", install)]);
            if matches!((i, j), (0, 0) | (1 | 2, 1) | (3, 2) | (3 | 4, 3)) {
                let modules = result.unwrap();
                assert!(modules.is_download(), "{i} {j}");
            } else {
                let error = result.unwrap_err();
                let phase = if i < 5 { "installPhase" } else { "buildPhase" };
                assert!(error.contains(phase), "{i} {j}: {error}");
            }
        }
    }
    let vendor = parse_with(&[("installPhase", &installs[0])]).unwrap_err();
    assert!(vendor.contains("installPhase"), "{vendor}");
    let unknown = parse_with(&[
        ("buildPhase", &builds[0]),
        ("installPhase", &installs[0]),
        ("nativeBuildInputs", ""),
    ]);
    assert!(unknown.unwrap_err().contains("unknown version of Go"));
}

#[test]
fn recognizes_the_phases_of_build_go_module() {
    let modules = parse_with(&[]).unwrap();
    assert_eq!((modules.dir.as_str(), modules.go), ("", Some(25)));
    assert!(!modules.delete_vendor && !modules.ignore_workspace);
    assert_eq!(modules.ignored(), None);

    let delete = PACKAGE.replace(
        "if [ -d vendor ]",
        "if [ ! -d vendor ]; then
  echo \"vendor folder does not exist, 'deleteVendor' is not needed\"
  exit 10
else
  rm -rf vendor
fi

if [ -d vendor ]",
    );
    let modules = parse_with(&[
        ("buildPhase", &delete),
        ("sourceRoot", "source/cmd/"),
        ("modRoot", "./tool"),
        ("GOWORK", "off"),
        ("nativeBuildInputs", ""),
        ("postPatch", "rm -r gopls"),
        ("preBuild", "go generate"),
    ])
    .unwrap();
    assert_eq!((modules.dir.as_str(), modules.go), ("cmd/tool", None));
    assert!(modules.delete_vendor && modules.ignore_workspace);
    let ignored = modules.ignored().unwrap();
    assert!(ignored.contains("postPatch") && ignored.contains("preBuild"));

    // Without what `proxyVendor` has around it.
    let download = PACKAGE.replace("go mod vendor", "go mod download");
    let tidy = PACKAGE.replace("go mod vendor", "go mod tidy; go mod vendor");
    for (key, value, reason) in [
        ("buildPhase", download.as_str(), "buildPhase"),
        ("buildPhase", tidy.as_str(), "buildPhase"),
        ("installPhase", "cp -r vendor $out", "installPhase"),
        ("configurePhase", "cd \"$modRoot\"", "configurePhase"),
        ("dontFixup", "", "dontFixup"),
        ("goModVendorFlags", "-e", "goModVendorFlags"),
        ("GOWORK", "/build/go.work", "GOWORK"),
        ("modRoot", "../other", "modRoot"),
        ("modRoot", "/etc", "modRoot"),
        ("modRoot", "$HOME", "modRoot"),
        ("sourceRoot", "other", "sourceRoot"),
        (
            "src",
            "/nix/store/44444444444444444444444444444444-source",
            "src",
        ),
    ] {
        let error = parse_with(&[(key, value)]).unwrap_err();
        assert!(error.contains(reason), "{key}: {error}");
    }
}

/// To find out that a package is not in another module takes as long with any
/// number of packages next to it, and a small file more than its bytes.
#[test]
fn siblings_do_not_count_for_each_package() {
    let steps = |count: usize| {
        let mut case = only(&[
            ("go.mod", DEP.to_owned()),
            ("main.go", "package a\nimport _ \"a.b/a\"\n".to_owned()),
            ("dep/go.mod", "module a.b/a\n".to_owned()),
            ("dep/a.go", "package a\n".to_owned()),
        ]);
        for i in 0..count {
            case.write(&format!("d/s{i:03}/a.go"), "package a\n");
        }
        cost(&mut case).1
    };
    let (none, some, more) = (steps(0), steps(50), steps(200));
    let (first, next) = ((some - none) / 50, (more - some) / 150);
    assert!(next <= first && next > 2 * OPEN, "{first} {next}");
}
