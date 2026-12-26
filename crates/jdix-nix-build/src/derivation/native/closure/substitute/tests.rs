use super::*;
use crate::test_support::{TempDir, temp_dir};
use crate::{LocalFlake, derivation::store::nix32};
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use jdix_store::source::nar_from_files;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;

mod app;
mod concurrent;
#[cfg(target_os = "macos")]
mod develop;
#[cfg(target_os = "linux")]
mod libraries;

// Leave room for the canonical macOS temporary directory in both store paths.
const RUNTIME: &str = "/nix/store/11111111111111111111111111111111-synthetic-runtime-for-the-darwin-flake-binary-substitution-test";
const FLAKE: &str = r#"{
  outputs = { self }: let
    system = "aarch64-darwin";
    tool = derivation { name = "tool"; inherit system; builder = "/never-built"; };
  in {
    apps.aarch64-darwin.default = {
      type = "app";
      program = "${self.packages.aarch64-darwin.default.bin}/file";
    };
    packages.aarch64-darwin.default = derivation {
      name = "synthetic-package-for-the-darwin-flake-binary-substitution-test";
      inherit system;
      outputs = [ "out" "bin" ];
      builder = "${tool}/bin/builder";
    };
  };
}"#;

struct Fixture {
    // The store and every prefix a test relocated into hold read-only trees.
    tmp: TempDir,
    closure: FlakeClosure,
    store: PathBuf,
    prefix: PathBuf,
    client: Client,
    files: BTreeMap<String, Vec<u8>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::from(
            tempfile::Builder::new()
                .prefix("s")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .unwrap(),
        );
        let dir = tmp.path().canonicalize().unwrap();
        fs::write(dir.join("flake.nix"), FLAKE).unwrap();
        let local = LocalFlake::snapshot(&dir, |_| true).unwrap();
        let inputs = local
            .fetch::<io::Empty>(|_| panic!("no flake inputs"))
            .unwrap();
        let closure = local.closure(&inputs, "aarch64-darwin", "default").unwrap();
        assert_eq!(closure.derivations.len(), 2);
        let store = dir.join("store");
        let prefix = dir.join("p");
        for path in [&store, &prefix] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
        Self {
            tmp,
            closure,
            store,
            prefix,
            client: Client::new(&format!("test:{public}")).unwrap(),
            files: BTreeMap::new(),
        }
    }

    fn add_root(&mut self, data: &[u8], executable: bool) {
        let path = self.closure.outputs()["bin"].clone();
        self.add(&path, RUNTIME, data, executable);
    }

    fn add(&mut self, path: &str, reference: &str, data: &[u8], executable: bool) {
        let nar = nar_from_files([("file", data, executable)]).unwrap();
        self.add_nar(path, reference, nar);
    }

    fn add_nar(&mut self, path: &str, reference: &str, nar: Vec<u8>) {
        let hash = nix32(&Sha256::digest(&nar).into());
        let url = format!("nar/{}.nar", &hash[7..]);
        let size = nar.len();
        let fingerprint = format!("1;{path};{hash};{size};{reference}");
        let sig = SigningKey::from_bytes(&[7; 32]).sign(fingerprint.as_bytes());
        let info = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\n\
             FileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: test:{}\n",
            reference.trim_start_matches(STORE),
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        let key = format!("{}.narinfo", &path[STORE.len()..][..32]);
        self.files.insert(key, info.into_bytes());
        self.files.insert(url, nar);
    }

    fn fetch(&self, key: &str) -> io::Result<&[u8]> {
        self.files
            .get(key)
            .map(Vec::as_slice)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn install(&self) -> Result<Option<Report>, BuildError> {
        ClosurePlan::substitute(
            &self.closure,
            "bin",
            &self.client,
            &self.store,
            &self.prefix,
            &self.prefix,
            |key| self.fetch(key),
        )
    }
}

#[test]
fn relocates_only_the_signed_runtime_closure() {
    let mut fixture = Fixture::new();
    fixture.add_root(RUNTIME.as_bytes(), false);
    fixture.add(RUNTIME, "", b"42", false);
    let report = fixture.install().unwrap().unwrap();
    let [root, runtime] = &report.objects[..] else {
        panic!("expected only two objects")
    };
    assert_eq!(root.source.store_path, fixture.closure.outputs()["bin"]);
    assert_eq!(runtime.source.store_path, RUNTIME);
    assert_eq!(
        fs::read_to_string(root.path.join("file")).unwrap(),
        runtime.path.to_str().unwrap()
    );
    assert_eq!(fs::read(runtime.path.join("file")).unwrap(), b"42");
    let original = fixture
        .store
        .join(root.source.store_path.trim_start_matches(STORE));
    assert_eq!(fs::read_to_string(original.join("file")).unwrap(), RUNTIME);
}

#[test]
fn only_absent_root_metadata_is_a_miss() {
    let mut fixture = Fixture::new();
    assert!(fixture.install().unwrap().is_none());
    fixture.add_root(RUNTIME.as_bytes(), false);
    assert!(matches!(fixture.install(), Err(BuildError::Cache(_))));
    fixture.add(RUNTIME, "", b"42", false);
    let trusted = std::mem::take(&mut fixture.client);
    assert!(matches!(fixture.install(), Err(BuildError::Cache(_))));
    fixture.client = trusted;
    let (_, nar) = fixture
        .files
        .iter_mut()
        .find(|(key, _)| key.starts_with("nar/"))
        .unwrap();
    nar[0] ^= 1;
    assert!(matches!(fixture.install(), Err(BuildError::Cache(_))));
    assert!(fixture.prefix.read_dir().unwrap().next().is_none());
}

#[test]
fn failed_root_body_is_not_a_miss() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::NotFound.into())
        }
    }
    let fixture = Fixture::new();
    let result = ClosurePlan::substitute(
        &fixture.closure,
        "bin",
        &fixture.client,
        &fixture.store,
        &fixture.prefix,
        &fixture.prefix,
        |_| Ok(Broken),
    );
    assert!(matches!(result, Err(BuildError::Cache(_))));
}

/// The signature of a fixed output does not make up for what its pin rules out.
#[test]
fn a_cached_fixed_output_must_satisfy_its_pin() {
    let mut fixture = Fixture::new();
    fixture.add_root(b"42", true);
    fixture.add(RUNTIME, "", b"42", false);
    let drv = fixture.closure.drv_path.clone();
    let root = fixture.closure.derivations.get_mut(&drv).unwrap();
    // A pin that does not belong to the output path.
    root.json["outputs"]["bin"]["hash"] = "unsupported".into();
    let err = fixture.install().err().unwrap();
    assert!(matches!(&err, Invalid(_)), "{err}");
    assert!(fixture.prefix.read_dir().unwrap().next().is_none());

    // A fixed output has no references.
    let object = crate::LocalObject {
        store_path: fixture.closure.outputs()["bin"].clone(),
        nar_hash: String::new(),
        path: fixture.prefix.clone(),
        references: [RUNTIME.to_owned()].into(),
    };
    let json = &fixture.closure.derivations[&drv].json;
    let err = crate::closure::check_cached_pin(&drv, json, &object).unwrap_err();
    assert!(
        matches!(&err, BuildError::Fixed { reason, .. } if reason.contains("references")),
        "{err}"
    );
}

#[test]
fn rejects_invalid_requests_before_fetch() {
    let mut fixture = Fixture::new();
    let attempt = |closure: &FlakeClosure, name, prefix: &Path| {
        ClosurePlan::substitute::<io::Empty>(
            closure,
            name,
            &fixture.client,
            &fixture.store,
            &fixture.prefix,
            prefix,
            |_| panic!("invalid request reached the cache"),
        )
    };
    assert!(matches!(
        attempt(&fixture.closure, "missing", &fixture.prefix),
        Err(Invalid(_))
    ));
    assert!(matches!(
        attempt(&fixture.closure, "bin", &fixture.store),
        Err(Invalid(_))
    ));
    let root = fixture
        .closure
        .derivations
        .get_mut(&fixture.closure.drv_path)
        .unwrap();
    root.outputs
        .insert("bin".into(), root.outputs["out"].clone());
    assert!(matches!(
        attempt(&fixture.closure, "bin", &fixture.prefix),
        Err(Invalid(_))
    ));
    fixture.closure.derivations.clear();
    assert!(matches!(
        attempt(&fixture.closure, "bin", &fixture.prefix),
        Err(Invalid(_))
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn signs_the_relocated_macho_from_the_cache() {
    use std::process::Command;
    let mut fixture = Fixture::new();
    let dir = fixture.store.parent().unwrap();
    let src = dir.join("main.c");
    let bin = dir.join("main");
    fs::write(&src, "int main(void) { return 0; }").unwrap();
    assert!(
        Command::new("/usr/bin/cc")
            .arg(src)
            .arg("-o")
            .arg(&bin)
            .arg(format!("-Wl,-rpath,{RUNTIME}/lib"))
            .status()
            .unwrap()
            .success()
    );
    fixture.add_root(&fs::read(bin).unwrap(), true);
    fixture.add(RUNTIME, "", b"42", false);
    let report = fixture.install().unwrap().unwrap();
    assert_eq!(report.macho_files_signed, 1);
    let binary = report.objects[0].path.join("file");
    let paths = Command::new("/usr/bin/otool")
        .arg("-l")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(paths.status.success());
    let paths = String::from_utf8(paths.stdout).unwrap();
    assert!(paths.contains(&format!("{}/lib", report.objects[1].path.display())));
    assert!(!paths.contains(RUNTIME));
    assert!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(binary)
            .status()
            .unwrap()
            .success()
    );
}

mod replay;
