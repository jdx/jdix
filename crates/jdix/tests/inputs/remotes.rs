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

/// Nothing that came with a password stays in the cache directory.
#[test]
fn an_evaluation_from_a_url_with_a_password_is_not_saved() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let flake = format!(
        r#"{{ outputs = {{ self }}: {{ packages.{0}.default = derivation {{
            name = "x"; system = "{0}"; builder = "/never";
        }}; }}; }}"#,
        crate::support::system()
    );
    let archives = [(FIRST, archive(&[("flake.nix", &*flake)]))];
    let (proxy, _) = serve_as(&["github.com"], forge(FIRST, &archives), &ca);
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
    let path = format!("github.com/o/a/archive/{FIRST}.tar.gz");
    for (url, again) in [
        (format!("https://{path}"), true),
        (format!("https://alice:hunter2@{path}"), false),
        (format!("https://{path}?token=hunter2"), false),
    ] {
        assert!(!saved(&url), "{url}");
        assert_eq!(saved(&url), again, "{url}");
    }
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
