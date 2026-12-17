#![cfg(all(feature = "nix-eval", any(target_os = "linux", target_os = "macos")))]

use mise_pkg::nix::{
    Client, InstallError,
    nixpkgs::{LargeSource, Record, SelectError, select, select_locked},
};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

const SYSTEM: &str = "x86_64-linux";
const PIN: &str = "sha256-ZvABPWOZzYMnKAloml3aZ6TMJrMwGYdesNwAcsg70Wg=";
// Store paths independently evaluated with Nix 2.36.0, no builders.
const ROOT: &str = "/nix/store/q40irvak377lvcgc4n6fzcn9x0yidkqm-tiny";
const MODULE: &str = r#"{ system, config, overlays }:
  assert config == {} && overlays == [];
  let
    mk = attrs: derivation ({ name = "tiny"; inherit system; builder = "/dummy"; } // attrs)
      // { version = "rolling"; };
    tiny = mk {};
    split = mk { name="split"; outputs=["dev" "out"]; args=["foo" 3 false null];
      bool=true; value=[ "a" "b" ]; n=null; };
  in {
    inherit tiny split;
    group."3-test" = tiny;
    fake = tiny // { outPath = split.outPath; };
    forged = tiny // { out = tiny.out // { outPath = split.outPath; }; };
    wrong = mk { system = "other"; };
    alias = tiny // { dev = tiny.out; };
    ignored = throw "do not evaluate";
  }"#;

fn nar(tokens: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for token in tokens {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

fn archive() -> Vec<u8> {
    nar(&[
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "default.nix",
        "node",
        "(",
        "type",
        "regular",
        "contents",
        MODULE,
        ")",
        ")",
        ")",
    ])
}

#[test]
fn named_outputs_come_from_the_selected_derivation() {
    let bytes = archive();
    let source = LargeSource::verify(&bytes, PIN).unwrap();
    let choose = |attr: &str, output: &str| select(&source, SYSTEM, attr, output);
    let dev = choose("split", "dev").unwrap();
    let out = choose("split", "out").unwrap();
    assert_eq!(out.record().drv_path, dev.record().drv_path);
    assert_eq!(
        dev.record().store_path,
        "/nix/store/s2gb318a6pcxzlp0q7r525zlih5clq3s-split-dev"
    );
    assert_eq!(
        out.record().store_path,
        "/nix/store/2xyl0ppgb40z749flncapjmvpsdflcq9-split"
    );
    assert_eq!(
        choose("group.3-test", "out").unwrap().record().store_path,
        ROOT
    );
    for (attr, output) in [
        ("fake", "out"),
        ("forged", "out"),
        ("wrong", "out"),
        ("alias", "dev"),
        ("tiny", "bin"),
        ("tiny", "drvAttrs"),
    ] {
        assert!(
            matches!(choose(attr, output), Err(SelectError::InvalidOutput)),
            "{attr}.{output}"
        );
    }
    assert!(matches!(
        choose("missing", "out"),
        Err(SelectError::Evaluation(_))
    ));
}

#[test]
fn requests_never_inject_expressions_or_change_the_target() {
    let bytes = archive();
    let source = LargeSource::verify(&bytes, PIN).unwrap();
    for (system, attr, output) in [
        ("x86_64-linux\"", "tiny", "out"),
        (SYSTEM, "${abort \"boom\"}", "out"),
        (SYSTEM, "group..tiny", "out"),
        (SYSTEM, "tiny", "dev.out"),
        (SYSTEM, "tiny", ""),
        (SYSTEM, "tiny", "out\";"),
    ] {
        assert!(matches!(
            select(&source, system, attr, output),
            Err(SelectError::InvalidRequest)
        ));
    }
}

#[test]
fn a_saved_selection_cannot_redirect_a_request() {
    let mut bytes = archive();
    let source = LargeSource::verify(&bytes, PIN).unwrap();
    let selected = select(&source, SYSTEM, "tiny", "out").unwrap();
    let mut data = serde_json::to_value(selected.record()).unwrap();
    for field in [
        "system",
        "source_nar_hash",
        "attr",
        "output",
        "version",
        "drv_path",
        "store_path",
    ] {
        let original = data[field].take();
        data[field] = "changed".into();
        let lock: Record = serde_json::from_value(data.clone()).unwrap();
        assert!(matches!(
            select_locked(&source, SYSTEM, "tiny", "out", &lock),
            Err(SelectError::LockMismatch)
        ));
        data[field] = original;
    }
    bytes[0] ^= 1;
    assert!(LargeSource::verify(&bytes, PIN).is_err());
}

// Synthetic regular-file NAR signed using Ed25519 test seed 00 01 ... 1f.
fn fetch(key: &str) -> io::Result<Cursor<Vec<u8>>> {
    const HASH: &str = "0sg9f58l1jj88w6pdrfdpj5x9b1zrwszk84j81zvby36q9whhhqa";
    if key == "q40irvak377lvcgc4n6fzcn9x0yidkqm.narinfo" {
        let info = format!(
            "StorePath: {ROOT}\nNarHash: sha256:{HASH}\nNarSize: 120\n\
             FileSize: 120\nFileHash: sha256:{HASH}\nCompression: none\nURL: nar/{HASH}.nar\n\
             Sig: test:slgrKSVxEaOQVPOAY8T237cbO0iCp/5+yci10SDmsgRQ84vmu759mjoadMCwKeVgUW37D9mIfeIhg2LufrpkCg==\n"
        );
        return Ok(Cursor::new(info.into_bytes()));
    }
    assert_eq!(key, format!("nar/{HASH}.nar"));
    Ok(Cursor::new(nar(&[
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        "hello",
        ")",
    ])))
}

#[test]
fn verify_resolve_and_install_without_a_catalog() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = archive();
    let source = LargeSource::verify(&bytes, PIN)?;
    let selected = select(&source, SYSTEM, "tiny", "out")?;
    assert_eq!(selected.record().version, "rolling");
    let lock = serde_json::to_string(selected.record())?;
    let output = select_locked(
        &source,
        SYSTEM,
        "tiny",
        "out",
        &serde_json::from_str(&lock)?,
    )?;
    drop(source);
    drop(bytes);
    let client = Client::new("test:A6EHv/POEL4dcN0Y50vAmWfk1jCbpQ1fHdyGZBJVMbg=")?;
    let objects = output.resolve(&client, fetch)?;
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].store_path, ROOT);
    let parent = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?;
    let store = parent.path().join("store");
    let prefix = parent.path().join("out");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    assert!(matches!(
        output.install(&Client::default(), &store, &prefix, fetch),
        Err(InstallError::Cache(_))
    ));
    assert!(fs::read_dir(&prefix)?.next().is_none());
    let report = output.install(&client, &store, &prefix, fetch)?;
    assert_eq!(report.objects[0].source.store_path, ROOT);
    assert_eq!(fs::read(&report.objects[0].path)?, b"hello");
    Ok(())
}

// Offline check against nixpkgs 42f17a57f4f6e33b3de3dca0a2a5ea5233169d02.
// Supply the uncompressed source NAR and a local cache snapshot. No builders,
// downloads, package execution or writable system Nix store required.
#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[ignore = "requires NIXPKGS_NAR and NIXPKGS_CACHE for the pinned Linux closures"]
fn install_pinned_nixpkgs_offline() -> Result<(), Box<dyn std::error::Error>> {
    use mise_pkg::nix::nixpkgs::{select_tool, select_tool_locked};
    use std::io::Read;
    use std::path::PathBuf;
    // The private store publishes immutable directories. Make only this
    // test's directories removable on exit, including after a failed check.
    // Never follow a symlink to a dependency or an unrelated directory.
    struct Scratch(tempfile::TempDir);
    impl Drop for Scratch {
        fn drop(&mut self) {
            fn writable(dir: &Path) -> io::Result<()> {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        writable(&entry.path())?;
                    }
                }
                Ok(())
            }
            if let Err(error) = writable(self.0.path()) {
                eprintln!("temporary store cleanup failed: {error}");
            }
        }
    }

    let mut bytes = Vec::new();
    fs::File::open(std::env::var_os("NIXPKGS_NAR").unwrap())?
        .take(LargeSource::MAX_NAR as u64 + 1)
        .read_to_end(&mut bytes)?;
    let source = LargeSource::verify(
        &bytes,
        "sha256-RaKngusl5I8pNi8RfrVvsHq3NZe7eFWzDlb01+hEVqY=",
    )?;
    let cache = PathBuf::from(std::env::var_os("NIXPKGS_CACHE").unwrap());
    let read = |key: &str| fs::File::open(cache.join(key));
    let client = Client::default();
    let scratch = Scratch(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?,
    );
    let dir = &scratch.0;
    let store = dir.path().join("store");
    for (attr, output, root) in [
        (
            "hello",
            "out",
            "/nix/store/wzr035k31pmpn2caabq8qwv1npg571z9-hello-2.12.3",
        ),
        (
            "jq",
            "bin",
            "/nix/store/xvd6920kffyyshg7mbw5wvfk6lg9wfkl-jq-1.8.2-bin",
        ),
    ] {
        let tool = select_tool(&source, SYSTEM, attr)?;
        let lock = tool.record();
        assert_eq!(lock.selection.output, output);
        assert_eq!(lock.selection.store_path, root);
        assert_eq!(lock.main_program, attr);
        if attr == "hello" {
            assert_eq!(lock.selection.version, "2.12.3");
            assert_eq!(
                lock.selection.drv_path,
                "/nix/store/vlp8xby1jjmif5hdsck5vfdq4fljpvli-hello-2.12.3.drv"
            );
        }
        let replay = select_tool_locked(&source, SYSTEM, attr, &lock)?;
        let objects = replay.output().resolve(&client, read)?;
        let prefix = dir.path().join(attr);
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let report = replay.install(&client, &store, &prefix, read)?;
        assert_eq!(report.objects.len(), objects.len());
        assert_eq!(report.objects[0].source.store_path, root);
        let installed = report.objects[0]
            .path
            .join("bin")
            .join(attr)
            .canonicalize()?;
        assert!(installed.starts_with(&prefix) && installed.is_file());
    }
    // A valid signed library closure is not necessarily a runnable tool.
    let library = select_tool(&source, SYSTEM, "zlib")?;
    assert_eq!(
        library.output().record().store_path,
        "/nix/store/l3p6y554mkxi4vipnnp8809kxj0g1lyv-zlib-1.3.2"
    );
    let prefix = dir.path().join("zlib");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    assert!(
        matches!(library.install(&client, &store, &prefix, read), Err(InstallError::Local(e)) if e.kind() == io::ErrorKind::NotFound)
    );
    assert!(
        prefix
            .read_dir()?
            .any(|entry| entry.unwrap().path().join("lib/libz.so").is_file())
    );
    Ok(())
}
