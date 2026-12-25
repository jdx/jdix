//! Damaged entries of the source cache.
use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Stdio;

struct Setup {
    fx: Fixture,
    ca: PathBuf,
    proxy: String,
    requests: Requests,
    nar: Vec<u8>,
    entry: PathBuf,
}

const URL: &str = "https://src.example/good.tar.gz";

impl Setup {
    /// A flake whose input `dep` is served and cached.
    fn new() -> Self {
        Self::serving(tarball(LIB))
    }

    fn serving(file: Vec<u8>) -> Self {
        let fx = Fixture::new();
        let ca = fx.base.join("ca.pem");
        let files = BTreeMap::from([("/good.tar.gz".to_owned(), file)]);
        let (proxy, requests) = serve_as(&["src.example"], files, &ca);
        let nar = nar(&lib_tree());
        let hash = sri(&nar);
        let source = format!(r#""type": "tarball", "url": "{URL}""#);
        write_flake(
            &fx,
            &format!(r#"url = "{URL}";"#),
            &format!(r#"{{{source}, "narHash": "{hash}"}}"#),
            &format!("{{{source}}}"),
        );
        // The entry has the name that 1.5.0 gave it.
        let dir = fx.base.join("xdg-cache/jdix/inputs");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let entry = dir.join(hex::encode(Sha256::digest(&hash)));
        Self {
            fx,
            ca,
            proxy,
            requests,
            nar,
            entry,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.fx.jdix();
        command
            .env("SSL_CERT_FILE", &self.ca)
            .env("https_proxy", &self.proxy)
            .args(["eval", "--raw"])
            .args(args);
        command
    }

    fn eval(&self, args: &[&str]) -> Output {
        run(&mut self.command(args))
    }

    fn spoil(&self) -> Vec<u8> {
        let mut bad = self.nar.clone();
        let at = bad.windows(7).position(|w| w == b"outputs").unwrap();
        bad[at] = b'O';
        self.put(&bad);
        bad
    }

    fn put(&self, bytes: &[u8]) {
        let _ = fs::remove_file(&self.entry);
        fs::write(&self.entry, bytes).unwrap();
    }

    fn warning(&self) -> String {
        format!(
            "warning: the cached copy {} of 'dep' is damaged and gets fetched again\n",
            self.entry.display()
        )
    }

    fn names(&self) -> usize {
        fs::read_dir(self.entry.parent().unwrap()).unwrap().count()
    }
}

#[test]
fn a_damaged_entry_is_replaced_with_one_line() {
    let setup = Setup::new();
    let check = |line: String, requests: usize| {
        setup.requests.lock().unwrap().clear();
        let out = setup.eval(&[".#needs"]);
        assert_success(&out);
        assert_eq!((stdout(&out), stderr(&out)), ("lib".into(), line));
        let asked = setup.requests.lock().unwrap();
        let asked = asked.iter().filter(|url| url.ends_with(".tar.gz"));
        assert_eq!(asked.count(), requests);
        assert_eq!(fs::read(&setup.entry).unwrap(), setup.nar);
        assert_eq!(setup.names(), 1);
    };
    // An intact entry that an earlier release wrote is used as it is.
    setup.put(&setup.nar);
    check(String::new(), 0);
    let mut longer = setup.nar.clone();
    longer.extend([0; 8]);
    for bad in [
        setup.spoil(),
        setup.nar[..setup.nar.len() / 2].to_vec(),
        longer,
        Vec::new(),
    ] {
        setup.put(&bad);
        check(setup.warning(), 1);
        check(String::new(), 0);
    }
    // A link is not followed, wherever it leads.
    let target = setup.fx.base.join("target");
    fs::write(&target, &setup.nar).unwrap();
    fs::remove_file(&setup.entry).unwrap();
    symlink(&target, &setup.entry).unwrap();
    check(setup.warning(), 1);
    assert!(!setup.entry.is_symlink());
}

#[test]
fn offline_the_error_names_the_entry_and_the_repair() {
    let setup = Setup::new();
    let bad = setup.spoil();
    // Also if nothing needs the input.
    for attr in [".#needs", ".#ok"] {
        let out = setup.eval(&["--offline", attr]);
        assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
        let err = stderr(&out);
        let expected = format!(
            "the cached copy {} is damaged. Run this again with network access to replace it",
            setup.entry.display()
        );
        assert!(err.contains(&expected), "{err}");
        assert!(!err.contains("warning"), "{err}");
        assert_eq!(fs::read(&setup.entry).unwrap(), bad);
    }
    assert!(setup.requests.lock().unwrap().is_empty());
}

#[test]
fn a_wrong_download_does_not_replace_a_damaged_entry() {
    let setup = Setup::serving(tarball("{ outputs = _: { }; }"));
    let bad = setup.spoil();
    for attr in [".#needs", ".#ok"] {
        let out = setup.eval(&[attr]);
        assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
        assert!(
            stderr(&out).contains("SHA-256 mismatch"),
            "{}",
            stderr(&out)
        );
        assert_eq!(fs::read(&setup.entry).unwrap(), bad);
        assert_eq!(setup.names(), 1);
    }
}

#[test]
fn a_read_only_cache_keeps_its_damaged_entry() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let setup = Setup::new();
    let bad = setup.spoil();
    let dir = setup.entry.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let out = setup.eval(&[".#needs"]);
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let kept = fs::read(&setup.entry).unwrap();
    assert_eq!(kept, bad);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let expected = format!("{} is damaged and was not replaced", setup.entry.display());
    assert!(err.contains(&expected), "{err}");
}

#[test]
fn a_killed_repair_leaves_the_entry_whole() {
    let setup = Setup::new();
    // From before the request until after the new entry is in place.
    for wait in (0..60).step_by(4) {
        let bad = setup.spoil();
        let mut child = setup.command(&[".#needs"]).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(wait));
        let _ = child.kill();
        child.wait().unwrap();
        let found = fs::read(&setup.entry).unwrap();
        assert!(found == bad || found == setup.nar);
        let out = setup.eval(&[".#needs"]);
        assert_success(&out);
        assert_eq!(fs::read(&setup.entry).unwrap(), setup.nar);
        // This also removed what was left.
        assert_eq!(setup.names(), 1);
    }
}

#[test]
fn a_damaged_store_path_is_substituted_again() {
    let fx = Fixture::new();
    let nar = nar(&lib_tree());
    let hash = sri(&nar);
    let source = jdix_store::source::LargeSource::verify(&nar, &hash).unwrap();
    let path = source.source_path().unwrap();
    write_flake(
        &fx,
        r#"url = "nixpkgs";"#,
        &format!(r#"{{"type": "path", "path": "{path}", "narHash": "{hash}", "lastModified": 0}}"#),
        r#"{"type": "indirect", "id": "nixpkgs"}"#,
    );
    let entry = fx.base.join("xdg-cache/jdix/inputs");
    let entry = entry.join(hex::encode(Sha256::digest(&hash)));
    let eval = |args: &[&str]| run(fx.jdix().args(["eval", "--raw"]).args(args));
    // Create the cache.
    assert_eq!(eval(&[".#needs"]).status.code(), Some(1));
    let stops = |args: &[&str]| {
        for attr in [".#needs", ".#ok"] {
            fs::write(&entry, b"damaged").unwrap();
            let out = eval(&[args, &[attr]].concat());
            assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
            let err = stderr(&out);
            let expected = format!("the cached copy {} is damaged. Run", entry.display());
            assert!(err.contains(&expected), "{err}");
            assert_eq!(fs::read(&entry).unwrap(), b"damaged");
        }
    };
    // No cache has it.
    stops(&["--offline"]);
    stops(&[]);

    publish_path(&fx.cache, &path, &lib_tree(), &fx.trusted, KEY_NAME);
    for _ in 0..2 {
        fs::write(&entry, b"damaged").unwrap();
        let out = eval(&[".#needs"]);
        assert_success(&out);
        let warning = format!(
            "warning: the cached copy {} of 'dep' is damaged and gets fetched again\n",
            entry.display()
        );
        assert_eq!((stdout(&out), stderr(&out)), ("lib".into(), warning));
        assert_eq!(fs::read(&entry).unwrap(), nar);
    }
}

#[test]
fn processes_at_once_repair_one_entry() {
    let setup = Setup::new();
    for _ in 0..3 {
        setup.spoil();
        let running: Vec<_> = (0..4)
            .map(|_| {
                let mut command = setup.command(&[".#needs"]);
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                command.spawn().unwrap()
            })
            .collect();
        for child in running {
            let out = child.wait_with_output().unwrap();
            assert_success(&out);
            assert_eq!(stdout(&out), "lib");
        }
        assert_eq!(fs::read(&setup.entry).unwrap(), setup.nar);
        assert_eq!(setup.names(), 1);
    }
}
