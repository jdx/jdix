//! Remote flakes that were downloaded before, through the built `jdix`.
use super::*;
use crate::offline::offline_command;
use crate::sharing::{COPY, fixture, text};

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";

fn pkt(line: &str) -> String {
    format!("{:04x}{line}\n", line.len() + 5)
}

/// What a forge serves for `o/a`, whose default branch is at `rev`.
fn forge(rev: &str, archives: &[(&str, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
    let mut hello = pkt("# service=git-upload-pack") + "0000";
    for line in [
        "version 2",
        "ls-refs=unborn",
        "fetch=shallow",
        "object-format=sha1",
    ] {
        hello += &pkt(line);
    }
    let refs = pkt(&format!("{rev} HEAD symref-target:refs/heads/main"));
    let mut files = BTreeMap::from([
        ("/o/a.git/info/refs".to_owned(), (hello + "0000").into()),
        ("/o/a.git/git-upload-pack".into(), (refs + "0000").into()),
    ]);
    for (rev, archive) in archives {
        files.insert(format!("/o/a/archive/{rev}.tar.gz"), archive.clone());
    }
    files
}

fn own_files(fx: &Fixture) -> Vec<u8> {
    let read = |name: &str| fs::read_to_string(fx.flake.join(name)).unwrap();
    let files = ["flake.nix", "secret", "script"].map(|name| (name, read(name)));
    let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
    archive(&files)
}

fn downloads(requests: &Requests) -> usize {
    let requests = std::mem::take(&mut *requests.lock().unwrap());
    let archives = requests.iter().filter(|path| path.contains("/archive/"));
    archives.count()
}

/// The builds need the source too, not only the evaluation.
#[test]
fn a_remote_flake_builds_offline_from_its_kept_source() {
    let Some(fx) = fixture(COPY) else { return };
    let ca = fx.base.join("ca.pem");
    let first = own_files(&fx);
    fs::write(fx.flake.join("secret"), "second\n").unwrap();
    let archives = [(FIRST, first), (SECOND, own_files(&fx))];
    // Nothing can come from there.
    fs::remove_dir_all(&fx.flake).unwrap();
    fs::create_dir(&fx.flake).unwrap();
    let build = |attr: &str, offline: bool, proxy: &str| {
        let attr = format!("github:o/a#{attr}");
        let mut command = match offline {
            true => offline_command(&fx, &attr, None),
            false => crate::sharing::command(&fx, &attr),
        };
        command.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
        command.output().unwrap()
    };

    let (proxy, requests) = serve_as(&["github.com"], forge(FIRST, &archives), &ca);
    // Only the source: this takes the packages that `local` needs from the cache.
    assert_success(&build("sh", false, &proxy));
    assert_success(&build("stdenv", false, &proxy));
    assert_eq!(downloads(&requests), 1);

    let out = build("local", true, &proxy);
    assert_eq!(text(&out), "first\n");
    assert!(requests.lock().unwrap().is_empty());
    let line = "warning: offline: using commit 111111111111 of 'github:o/a', which was up to date";
    assert_eq!(stderr(&out).matches(line).count(), 1, "{}", stderr(&out));

    let out = build("local", false, &proxy);
    assert_eq!(text(&out), "first\n");
    assert_eq!(downloads(&requests), 0);
    assert!(!stderr(&out).contains("offline: "), "{}", stderr(&out));

    let (proxy, requests) = serve_as(&["github.com"], forge(SECOND, &archives), &ca);
    assert_eq!(text(&build("local", false, &proxy)), "second\n");
    assert_eq!(downloads(&requests), 1);
    assert_eq!(text(&build("local", true, &proxy)), "second\n");

    // Without the cache it is as before.
    fs::remove_dir_all(fx.base.join("xdg-cache/jdix/remotes")).unwrap();
    let out = build("local", true, &proxy);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("in offline mode"), "{}", stderr(&out));
}

/// Its evaluation is saved like that of a local flake.
#[test]
fn a_remote_flake_is_evaluated_again_only_if_it_changed_what_that_saw() {
    const THIRD: &str = "3333333333333333333333333333333333333333";
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let flake = format!(
        r#"{{ outputs = {{ self }}: let
            published = name: derivation {{ inherit name; system = "{0}"; builder = "/never"; }};
        in {{ packages.{0} = {{
            default = published "at-${{builtins.readFile ./name}}";
            revision = published "rev-${{self.shortRev}}";
        }}; }}; }}"#,
        crate::support::system()
    );
    let source =
        |name, readme| archive(&[("flake.nix", &*flake), ("name", name), ("README", readme)]);
    let archives = [
        (FIRST, source("one", "x")),
        (SECOND, source("one", "y")),
        (THIRD, source("two", "y")),
    ];
    let dry_run = |attr: &str, proxy: &str, more: &[&str]| {
        let mut command = fx.jdix();
        command
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", proxy)
            .args(["-v", "build", "--dry-run", "--json"])
            .arg(format!("github:o/a{attr}"))
            .args(more);
        crate::evaluations::built(&run(&mut command))
    };
    let at = |rev| serve_as(&["github.com"], forge(rev, &archives), &ca).0;

    let proxy = at(FIRST);
    assert_eq!(dry_run("", &proxy, &[]), ("at-one".into(), false));
    assert_eq!(dry_run("", &proxy, &[]), ("at-one".into(), true));
    assert_eq!(dry_run("", &proxy, &["--offline"]), ("at-one".into(), true));
    let revision = "#revision";
    assert_eq!(
        dry_run(revision, &proxy, &[]),
        ("rev-1111111".into(), false)
    );
    assert_eq!(dry_run(revision, &proxy, &[]), ("rev-1111111".into(), true));
    // Another reference has its own.
    let fixed = format!("/{FIRST}");
    assert_eq!(dry_run(&fixed, &proxy, &[]), ("at-one".into(), false));

    let proxy = at(SECOND);
    assert_eq!(dry_run("", &proxy, &[]), ("at-one".into(), true));
    assert_eq!(
        dry_run(revision, &proxy, &[]),
        ("rev-2222222".into(), false)
    );

    let proxy = at(THIRD);
    assert_eq!(dry_run("", &proxy, &[]), ("at-two".into(), false));
    assert_eq!(dry_run("", &proxy, &["--offline"]), ("at-two".into(), true));
    assert_eq!(dry_run(&fixed, &proxy, &[]), ("at-one".into(), true));
}

fn remote_flake() -> Vec<u8> {
    let flake = format!(
        r#"{{ outputs = {{ self }}: {{ packages.{0}.default = derivation {{
            name = "x"; system = "{0}"; builder = "/never";
        }}; }}; }}"#,
        crate::support::system()
    );
    archive(&[("flake.nix", &*flake), ("x;tok=hunter2/flake.nix", &*flake)])
}

/// Nothing that came with a password stays in the cache directory.
#[test]
fn an_evaluation_from_a_url_with_a_password_is_not_saved() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let archive = remote_flake();
    let mut files = forge(FIRST, &[(FIRST, archive.clone())]);
    // Two branches have what can be a parameter in their names.
    let names = [
        "HEAD",
        "refs/heads/x;tok=hunter2",
        "refs/heads/x&tok=hunter2",
    ];
    let refs: String = names
        .iter()
        .map(|name| pkt(&format!("{FIRST} {name}")))
        .collect();
    files.insert("/o/a.git/git-upload-pack".into(), (refs + "0000").into());
    let path = format!("github.com/o/a/archive/{FIRST}.tar.gz");
    let link = path.strip_prefix("github.com").unwrap();
    for query in [
        "ref=x;tok=hunter2",
        "ref=x%3Btok%3Dhunter2",
        "ref=x%26tok%3Dhunter2",
    ] {
        files.insert(format!("{link}?{query}"), archive.clone());
    }
    let (proxy, _) = serve_as(&["github.com"], files, &ca);
    let saved = |url: &str| {
        let mut command = fx.jdix();
        command
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["-v", "build", "--dry-run", "--json", url]);
        let out = run(&mut command);
        assert!(!stderr(&out).contains("hunter2"), "{}", stderr(&out));
        crate::evaluations::built(&out).1
    };
    for (url, again) in [
        (format!("https://{path}"), true),
        ("github:o/a".into(), true),
        (format!("https://alice:hunter2@{path}"), false),
        (format!("https://{path}?token=hunter2"), false),
        (format!("https://{path}?ref=x;tok=hunter2"), false),
        (format!("https://{path}?ref=x%3Btok=hunter2"), false),
        (format!("https://{path}?ref=x%26tok=hunter2"), false),
        ("github:o/a?ref=x;tok=hunter2".into(), false),
        ("github:o/a?ref=x%26tok=hunter2".into(), false),
        ("github:o/a/x;tok=hunter2".into(), false),
        ("github:o/a?dir=x;tok=hunter2".into(), false),
    ] {
        assert!(!saved(&url), "{url}");
        assert_eq!(saved(&url), again, "{url}");
    }
    let cache = fx.base.join("xdg-cache/jdix");
    let mut dirs = vec![cache];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
        {
            if entry.is_dir() {
                dirs.push(entry);
                continue;
            }
            files += 1;
            // The flake has a directory with this name.
            let text = fs::read(&entry).unwrap();
            let nar = text.windows(16).any(|text| text == b"nix-archive-1\0\0\0");
            let found = text.windows(7).any(|text| text == b"hunter2");
            assert!(nar || !found, "{}", entry.display());
        }
    }
    assert!(files > 0);
}

/// A name with an `@` or a lone separator is no secret, also where messages hide it.
#[test]
fn a_flake_in_a_directory_with_an_at_sign_is_kept() {
    let flake = |name: &str| {
        format!(
            r#"{{ outputs = _: {{ packages.{0}.default = derivation {{
                name = "{name}"; system = "{0}"; builder = "/never";
            }}; }}; }}"#,
            crate::support::system()
        )
    };
    let (own, other) = (flake("own"), flake("other"));
    let dirs = ["packages/@scope/x", "a&b"];
    let tar = |flake: &str| {
        let files = dirs.map(|dir| format!("{dir}/flake.nix"));
        archive(&files.each_ref().map(|name| (&**name, flake)))
    };
    let (first, changed) = (tar(&own), tar(&other));
    let names = ["HEAD", "refs/tags/@scope/x@1.2", "refs/heads/a&b"];
    let refs: String = names
        .iter()
        .map(|name| pkt(&format!("{FIRST} {name}")))
        .collect();
    let link = "/x.tar.gz?dir=packages/@scope/x";
    for (reference, shown) in [
        ("github:o/a?dir=packages/@scope/x", "github:o/a?dir=***"),
        ("github:o/a?dir=a%26b", "github:o/a?dir=***"),
        (
            "github:o/a/@scope/x@1.2?dir=a%26b",
            "github:o/a/@scope/x@1.2?dir=***",
        ),
        ("github:o/a?ref=a%26b&dir=a%26b", "github:o/a/***?dir=***"),
        (
            "https://github.com/x.tar.gz?dir=packages/@scope/x",
            "https://github.com/x.tar.gz?dir=***",
        ),
    ] {
        let fx = Fixture::new();
        let ca = fx.base.join("ca.pem");
        let serve = |tar: &Vec<u8>| {
            let mut files = forge(FIRST, &[(FIRST, tar.clone())]);
            files.insert(
                "/o/a.git/git-upload-pack".into(),
                (refs.clone() + "0000").into(),
            );
            files.insert(link.into(), tar.clone());
            files.insert("/x.tar.gz".into(), tar.clone());
            serve_as(&["github.com"], files, &ca).0
        };
        let proxy = serve(&first);
        let run = |proxy: &str, more: &[&str]| {
            let mut command = fx.jdix();
            command
                .env("SSL_CERT_FILE", &ca)
                .env("https_proxy", proxy)
                .args(["-v", "build", "--dry-run", "--json", reference])
                .args(more);
            command.output().unwrap()
        };
        for (more, again) in [(&[][..], false), (&[], true), (&["--offline"], true)] {
            let out = run(&proxy, more);
            let log = stderr(&out);
            assert_eq!(
                crate::evaluations::built(&out),
                ("own".into(), again),
                "{reference}"
            );
            assert!(log.contains(shown), "{log}");
            assert!(
                !log.contains("dir=packages") && !log.contains("dir=a"),
                "{log}"
            );
        }
        if reference.starts_with("https:") {
            continue;
        }
        // The same commit must still have the same contents.
        fs::remove_file(kept_source(&fx.base.join("xdg-cache/jdix"))).unwrap();
        let out = run(&serve(&changed), &[]);
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{reference}: {log}");
        assert!(log.contains("has other contents than when"), "{log}");
    }
}

/// The messages of `jdix lock` name inputs by their attributes, which have no escapes.
#[test]
fn a_lock_message_hides_a_parameter_in_a_branch_or_directory() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let (proxy, _) = serve_as(
        &["github.com"],
        forge(FIRST, &[(FIRST, remote_flake())]),
        &ca,
    );
    for (url, code, message) in [
        ("github:o/a?dir=x;tok=hunter2", 0, "?dir=***&narHash="),
        ("github:o/a?ref=x;tok=hunter2", 1, "Git revision '***' in"),
        (
            "git+https://github.com/o/a?dir=x;tok=hunter2",
            1,
            "invalid 'dir' ***",
        ),
        ("nixpkgs?ref=x;tok=hunter2", 1, "('flake:nixpkgs/***')"),
        (
            "github:o/a?dir=y;tok=hunter2",
            1,
            "does not contain a '***/flake.nix' file",
        ),
    ] {
        let flake = format!(r#"{{ inputs.a.url = "{url}"; outputs = _: {{ }}; }}"#);
        fs::write(fx.flake.join("flake.nix"), flake).unwrap();
        let _ = fs::remove_file(fx.flake.join("flake.lock"));
        let mut command = fx.jdix();
        command
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["-v", "lock"])
            .arg(&fx.flake);
        let out = command.output().unwrap();
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(code), "{url}: {log}");
        assert!(log.contains(message), "{url}: {log}");
        assert!(!log.contains("hunter2"), "{url}: {log}");
    }
}

/// So do the messages about a directory that the source does not have.
#[test]
fn a_missing_directory_shows_no_parameter_in_its_name() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let (proxy, _) = serve_as(
        &["github.com"],
        forge(FIRST, &[(FIRST, remote_flake())]),
        &ca,
    );
    for separator in [";", "%3B", "%26"] {
        let url = format!("github:o/a?dir=y{separator}tok=hunter2");
        for command in [&["build", "--dry-run"][..], &["nix", "flake", "metadata"]] {
            let mut jdix = fx.jdix();
            jdix.env("SSL_CERT_FILE", &ca)
                .env("https_proxy", &proxy)
                .arg("-v")
                .args(command)
                .arg(&url);
            let out = jdix.output().unwrap();
            let log = stderr(&out);
            assert_eq!(out.status.code(), Some(1), "{url}: {log}");
            assert!(log.contains("a '***/flake.nix'"), "{url}: {log}");
            assert!(!log.contains("hunter2"), "{url}: {log}");
        }
    }
}

/// Damages the kept source once it is in use, which is when this is told of it.
struct Damages(PathBuf);

impl jdix_flake::Reporter for Damages {
    fn warn(&self, message: &str) {
        assert!(message.starts_with("offline: using commit "), "{message}");
        let size = fs::metadata(&self.0).unwrap().len();
        let file = fs::OpenOptions::new().write(true).open(&self.0).unwrap();
        file.set_len(size - 8).unwrap();
    }
}

/// A library gets a flake whose source is still in its file, and an error if it reads
/// that after the file changed.
#[test]
fn reading_a_kept_source_that_changed_is_an_error() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let archives = [(FIRST, remote_flake())];
    let (proxy, _) = serve_as(&["github.com"], forge(FIRST, &archives), &ca);
    let mut command = fx.jdix();
    command
        .env("SSL_CERT_FILE", &ca)
        .env("https_proxy", &proxy)
        .args(["nix", "flake", "metadata", "github:o/a"]);
    run(&mut command);
    let cache = fx.base.join("xdg-cache/jdix");
    let source = kept_source(&cache);
    let good = fs::read(&source).unwrap();

    let reference = jdix_flake::flakeref::parse_flake("github:o/a", None).unwrap();
    let session = |damages: bool| {
        let mut settings = library_settings(&fx);
        settings.cache_dir = cache.clone();
        let reporter: Box<dyn jdix_flake::Reporter> = match damages {
            true => Box::new(Damages(source.clone())),
            false => Box::new(Quiet),
        };
        Session::new(settings, reporter, Box::new(OwnCache)).unwrap()
    };
    type Open = fn(&Session, &jdix_flake::flakeref::FlakeRef) -> jdix_flake::Result<Flake>;
    let opens: [Open; 3] = [
        |session, flake| Ok(session.open(flake)?.0),
        |session, flake| Ok(session.open_available(flake)?.0),
        |session, flake| session.open_flake(flake),
    ];
    for open in opens {
        fs::write(&source, &good).unwrap();
        let flake = open(&session(false), &reference).unwrap();
        assert_eq!(flake.snapshot.try_nar().unwrap(), good);
        // Now it is in memory.
        fs::write(&source, "").unwrap();
        assert_eq!(flake.snapshot.try_nar().unwrap(), good);

        fs::write(&source, &good).unwrap();
        let flake = open(&session(true), &reference).unwrap();
        assert!(flake.snapshot.try_nar().is_err());
    }
}

/// The only file in the cache that is an archive.
fn kept_source(cache: &Path) -> PathBuf {
    let mut dirs = vec![cache.to_owned()];
    let mut found = Vec::new();
    while let Some(dir) = dirs.pop() {
        for path in fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
        {
            if path.is_dir() {
                dirs.push(path);
            } else if fs::read(&path).unwrap()[..].starts_with(b"\x0d\0\0\0\0\0\0\0nix-archive-1") {
                found.push(path);
            }
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

/// `jdix lock` pins what the server says now, or nothing.
#[test]
fn a_kept_source_is_not_locked_offline() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let files = forge(FIRST, &[(FIRST, archive(&[("flake.nix", LIB)]))]);
    let (proxy, _) = serve_as(&["github.com"], files, &ca);
    let jdix = |args: &[&str]| {
        let mut command = fx.jdix();
        command
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(args);
        run(&mut command)
    };
    assert_success(&jdix(&["eval", "github:o/a#name"]));
    assert_success(&jdix(&["eval", "github:o/a#name", "--offline"]));
    fs::write(
        fx.flake.join("flake.nix"),
        r#"{ inputs.a.url = "github:o/a"; outputs = _: { }; }"#,
    )
    .unwrap();
    let _ = fs::remove_file(fx.flake.join("flake.lock"));
    assert_ne!(jdix(&["lock", "--offline"]).status.code(), Some(0));
    assert!(!fx.flake.join("flake.lock").exists());
}
