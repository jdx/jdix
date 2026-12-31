//! Locked inputs that cannot be had, through the built `jdix`.
use crate::support::*;
use ed25519_dalek::SigningKey;
use jdix_flake::nix_config::Applied;
use jdix_flake::realise::Session;
use jdix_flake::source::Flake;
use jdix_flake::store::AutoGcPolicy;
use jdix_flake::{Quiet, Settings, TrustPolicy};
use jdix_nix_build::Installable;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

mod damaged;
mod mismatch;
mod remotes;

const LIB: &str = r#"{ outputs = { self }: { name = "lib"; }; }"#;

fn lib_tree() -> Node {
    Node::Dir(vec![(
        "flake.nix",
        Node::File(LIB.as_bytes().to_vec(), false),
    )])
}

pub fn sri(nar: &[u8]) -> String {
    format!("sha256-{}", base64(&Sha256::digest(nar)))
}

/// A gzipped tarball with `flake` as its flake.nix.
fn tarball(flake: &str) -> Vec<u8> {
    archive(&[("flake.nix", flake)])
}

pub fn archive(files: &[(&str, &str)]) -> Vec<u8> {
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
    header.set_size(4 << 30);
    header.set_cksum();
    header.as_bytes().to_vec()
}

/// Serve `files` by path as `https://src.example`, and write the certificate
/// to `ca`. Any other path is a 404. Return the URL of the proxy to use: a lock
/// takes no URL with a port.
pub fn serve(files: BTreeMap<&'static str, Vec<u8>>, ca: &std::path::Path) -> String {
    let files = files.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    serve_as(&["src.example"], files, ca).0
}

/// The host and path of every request, and the hosts it was asked to reach.
pub type Requests = Arc<Mutex<Vec<String>>>;

/// Like [serve] for any `hosts`, also returning what was asked for. A file that
/// starts with `location: ` is a redirect. One that starts with `status: ` is an error
/// with this status, which can be tried again at once. After `once: `, only the first
/// answer is a 503, and the others have the rest. After `first, then ` and one of these in
/// a line of its own, only the first answer has what is below. `after: ` is a 404 that
/// waits until the path behind it was asked for. `then: ` and a path in a line of its own
/// let the rest wait until that path was answered. After `half: `, the answer stops halfway
/// through the rest, but the connection stays. After `cut: `, it stops there and the
/// connection is closed.
///
/// The URL has a password of its own. A `jdix` that outlives its test can still
/// ask the port of its old proxy, which another test may have by then. So a
/// request with another password is refused and not recorded. One without any is
/// recorded: it could be from a `jdix` of this test that lost the password.
pub fn serve_as(
    hosts: &[&str],
    files: BTreeMap<String, Vec<u8>>,
    ca: &std::path::Path,
) -> (String, Requests) {
    let requests = Requests::default();
    let log = requests.clone();
    let key = rcgen::generate_simple_self_signed(
        hosts
            .iter()
            .map(|host| host.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let cert = key.cert.der().clone();
    let body = base64(&cert);
    // The key is random, so no other proxy has this one.
    let user = format!("test:{}", hex::encode(Sha256::digest(&cert)));
    let own = base64(user.as_bytes());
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
    let files = Arc::new(files);
    let answered = Requests::default();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut tcp in listener.incoming().flatten() {
            let Ok(head) = read_head(&mut tcp) else {
                continue;
            };
            if password(&head).is_some_and(|given| given != own) {
                let _ = tcp.write_all(b"HTTP/1.1 407 X\r\ncontent-length: 0\r\n\r\n");
                continue;
            }
            let target = head.split(' ').nth(1).unwrap_or_default().to_owned();
            log.lock().unwrap().push(target);
            if tcp.write_all(b"HTTP/1.1 200 X\r\n\r\n").is_err() {
                continue;
            }
            let conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let (files, log, answered) = (files.clone(), log.clone(), answered.clone());
            // One can wait for another.
            std::thread::spawn(move || {
                let _ = answer(rustls::StreamOwned::new(conn, tcp), &files, &log, &answered);
            });
        }
    });
    (format!("http://{user}@127.0.0.1:{port}"), requests)
}

/// What a request authorizes itself with at a proxy, in Base64.
fn password(head: &str) -> Option<&str> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        let given = name.eq_ignore_ascii_case("proxy-authorization");
        given.then(|| value.rsplit(' ').next().unwrap_or_default())
    })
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
    files: &BTreeMap<String, Vec<u8>>,
    log: &Requests,
    answered: &Requests,
) -> std::io::Result<()> {
    let head = read_head(&mut stream)?;
    // Closing a connection with unread data can lose the answer.
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        let given = name.eq_ignore_ascii_case("content-length");
        given.then(|| value.trim().parse().ok()).flatten()
    });
    std::io::copy(
        &mut Read::by_ref(&mut stream).take(length.unwrap_or(0)),
        &mut std::io::sink(),
    )?;
    let path = head.split([' ', '?']).nth(1).unwrap_or_default();
    let first = {
        let mut log = log.lock().unwrap();
        log.push(path.to_owned());
        log.iter().filter(|asked| *asked == path).count() == 1
    };
    let file = files
        .get(path)
        .map(|body| match body.strip_prefix(b"once: ") {
            Some(_) if first => &b"status: 503"[..],
            Some(rest) => rest,
            None => match body.strip_prefix(b"first, then ") {
                Some(both) => {
                    let end = both.iter().position(|&byte| byte == b'\n').unwrap();
                    if first {
                        &both[end + 1..]
                    } else {
                        &both[..end]
                    }
                }
                None => body,
            },
        });
    let (status, body) = match file {
        Some(body) if body.starts_with(b"after: ") => {
            wait_for(log, &String::from_utf8_lossy(&body[7..]));
            (404, &b""[..])
        }
        Some(body) if body.starts_with(b"then: ") => {
            let end = body.iter().position(|&byte| byte == b'\n').unwrap();
            wait_for(answered, &String::from_utf8_lossy(&body[6..end]));
            // The client reads that answer first.
            std::thread::sleep(std::time::Duration::from_millis(100));
            (200, &body[end + 1..])
        }
        Some(body) if body.starts_with(b"half: ") => {
            let body = &body[6..];
            let length = body.len();
            write!(stream, "HTTP/1.1 200 X\r\ncontent-length: {length}\r\n\r\n")?;
            stream.write_all(&body[..length / 2])?;
            stream.flush()?;
            // Until the client goes.
            return stream.read(&mut [0]).map(drop);
        }
        Some(body) if body.starts_with(b"cut: ") => {
            let body = &body[5..];
            let length = body.len();
            write!(stream, "HTTP/1.1 200 X\r\ncontent-length: {length}\r\n\r\n")?;
            stream.write_all(&body[..length / 2])?;
            return stream.flush();
        }
        Some(body) if body.starts_with(b"location: ") => {
            let line = String::from_utf8_lossy(body);
            write!(
                stream,
                "HTTP/1.1 302 X\r\n{line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )?;
            stream.conn.send_close_notify();
            return stream.flush();
        }
        Some(body) if body.starts_with(b"status: ") => {
            let status = String::from_utf8_lossy(&body[8..]);
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )?;
            stream.conn.send_close_notify();
            return stream.flush();
        }
        Some(body) => (200, body),
        None => (404, &b""[..]),
    };
    let length = body.len();
    write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
    )?;
    stream.write_all(body)?;
    stream.conn.send_close_notify();
    stream.flush()?;
    answered.lock().unwrap().push(path.to_owned());
    Ok(())
}

fn wait_for(paths: &Requests, wanted: &str) {
    let started = std::time::Instant::now();
    while !paths.lock().unwrap().iter().any(|path| path == wanted)
        && started.elapsed().as_secs() < 20
    {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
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
/// If the response is unusable by then, only a build that goes on without the
/// input may call it unneeded.
#[test]
fn a_local_build_of_a_saved_evaluation_reports_an_unusable_input() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let source = r#""type": "tarball", "url": "https://src.example/dep.tar.gz""#;
    let hash = sri(&nar(&lib_tree()));
    write_flake(
        &fx,
        r#"url = "https://src.example/dep.tar.gz";"#,
        &format!(r#"{{{source}, "narHash": "{hash}"}}"#),
        &format!("{{{source}}}"),
    );
    // `plain` is downloaded, which needs no sandbox. `reads` has the input as
    // a source, so it cannot be planned without it.
    let flake = format!(
        r#"{{
  inputs.dep.url = "https://src.example/dep.tar.gz";
  outputs = inputs: {{
    packages.{system} = {{
      plain = derivation {{
        # Long, so that a prefix below any temporary directory fits.
        name = "plain-{pad}"; system = "{system}"; builder = "/never";
        __structuredAttrs = true; urls = [ "https://src.example/file" ];
        outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "{hash}";
      }};
      reads = derivation {{
        name = "reads"; system = "{system}"; builder = "/never"; dep = "${{inputs.dep}}";
      }};
    }};
  }};
}}"#,
        system = system(),
        hash = sri(b"contents"),
        pad = "x".repeat(100),
    );
    fs::write(fx.flake.join("flake.nix"), flake).unwrap();
    let build = |dep: Vec<u8>, args: &[&str]| {
        let files = BTreeMap::from([("/dep.tar.gz", dep), ("/file", b"contents".to_vec())]);
        let proxy = serve(files, &ca);
        run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["-v", "build"])
            .args(args))
    };
    for package in [".#plain", ".#reads"] {
        assert_success(&build(tarball(LIB), &[package, "--dry-run"]));
    }
    fs::remove_dir_all(fx.base.join("xdg-cache/jdix/inputs")).unwrap();
    for (package, code, warnings) in [(".#plain", 0, 1), (".#reads", 1, 0)] {
        let out = build(b"<html>gone</html>".to_vec(), &[package]);
        let log = stderr(&out);
        assert!(log.contains("reusing the saved evaluation of "), "{log}");
        assert_eq!(out.status.code(), Some(code), "{log}");
        assert!(log.contains("flake input 'dep' is unavailable: "), "{log}");
        let warning = "warning: skipped flake input 'dep', which was not needed";
        assert_eq!(log.matches(warning).count(), warnings, "{log}");
    }
}

/// Grants each flake the cache beside it.
struct OwnCache;

impl TrustPolicy for OwnCache {
    fn decide(&self, flake: &Flake, _: &BTreeMap<String, String>) -> jdix_flake::Result<Applied> {
        let mut applied = Applied::default();
        let cache = flake.root.with_extension("cache");
        applied.substituters = Some(vec![format!("file://{}", cache.display())]);
        Ok(applied)
    }
}

fn library_settings(fx: &Fixture) -> Settings {
    let public = base64(fx.trusted.verifying_key().as_bytes());
    Settings {
        root: fx.root.clone(),
        cache_dir: fx.base.join("cache-dir"),
        substituters: Vec::new(),
        trusted_public_keys: vec![format!("{KEY_NAME}:{public}")],
        offline: true,
        connect_timeout: 0,
        system: None,
        warn_dirty: false,
        proxy: None,
        home: None,
        cores: None,
        access_tokens: Vec::new(),
        auto_gc: AutoGcPolicy::default(),
    }
}

fn library_session(fx: &Fixture) -> Session {
    Session::new(library_settings(fx), Box::new(Quiet), Box::new(OwnCache)).unwrap()
}

/// Lock a store path that only the cache beside the flake has. Return the
/// directory of the inputs already fetched.
fn store_path_input(fx: &Fixture) -> PathBuf {
    let nar = nar(&lib_tree());
    let hash = sri(&nar);
    let source = jdix_store::source::LargeSource::verify(&nar, &hash).unwrap();
    let path = source.source_path().unwrap();
    write_flake(
        fx,
        r#"url = "nixpkgs";"#,
        &format!(r#"{{"type": "path", "path": "{path}", "narHash": "{hash}", "lastModified": 0}}"#),
        r#"{"type": "indirect", "id": "nixpkgs"}"#,
    );
    let cache = fx.flake.with_extension("cache");
    fs::create_dir_all(cache.join("nar")).unwrap();
    publish_path(&cache, &path, &lib_tree(), &fx.trusted, KEY_NAME);
    fx.base.join("cache-dir/inputs")
}

#[test]
fn a_reused_evaluation_fetches_its_inputs_from_its_own_caches() {
    let fx = Fixture::new();
    let inputs = store_path_input(&fx);
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
    let parse = |dir: &Path| jdix_flake::flakeref::parse_flake(dir.to_str().unwrap(), None);
    let (flake, other) = (parse(&fx.flake).unwrap(), parse(&other).unwrap());

    let evaluate = |session: &Session| {
        let fetches = session.fetches();
        session.evaluate(&flake, Installable::Package("one"), &fetches)
    };
    evaluate(&library_session(&fx)).unwrap();
    fs::remove_dir_all(&inputs).unwrap();
    let fetched = || fs::read_dir(&inputs).unwrap().count();
    let session = library_session(&fx);
    let evaluation = evaluate(&session).unwrap();
    assert_eq!(fetched(), 0, "a reused evaluation fetched its inputs");
    // The session now has the grants of the other flake, and keeps them.
    session.open(&other).unwrap();
    let granted = session.substituters.borrow().clone();
    evaluation.inputs(&session).unwrap();
    assert_ne!(fetched(), 0);
    assert_eq!(*session.substituters.borrow(), granted);
}

#[test]
fn a_strict_capture_of_a_saved_evaluation_still_needs_every_input() {
    use jdix_flake::devenv::{Captured, capture_dir, capture_dir_available};

    let fx = Fixture::new();
    let inputs = store_path_input(&fx);
    // No cache has the package, and nothing here may build it.
    let capture = |capture: fn(&Session, &Path, &str) -> jdix_flake::Result<Captured>| {
        let mut session = library_session(&fx);
        // A local build would ask for the inputs itself.
        session.no_build = true;
        let captured = capture(&session, &fx.flake, "one");
        captured.map(|_| ()).unwrap_err().to_string()
    };
    let missing = "locked store path is not in the binary cache";
    let err = capture(capture_dir);
    assert!(!err.contains(missing), "{err}");
    fs::remove_dir_all(&inputs).unwrap();
    fs::remove_dir_all(fx.flake.with_extension("cache")).unwrap();
    let err = capture(capture_dir);
    assert!(err.contains(missing), "{err}");
    let err = capture(capture_dir_available);
    assert!(!err.contains(missing), "{err}");
}

/// It has a finished shell without waiting only if no input has to be downloaded.
#[test]
fn a_strict_capture_downloads_no_input_beside_another_command() {
    use jdix_flake::devenv::capture_dir;

    let fx = Fixture::new();
    let inputs = store_path_input(&fx);
    let evaluation = {
        let session = library_session(&fx);
        let flake = jdix_flake::flakeref::parse_flake(fx.flake.to_str().unwrap(), None).unwrap();
        let fetches = session.fetches();
        let shell = session.evaluate(&flake, Installable::DevShell(Some("one")), &fetches);
        shell.unwrap()
    };
    let value = serde_json::json!({ "TAG": { "type": "exported", "value": "mine" } });
    crate::keep_capture(&fx, &evaluation.resolved.closure.drv_path, value);
    let fetched = || fs::read_dir(&inputs).map_or(0, |entries| entries.count());
    assert_ne!(fetched(), 0);
    let hold = || {
        let runtime = fs::File::open(fx.root.join("runtime")).unwrap();
        jdix_core::FileLock::exclusive(runtime).unwrap()
    };
    let capture = || {
        capture_dir(&library_session(&fx), &fx.flake, "one")
            .map(|_| ())
            .unwrap()
    };
    let held = hold();
    capture();
    drop(held);

    fs::remove_dir_all(&inputs).unwrap();
    let held = hold();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(capture);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let seen = (waiting.is_finished(), fetched());
        drop(held);
        waiting.join().unwrap();
        assert_eq!(seen, (false, 0));
    });
    assert_ne!(fetched(), 0);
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

    // One input and all of them may have less on 32-bit hosts.
    let (one, all) = match usize::BITS {
        32 => ("512 MiB", "1 GiB"),
        _ => ("3 GiB", "6 GiB"),
    };
    let over_limit = format!(
        "source archive content exceeds size limit (limits: {one} and 1,000,000 entries for \
         one input, {all} and 2,000,000 entries for all inputs)"
    );
    for (path, reason) in [
        ("/page.tar.gz", "unsupported source archive format"),
        ("/large.tar.gz", over_limit.as_str()),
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

/// As in Nix, only the settings of the flake itself are asked about or applied,
/// also with `--accept-flake-config`.
#[test]
fn settings_of_an_input_are_neither_applied_nor_mentioned() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let settings = r#"nixConfig = {
        extra-substituters = [ "https://cache.example" ];
        extra-trusted-public-keys = [ "cache.example-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
        extra-trusted-substituters = [ "https://cache.example" ];
        sandbox = false;
    }; "#;
    let with_settings = LIB.replacen("{ ", &format!("{{ {settings}"), 1);
    let files = [("/plain.tar.gz", LIB), ("/settings.tar.gz", &with_settings)];
    let files = files.map(|(name, text)| (name.to_owned(), tarball(text)));
    let hosts = ["src.example", "cache.example"];
    let (proxy, requests) = serve_as(&hosts, files.into(), &ca);
    let jdix = |args: &[&str]| {
        run(fx
            .jdix()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(args))
    };
    let mut seen = Vec::new();
    for name in ["plain", "settings"] {
        let url = format!("https://src.example/{name}.tar.gz");
        write_flake(&fx, &format!(r#"url = "{url}";"#), "{}", "{}");
        fs::remove_file(fx.flake.join("flake.lock")).unwrap();
        assert_success(&jdix(&["lock"]));
        // Only the commands named as Nix's have the option.
        let accept = "--accept-flake-config";
        let commands: [&[&str]; 4] = [
            &["eval", "--raw", ".#needs"],
            &["build", "--dry-run", ".#one"],
            &["nix", "eval", accept, "--raw", ".#needs"],
            &["nix", "build", accept, "--dry-run", ".#one"],
        ];
        seen.push(commands.map(|args| {
            let out = jdix(args);
            assert_success(&out);
            (stdout(&out), stderr(&out))
        }));
    }
    assert_eq!(seen[0][0], ("lib".into(), String::new()));
    assert_eq!(seen[0], seen[1]);
    let requests = requests.lock().unwrap();
    assert!(requests.iter().any(|to| to.contains("src.example")));
    assert!(
        !requests.iter().any(|to| to.contains("cache.example")),
        "{requests:?}"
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
        commands.push(vec!["env", &one]);
        commands.push(vec!["dev", &one, "--", "true"]);
        commands.push(vec!["x", &one, "--", "true"]);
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

/// Looking up the proxy needs a thread. Without one, that is an error and no panic.
#[cfg(target_os = "linux")]
#[test]
fn a_download_without_a_free_thread_is_an_error() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let proxy = serve(BTreeMap::from([("/a.tar.gz", tarball(LIB))]), &ca);
    let mut command = fx.command("bash");
    command
        .env("SSL_CERT_FILE", &ca)
        .env("https_proxy", &proxy)
        // This user has more processes than one already.
        .args(["-c", "ulimit -u 1 && exec \"$@\"", "bash"])
        .arg(env!("CARGO_BIN_EXE_jdix"))
        .args(["eval", "--raw", "https://src.example/a.tar.gz#name"]);
    let out = run(&mut command);
    // The limit is not for root.
    if out.status.success() {
        skipped("root can start as many threads as it wants");
        return;
    }
    let log = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert!(log.contains("the system allows no further thread"), "{log}");
    assert!(!log.contains("panicked"), "{log}");
}
