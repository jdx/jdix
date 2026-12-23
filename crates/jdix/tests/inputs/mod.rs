//! Locked inputs that cannot be had, through the built `jdix`.
use crate::support::*;
use ed25519_dalek::SigningKey;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::Arc;

const LIB: &str = r#"{ outputs = { self }: { name = "lib"; }; }"#;

fn lib_tree() -> Node {
    Node::Dir(vec![(
        "flake.nix",
        Node::File(LIB.as_bytes().to_vec(), false),
    )])
}

fn sri(nar: &[u8]) -> String {
    format!("sha256-{}", base64(&Sha256::digest(nar)))
}

/// A gzipped tarball with `flake` as its flake.nix.
fn tarball(flake: &str) -> Vec<u8> {
    archive(&[("flake.nix", flake)])
}

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, text) in files {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(text.len() as u64);
        tar.append_data(&mut header, format!("top/{name}"), text.as_bytes())
            .unwrap();
    }
    let tar = tar.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

/// The header of a file far over the size limit of an input.
fn oversized() -> Vec<u8> {
    let mut header = tar::Header::new_ustar();
    header.set_path("top/large").unwrap();
    header.set_mode(0o644);
    header.set_size(2 << 30);
    header.set_cksum();
    header.as_bytes().to_vec()
}

/// Serve `files` by path as `https://src.example`, and write the certificate
/// to `ca`. Any other path is a 404. Return the URL of the proxy to use: a lock
/// takes no URL with a port.
fn serve(files: BTreeMap<&'static str, Vec<u8>>, ca: &std::path::Path) -> String {
    let key = rcgen::generate_simple_self_signed(vec!["src.example".to_string()]).unwrap();
    let cert = key.cert.der().clone();
    let body = base64(&cert);
    fs::write(
        ca,
        format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n"),
    )
    .unwrap();
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
    #[expect(deprecated, reason = "aws-lc-rs is not license-compatible")]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], private)
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut tcp in listener.incoming().flatten() {
            if read_head(&mut tcp).is_err() || tcp.write_all(b"HTTP/1.1 200 X\r\n\r\n").is_err() {
                continue;
            }
            let conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let _ = answer(rustls::StreamOwned::new(conn, tcp), &files);
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn read_head(stream: &mut impl Read) -> std::io::Result<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn answer(
    mut stream: rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
    files: &BTreeMap<&'static str, Vec<u8>>,
) -> std::io::Result<()> {
    let head = read_head(&mut stream)?;
    let path = head.split([' ', '?']).nth(1).unwrap_or_default();
    let (status, body) = match files.get(path) {
        Some(body) => (200, body.as_slice()),
        None => (404, &b""[..]),
    };
    let length = body.len();
    write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
    )?;
    stream.write_all(body)?;
    stream.conn.send_close_notify();
    stream.flush()
}

/// Lock `dep` as given. `ok` does not read it and `needs` does.
fn write_flake(fx: &Fixture, declared: &str, locked: &str, original: &str) -> String {
    fs::write(
        fx.flake.join("flake.nix"),
        format!(
            r#"{{
  inputs.dep = {{ {declared} }};
  outputs = inputs: {{
    ok = "fine";
    needs = inputs.dep.name;
    set = {{ inner = inputs.dep.name; }};
    broken = throw "other";
    packages.{system} = builtins.mapAttrs (name: _: derivation {{
      inherit name; system = "{system}"; builder = "/never";
    }}) {{ one = 1; two = 2; }};
  }};
}}"#,
            system = system()
        ),
    )
    .unwrap();
    let lock = format!(
        r#"{{"nodes": {{"dep": {{"locked": {locked}, "original": {original}}}, "root": {{"inputs": {{"dep": "dep"}}}}}}, "root": "root", "version": 7}}"#
    );
    fs::write(fx.flake.join("flake.lock"), &lock).unwrap();
    lock
}

fn run(command: &mut Command) -> Output {
    command.output().unwrap()
}

/// A reused evaluation fetches no input until something has to be built here.
/// A response that is unusable by then is still reported.
#[test]
fn a_local_build_of_a_saved_evaluation_warns_about_a_skipped_input() {
    let fx = Fixture::new();
    let (ca, path) = (fx.base.join("ca.pem"), "/dep.tar.gz");
    let hash = sri(&nar(&lib_tree()));
    let source = format!(r#""type": "tarball", "url": "https://src.example{path}""#);
    write_flake(
        &fx,
        &format!(r#"url = "https://src.example{path}";"#),
        &format!(r#"{{{source}, "narHash": "{hash}"}}"#),
        &format!("{{{source}}}"),
    );
    let build = |body: Vec<u8>, args: &[&str]| {
        let proxy = serve(BTreeMap::from([(path, body)]), &ca);
        run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["-v", "build", ".#one"])
            .args(args))
    };
    assert_success(&build(tarball(LIB), &["--dry-run"]));
    fs::remove_dir_all(fx.base.join("xdg-cache/jdix/inputs")).unwrap();
    // Nothing can build it, but the inputs are fetched before that shows.
    let out = build(b"<html>gone</html>".to_vec(), &[]);
    let log = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert!(log.contains("reusing the saved evaluation of "), "{log}");
    assert_eq!(
        log.matches("warning: skipped flake input 'dep'").count(),
        1,
        "{log}"
    );
}

#[test]
fn an_unusable_response_for_an_unused_input_is_a_warning() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let good = tarball(LIB);
    let files = BTreeMap::from([
        ("/page.tar.gz", b"<html>\x1b[2Jgone</html>".to_vec()),
        ("/large.tar.gz", oversized()),
        ("/good.tar.gz", good),
        ("/wrong.tar.gz", tarball("{ outputs = _: { }; }")),
    ]);
    let proxy = serve(files, &ca);
    let hash = sri(&nar(&lib_tree()));
    let dep = |path: &str| {
        let url = format!("https://src.example{path}");
        let source = format!(r#""type": "tarball", "url": "{url}""#);
        write_flake(
            &fx,
            &format!(r#"url = "{url}";"#),
            &format!(r#"{{{source}, "narHash": "{hash}"}}"#),
            &format!("{{{source}}}"),
        )
    };
    let eval = |args: &[&str]| {
        run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .arg("eval")
            .args(args))
    };

    for (path, reason) in [
        ("/page.tar.gz", "unsupported source archive format"),
        ("/large.tar.gz", "source archive content exceeds size limit"),
    ] {
        let lock = dep(path);
        let warning =
            format!("warning: skipped flake input 'dep', which was not needed: {reason}\n");
        let out = eval(&["--json", ".#ok"]);
        assert_success(&out);
        assert_eq!(
            (stdout(&out), stderr(&out)),
            ("\"fine\"\n".into(), warning.clone())
        );
        // Detail does not repeat it, and -q hides it.
        let out = eval(&["-v", "--raw", ".#ok"]);
        assert_eq!(stderr(&out).matches("'dep'").count(), 1, "{}", stderr(&out));
        let out = eval(&["-q", "--raw", ".#ok"]);
        assert_eq!((stdout(&out), stderr(&out)), ("fine".into(), String::new()));
        // Opening the flake twice in one command does not repeat it either.
        let out = run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["build", "--dry-run", ".#one", ".#two"]));
        assert_success(&out);
        assert_eq!(stderr(&out).matches("skipped").count(), 1);
        // A needed input is only an error.
        for needed in [".#needs", ".#set"] {
            let out = eval(&[needed]);
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(stdout(&out), "");
            let err = stderr(&out);
            assert!(err.contains("\"dep\" is needed but unavailable"), "{err}");
            assert!(err.contains(reason) && !err.contains("skipped"), "{err}");
        }
        // An evaluation that failed has not shown that it is not needed.
        let err = stderr(&eval(&[".#broken"]));
        assert!(err.contains("other") && !err.contains("skipped"), "{err}");
        assert_eq!(
            fs::read_to_string(fx.flake.join("flake.lock")).unwrap(),
            lock
        );
    }

    // A readable archive with other contents stops everything.
    dep("/wrong.tar.gz");
    let out = eval(&[".#ok"]);
    assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
    let err = stderr(&out);
    assert!(err.contains("SHA-256 mismatch"), "{err}");

    // A failed download is silent unless the input is needed.
    dep("/missing.tar.gz");
    let out = eval(&["--raw", ".#ok"]);
    assert_eq!((stdout(&out), stderr(&out)), ("fine".into(), String::new()));
    let out = eval(&[".#needs"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("404"), "{}", stderr(&out));

    dep("/good.tar.gz");
    let out = eval(&["--raw", ".#needs"]);
    assert_eq!((stdout(&out), stderr(&out)), ("lib".into(), String::new()));
}

#[test]
fn a_locked_store_path_is_missing_only_if_the_cache_lacks_it() {
    let fx = Fixture::new();
    let nar = nar(&lib_tree());
    let hash = sri(&nar);
    let path = {
        // The path of a tree is that of a source with its NAR hash.
        let source = jdix_store::source::LargeSource::verify(&nar, &hash).unwrap();
        source.source_path().unwrap()
    };
    let lock = write_flake(
        &fx,
        r#"url = "nixpkgs";"#,
        &format!(r#"{{"type": "path", "path": "{path}", "narHash": "{hash}", "lastModified": 0}}"#),
        r#"{"type": "indirect", "id": "nixpkgs"}"#,
    );
    let eval = |attr: &str| run(fx.jdix().args(["eval", "--raw", attr]));

    let out = eval(".#ok");
    assert_eq!((stdout(&out), stderr(&out)), ("fine".into(), String::new()));
    let out = eval(".#needs");
    assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
    let err = stderr(&out);
    assert!(
        err.contains("\"dep\" is needed but unavailable")
            && err.contains("locked store path is not in the binary cache"),
        "{err}"
    );

    // A bad signature or other contents stop even what does not need it.
    let stops = |expected: &str| {
        for attr in [".#ok", ".#needs"] {
            let out = eval(attr);
            assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
            let err = stderr(&out);
            assert!(err.contains(expected), "{expected}: {err}");
            assert!(!err.contains("unavailable"), "{err}");
        }
    };
    let untrusted = SigningKey::from_bytes(&UNTRUSTED);
    publish_path(&fx.cache, &path, &lib_tree(), &untrusted, KEY_NAME);
    stops("no valid trusted signature");
    publish_path(&fx.cache, &path, &lib_tree(), &fx.trusted, KEY_NAME);
    let file = fs::read_dir(fx.cache.join("nar")).unwrap().next().unwrap();
    let file = file.unwrap().path();
    let mut changed = nar.clone();
    let at = changed.windows(3).position(|w| w == b"lib").unwrap();
    changed[at] = b'x';
    fs::write(&file, changed).unwrap();
    stops("SHA-256 mismatch");

    fs::write(&file, &nar).unwrap();
    let out = eval(".#needs");
    assert_eq!((stdout(&out), stderr(&out)), ("lib".into(), String::new()));
    assert_eq!(
        fs::read_to_string(fx.flake.join("flake.lock")).unwrap(),
        lock
    );
}

/// The lock of a flake named by URL cannot have a local path, and that is never
/// an input to go on without, although nothing here needs it.
#[test]
fn a_local_path_in_a_downloaded_lock_stops_every_command() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let hash = sri(&nar(&lib_tree()));
    let lib = fx.base.join("absent");
    let git = format!(r#""type": "git", "url": "file://{}""#, lib.display());
    let path = format!(r#""type": "path", "path": "{}""#, lib.display());
    let mut files = BTreeMap::new();
    for (name, url, source, rev) in [
        (
            "/git.tar.gz",
            format!("git+file://{}", lib.display()),
            &git,
            format!(r#", "rev": "{}""#, "1".repeat(40)),
        ),
        (
            "/path.tar.gz",
            format!("path:{}", lib.display()),
            &path,
            String::new(),
        ),
    ] {
        let lock = write_flake(
            &fx,
            &format!(r#"url = "{url}";"#),
            &format!(r#"{{{source}{rev}, "narHash": "{hash}"}}"#),
            &format!("{{{source}}}"),
        );
        let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
        files.insert(
            name,
            archive(&[("flake.nix", &flake), ("flake.lock", &lock)]),
        );
    }
    // The user's own flake can go on without the `path:` input written last.
    let out = run(fx.jdix().args(["eval", "--raw", ".#ok"]));
    assert_eq!((stdout(&out), stderr(&out)), ("fine".into(), String::new()));
    let proxy = serve(files, &ca);
    let jdix = |args: &[&str]| {
        run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(args))
    };
    for name in ["git", "path"] {
        let url = format!("https://src.example/{name}.tar.gz");
        let ok = format!("{url}#ok");
        let one = format!("{url}#one");
        let mut commands = vec![
            vec!["eval", &ok],
            vec!["ls", &url],
            vec!["build", &one],
            vec!["run", &one],
            vec!["nix", "flake", "show", &url],
            vec!["nix", "path-info", &one],
        ];
        if cfg!(target_os = "linux") {
            commands.push(vec!["env", &one]);
            commands.push(vec!["dev", &one, "--", "true"]);
            commands.push(vec!["x", &one, "--", "true"]);
        }
        for args in commands {
            let out = jdix(&args);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert_eq!(stdout(&out), "", "{args:?}");
            let err = stderr(&out);
            assert!(
                err.contains("input 'dep': the local path")
                    && err.contains("the flake.lock of the downloaded flake itself"),
                "{args:?}: {err}"
            );
            assert!(!err.contains("unavailable"), "{args:?}: {err}");
        }
    }
}
