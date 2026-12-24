use super::*;
use crate::test_support::temp_dir;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

const HASH: &str = "11111111111111111111111111111111";
const PRIVATE: &[(&str, &str)] = &[("GOPRIVATE", "git.corp.example")];

/// A fixed output of a fetcher for npm, changed by `edit`.
fn builder(name: &str, edit: impl FnOnce(&mut Value)) -> GoBuilder {
    let mut drv = json!({
        "version": 4,
        "name": name,
        "system": "x86_64-linux",
        "builder": format!("{STORE}{HASH}-bash-5.3/bin/bash"),
        "args": ["-e", format!("{STORE}{HASH}-default-builder.sh")],
        "env": {
            "impureEnvVars": "http_proxy https_proxy",
            "installPhase": "npm ci --cargo --go\ncp -r node_modules $out # let it go now, see bazel docs - bazel - go",
            "nativeBuildInputs": format!("{STORE}{HASH}-nodejs-24.1.0 {STORE}{HASH}-cargo-modules-1.0"),
            "GOOS": "linux",
        },
        "inputs": {
            "srcs": [format!("{HASH}-go-ethereum-1.2-source"), format!("{HASH}-default-builder.sh")],
            "drvs": { format!("{HASH}-nodejs-24.1.0.drv"): { "outputs": ["out"], "dynamicOutputs": {} } },
        },
        "outputs": {},
    });
    edit(&mut drv);
    let hash = jdix_store::derivation::FixedHash::Flat([0; 32]);
    drv["outputs"]["out"] = json!({ "method": hash.method(), "hash": hash.sri() });
    let out = jdix_store::identity::FixedOutput::from_hash(name, hash).unwrap();
    drv["env"]["out"] = json!(out.path);
    let text = drv.to_string();
    let drv = Derivation::parse_fixed(&format!("{HASH}-{name}.drv"), &text).unwrap();
    GoBuilder::new("the.drv", &drv).unwrap()
}

fn object(name: &str, path: &Path) -> LocalObject {
    LocalObject {
        store_path: format!("{STORE}{HASH}-{name}"),
        nar_hash: String::new(),
        path: path.to_owned(),
        references: Default::default(),
    }
}

fn inputs(objects: &[&LocalObject]) -> BTreeMap<String, LocalObject> {
    let base = |object: &LocalObject| object.store_path[STORE.len()..].to_owned();
    let objects = objects.iter();
    objects.map(|&found| (base(found), found.clone())).collect()
}

/// Reads no file of the user who runs the tests.
fn vars(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    move |name| match vars.iter().find(|(known, _)| *known == name) {
        Some((_, value)) => Some(value.into()),
        None => (name == "GOENV").then(|| "off".into()),
    }
}

fn error(builder: &GoBuilder, set: &[(&str, &str)]) -> String {
    match builder.check(vars(set)) {
        Err(BuildError::Unsupported(error)) => error,
        other => panic!("{set:?}: {other:?}"),
    }
}

#[test]
fn a_builder_without_go_starts_with_any_settings() {
    for name in [
        "npm-deps",
        "hello-go-1.2-npm-deps",
        "mongo-modules",
        "cargo-modules",
    ] {
        let builder = builder(name, |_| {});
        assert_eq!(builder.evidence, None, "{name}");
        // They are not even read.
        let unread = |name: &str| panic!("{name} was read");
        builder.check(unread).unwrap();
        builder.check_inputs(&inputs(&[]), unread).unwrap();
    }
}

#[test]
fn every_sign_of_go_counts() {
    type Edit = fn(&mut Value);
    let edits: &[(&str, Edit)] = &[
        ("GOPROXY to pass on", |drv| {
            drv["env"]["impureEnvVars"] = json!("http_proxy GOPROXY");
        }),
        ("the same in structured attributes", |drv| {
            drv["structuredAttrs"] = json!({ "impureEnvVars": ["GOPROXY"] });
        }),
        ("attributes as JSON", |drv| {
            drv["env"]["__json"] = json!(r#"{"buildPhase":"true\ngo mod download"}"#);
        }),
        ("a toolchain among the derivations", |drv| {
            drv["inputs"]["drvs"][format!("{HASH}-go-1.25.4.drv")] =
                json!({ "outputs": ["out"], "dynamicOutputs": {} });
        }),
        ("a toolchain among the sources", |drv| {
            drv["inputs"]["srcs"] = json!([format!("{HASH}-go1.25.4.linux-amd64.tar.gz")]);
        }),
        ("a toolchain in a text", |drv| {
            drv["env"]["PATH"] = json!(format!("{STORE}{HASH}-go-1.25.4/bin"));
        }),
        ("a command", |drv| {
            drv["env"]["installPhase"] = json!("cd src\ngo mod vendor");
        }),
        ("a command in an argument", |drv| {
            drv["args"] = json!(["-c", "x=$(go list -m all)"]);
        }),
        ("a command after a flag", |drv| {
            drv["env"]["installPhase"] = json!("go -C sub mod download");
        }),
        ("a command over two lines", |drv| {
            drv["env"]["installPhase"] = json!("go \\\n  mod download");
        }),
        ("a command by its path", |drv| {
            drv["env"]["installPhase"] = json!("\"$tool/bin/go\" \"$@\"");
        }),
        ("a command in a nested attribute", |drv| {
            drv["structuredAttrs"] = json!({ "phases": [{ "text": "go install ./..." }] });
        }),
        ("a command with its version", |drv| {
            drv["env"]["installPhase"] = json!("go1.25 mod download");
        }),
        ("Go's programs in PATH", |drv| {
            drv["env"]["installPhase"] = json!("export PATH=$PWD/go/bin:$PATH; make");
        }),
        ("an archive of Go", |drv| {
            drv["env"]["installPhase"] = json!("tar xf ../go1.25.4.linux-amd64.tar.gz; make");
        }),
        ("a download of Go", |drv| {
            drv["env"]["installPhase"] = json!("curl -L https://go.dev/dl/$archive | tar x; make");
        }),
        ("Bazel", |drv| {
            drv["env"]["buildPhase"] = json!("bazel fetch //...");
        }),
        ("Bazel by its path", |drv| {
            drv["args"] = json!(["-c", "$tools/bin/bazelisk fetch //..."]);
        }),
        ("Bazel among the derivations", |drv| {
            drv["inputs"]["drvs"][format!("{HASH}-bazel-7.6.0.drv")] =
                json!({ "outputs": ["out"], "dynamicOutputs": {} });
        }),
        ("Bazel with a flag", |drv| {
            drv["env"]["buildPhase"] = json!("bazel --batch $command");
        }),
        ("Bazel over two lines", |drv| {
            drv["env"]["buildPhase"] = json!("bazel \\\n  build //...");
        }),
        ("a variable of Go", |drv| {
            drv["env"]["GOFLAGS"] = json!("-mod=mod");
        }),
        ("a variable of Go in a script", |drv| {
            drv["env"]["installPhase"] = json!("export GOPATH=$TMPDIR/go");
        }),
    ];
    for (what, edit) in edits {
        let builder = builder("fetched", edit);
        assert!(builder.evidence.is_some(), "{what}");
        builder.check(vars(&[])).unwrap();
        error(&builder, PRIVATE);
    }
    for name in ["app-1.0-go-modules", "app-go-mod-cache", "gomod2nix-env"] {
        assert!(builder(name, |_| {}).evidence.is_some(), "{name}");
    }
}

#[test]
fn names_of_go() {
    for name in [
        "go",
        "go-1.25.4",
        "go_1_25",
        "go1.25",
        "golang-1.25",
        "go-bootstrap",
        "go-linux-amd64",
        "go-unstable-2026",
        "GoMod",
        "bazel",
        "bazel_7",
        "bazelisk-1.25",
    ] {
        assert!(is_go(name), "{name}");
    }
    for name in [
        "",
        "google-chrome-1",
        "gopass-1.2",
        "golangci-lint-2.1",
        "godot",
        "mango-1.2",
        "cargo-1.9",
        "django-models",
        "go-ethereum-1.2",
        "bazelbuild-rules",
    ] {
        assert!(!is_go(name), "{name}");
    }
}

/// Such as a wrapper of another name, which only its contents give away.
#[test]
fn a_toolchain_that_only_the_finished_inputs_show_counts() {
    let builder = builder("fetched", |_| {});
    let tmp = temp_dir();
    let object = |name: &str, path: &str| object(name, &tmp.path().join(path));
    let programs = [
        "bin/go",
        "bin/go1.25",
        "bin/bazel",
        "bin/bazel-7.6.0",
        "go/bin/go",
        "go-sdk/bin/go",
        "lib/go/bin/go",
        "opt/go/bin/go",
        "share/go/bin/go",
        "usr/local/go/bin/go",
    ];
    for program in programs {
        let program = tmp.path().join(program.replace('/', "-")).join(program);
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        // Its target exists only in the sandbox.
        symlink("/nix/store/missing/go", program).unwrap();
    }
    fs::create_dir_all(tmp.path().join("node/bin")).unwrap();
    for program in ["node", "gofmt-like", "google", "go-task"] {
        fs::write(tmp.path().join("node/bin").join(program), "").unwrap();
    }
    let plain = object("nodejs-24", "node");
    let unread = |name: &str| panic!("{name} was read");
    builder.check_inputs(&inputs(&[&plain]), unread).unwrap();
    let mut with_go = vec![object("go-1.25.4", "missing")];
    with_go.extend(programs.map(|program| object("tools", &program.replace('/', "-"))));
    for object in &with_go {
        let inputs = inputs(&[&plain, object]);
        builder.check_inputs(&inputs, vars(&[])).unwrap();
        let error = builder.check_inputs(&inputs, vars(PRIVATE)).unwrap_err();
        assert!(error.to_string().contains(&object.store_path), "{error}");
    }
}

#[test]
fn any_private_name_stops_the_builder() {
    let builder = builder("app-go-modules", |_| {});
    let text = error(&builder, PRIVATE);
    for part in [
        "the.drv: its own builder would run with network access",
        "its name is app-go-modules",
        "GOPRIVATE says that some modules are private",
        "no approval or go-proxy grant covers it",
        "vendorHash = null",
        "set GOPRIVATE=none for this run",
    ] {
        assert!(text.contains(part), "{text}");
    }
    // The names are the secret, so they are not repeated.
    assert!(!text.contains("corp.example"), "{text}");
    for (set, advice) in [
        (&[("GOPRIVATE", "*")][..], "GOPRIVATE=none"),
        // What Go can't read was meant to keep something private.
        (&[("GOPRIVATE", "[")], "GOPRIVATE=none"),
        (&[("GONOPROXY", " ,a/")], "GONOPROXY=none"),
        (&[("GONOSUMDB", "a")], "GONOSUMDB=none"),
        // The checksum database still goes by GOPRIVATE.
        (
            &[("GOPRIVATE", "a"), ("GONOPROXY", "none")],
            "GOPRIVATE=none",
        ),
        (
            &[("GOPRIVATE", "a"), ("GONOPROXY", "b")],
            "GOPRIVATE=none GONOPROXY=none",
        ),
    ] {
        let text = error(&builder, set);
        let advice = format!("set {advice} for this run");
        assert!(text.contains(&advice), "{set:?}: {text}");
    }
    for set in [
        &[][..],
        &[("GOPRIVATE", "none")],
        &[("GOPRIVATE", "")],
        &[("GOPRIVATE", " ,/")],
        &[
            ("GOPRIVATE", "a"),
            ("GONOPROXY", "none"),
            ("GONOSUMDB", "none"),
        ],
        &[("GOPROXY", "https://proxy.golang.org,direct")],
        // The public proxy learns all names anyway.
        &[("GOSUMDB", "off")],
    ] {
        builder.check(vars(set)).unwrap();
    }
}

/// Only a builder that gets GOPROXY asks what that names. The checksum database
/// is one more server that learns the names.
#[test]
fn another_proxy_counts_only_if_the_builder_uses_it() {
    const CORP: (&str, &str) = ("GOPROXY", "https://go.corp.example");
    let gets = |edit: fn(&mut Value)| {
        builder("app-go-modules", |drv| {
            drv["env"]["impureEnvVars"] = json!("GOPROXY");
            edit(drv);
        })
    };
    let passed = gets(|_| {});
    for set in [
        &[CORP][..],
        &[("GOPROXY", "direct")],
        &[CORP, ("GOSUMDB", "sum.golang.org")],
    ] {
        passed.check(vars(set)).unwrap();
    }
    let text = error(&passed, &[("GOPROXY", "off")]);
    assert!(text.contains("GOPROXY names 'off'"), "{text}");
    let text = error(&passed, &[CORP, ("GOSUMDB", "off")]);
    assert!(text.contains("GOSUMDB is not sum.golang.org"), "{text}");
    error(&passed, &[CORP, ("GONOSUMDB", "*")]);
    error(&passed, &[CORP, PRIVATE[0]]);

    let text = error(&builder("app-go-modules", |_| {}), &[CORP]);
    assert!(
        text.contains("GOPROXY names https://go.corp.example first, and it is not sure"),
        "{text}"
    );
    for changed in [
        gets(|drv| {
            drv["env"]["buildPhase"] = json!("GOPROXY=https://proxy.golang.org go mod vendor")
        }),
        gets(|drv| drv["env"]["buildPhase"] = json!("unset GOPROXY")),
        gets(|drv| drv["env"]["GOPROXY"] = json!("https://proxy.golang.org")),
    ] {
        error(&changed, &[CORP]);
    }
}

#[test]
fn the_file_of_go_env_counts_and_has_to_be_readable() {
    let tmp = temp_dir();
    let file = tmp.path().join("env");
    let path = file.to_str().unwrap();
    let builder = builder("app-go-modules", |drv| {
        drv["env"]["impureEnvVars"] = json!("GOPROXY");
    });
    for (text, setting) in [
        ("GOPRIVATE=a\n", "GOPRIVATE says"),
        ("GONOPROXY=a\n", "GONOPROXY keeps"),
        // The builder never sees this file.
        ("GOPROXY=https://go.corp.example\n", "it is not sure"),
    ] {
        fs::write(&file, text).unwrap();
        let error = error(&builder, &[("GOENV", path), ("GOPROXY", "")]);
        assert!(error.contains(setting), "{error}");
    }
    // The environment comes first.
    fs::write(&file, "GOPRIVATE=a\n").unwrap();
    builder
        .check(vars(&[("GOENV", path), ("GOPRIVATE", "none")]))
        .unwrap();
    for unreadable in ["relative", tmp.path().to_str().unwrap()] {
        let error = error(&builder, &[("GOENV", unreadable)]);
        assert!(error.contains("your Go settings can't be read"), "{error}");
    }
}

/// For a Go that nothing gave away.
#[test]
fn an_unnoticed_go_downloads_nothing_if_names_are_private() {
    let npm = builder("npm-deps", |_| {});
    for set in [
        PRIVATE,
        &[("GONOSUMDB", "a")],
        &[("GOPROXY", "https://go.corp.example")],
        &[("GOPROXY", "off")],
        // Nobody knows what these say.
        &[("GOENV", "relative")],
    ] {
        npm.check_inputs(&inputs(&[]), vars(set)).unwrap();
        assert_eq!(npm.variables(vars(set)), NO_DOWNLOADS, "{set:?}");
    }
    for set in [&[][..], &[("GOPRIVATE", "none")]] {
        assert!(npm.variables(vars(set)).is_empty(), "{set:?}");
    }
    // This one is allowed to download, from the user's proxy.
    let go = builder("app-go-modules", |drv| {
        drv["env"]["impureEnvVars"] = json!("GOPROXY");
    });
    let set = [("GOPROXY", "https://go.corp.example")];
    go.check(vars(&set)).unwrap();
    assert!(go.variables(vars(&set)).is_empty());
}

/// Links lead where they do in the sandbox.
#[test]
fn a_link_leads_to_other_inputs_but_not_to_this_machine() {
    let builder = builder("fetched", |_| {});
    let tmp = temp_dir();
    let dir = |name: &str| {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    fs::write(dir("machine/bin").join("go"), "").unwrap();
    fs::write(dir("unwrapped/programs").join("go"), "").unwrap();
    let unwrapped = object("unwrapped", &dir("unwrapped"));
    let machine = tmp.path().join("machine");
    for (at, (target, found)) in [
        // Out of the store, by an absolute and a relative path.
        (machine.join("bin").to_str().unwrap(), false),
        ("../machine/bin", false),
        ("../../machine/bin", false),
        (
            "/nix/store/22222222222222222222222222222222-missing/bin",
            false,
        ),
        (&format!("{STORE}{HASH}-unwrapped/programs"), true),
        (&format!("../{HASH}-unwrapped/programs"), true),
        ("lib/programs", true),
    ]
    .into_iter()
    .enumerate()
    {
        let tools = dir(&format!("tools-{at}"));
        symlink(target, tools.join("bin")).unwrap();
        fs::create_dir_all(tools.join("lib/programs")).unwrap();
        if target == "lib/programs" {
            fs::write(tools.join("lib/programs/go"), "").unwrap();
        }
        let tools = object("tools", &tools);
        let inputs = inputs(&[&tools, &unwrapped]);
        let result = builder.check_inputs(&inputs, vars(PRIVATE));
        assert_eq!(result.is_err(), found, "{target}");
    }
    // A parent directory that is a link, and a whole object that is one.
    let tools = dir("tools-usr");
    symlink(&machine, tools.join("usr")).unwrap();
    symlink(&machine, tmp.path().join("whole")).unwrap();
    for path in [tools, tmp.path().join("whole")] {
        let tools = object("tools", &path);
        builder
            .check_inputs(&inputs(&[&tools]), vars(PRIVATE))
            .unwrap();
    }
}

/// As Hermit does.
#[test]
fn a_project_may_keep_go_in_its_source() {
    let source = format!("{HASH}-project");
    let builder = builder("pnpm-deps", |drv| {
        drv["inputs"]["srcs"] = json!([source]);
    });
    let tmp = temp_dir();
    fs::create_dir(tmp.path().join("bin")).unwrap();
    for program in ["go", "bazel"] {
        fs::write(tmp.path().join("bin").join(program), "").unwrap();
    }
    let project = object("project", tmp.path());
    builder
        .check_inputs(&inputs(&[&project]), vars(PRIVATE))
        .unwrap();
    assert_eq!(builder.variables(vars(PRIVATE)), NO_DOWNLOADS);
    // The same files as the output of a derivation, and a source that is Go.
    for name in ["tools", "go-1.25.4"] {
        let tools = object(name, tmp.path());
        let result = builder.check_inputs(&inputs(&[&tools]), vars(PRIVATE));
        assert!(result.is_err(), "{name}");
    }
}

#[test]
fn a_variable_as_the_first_argument_makes_a_call() {
    let reason = |script: &str| {
        let builder = builder("fetched", |drv| drv["env"]["buildPhase"] = json!(script));
        builder.check(vars(PRIVATE)).err().map(|e| e.to_string())
    };
    for program in ["go", "bazel", "bazelisk"] {
        for arguments in [
            " $flags build",
            " ${flags[@]} build",
            " \"$@\"",
            " $*",
            " $(cat flags)",
            "\t@flags@ build",
            " \\\n  $flags",
            "\" \"$@\"",
        ] {
            let error = reason(&format!("cd x\n{program}{arguments}"));
            let error = error.unwrap_or_else(|| panic!("{program}{arguments}"));
            assert!(error.contains(&format!("(it runs {program})")), "{error}");
        }
        for text in [
            "# see {} docs",
            "# see {}",
            "# {} \n$x",
            "# {}: $x",
            "echo {}$x",
            "echo {} @ home",
            "echo {} $",
        ] {
            assert_eq!(reason(&text.replace("{}", program)), None, "{text}");
        }
    }
}
