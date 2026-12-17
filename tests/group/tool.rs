use super::{
    SYSTEM, base64, directory, directory_with_mode, fresh_root, private_dir, signed_cache, writable,
};
use mise_pkg::nix::nixpkgs::{
    LargeSource, SelectError, ToolRecord, select, select_tool, select_tool_locked,
};
use mise_pkg::nix::{Client, InstallError};
use sha2::{Digest, Sha256};
use std::io;

const MODULE: &str = r#"{ system, ... }:
  let
    mk = outputs: derivation {
      name = "demo-tool-2.0"; inherit system outputs; builder = "/never-run";
    } // { version = "rolling"; };
    single = mk [ "out" ];
    split = mk [ "out" "bin" ];
  in {
    inherit single;
    alias = single // { pname = "renamed"; bin = throw "unrelated passthrough"; };
    nested.demo = split // { pname = throw "not used"; meta.mainProgram = "demo"; };
    forged = split // { bin = single.out; };
    missing = mk [ "lib" ];
    escape = single // { meta.mainProgram = "../other"; };
    invalid = single // { meta.mainProgram = null; };
  }"#;

fn archive(module: &str) -> Vec<u8> {
    directory(&[("default.nix", module)])
}

fn source(nar: &[u8]) -> LargeSource<'_> {
    let pin = format!("sha256-{}", base64(&Sha256::digest(nar)));
    LargeSource::verify(nar, &pin).unwrap()
}

#[test]
fn chooses_the_declared_binary_and_a_single_program_name() {
    let nar = archive(MODULE);
    let source = source(&nar);
    for (attr, output, program) in [
        ("single", "out", "demo-tool"),
        ("alias", "out", "renamed"),
        ("nested.demo", "bin", "demo"),
    ] {
        let lock = select_tool(&source, SYSTEM, attr).unwrap().record();
        assert_eq!(lock.main_program, program);
        assert_eq!(
            &lock.selection,
            select(&source, SYSTEM, attr, output).unwrap().record()
        );
    }
    for attr in ["forged", "missing", "escape", "invalid", "unknown"] {
        assert!(select_tool(&source, SYSTEM, attr).is_err(), "{attr}");
    }
    // Named library selection must not force program metadata.
    assert!(select(&source, SYSTEM, "invalid", "out").is_ok());
}

#[test]
fn replay_rechecks_the_source_output_and_program() {
    let nar = archive(MODULE);
    let snapshot = source(&nar);
    let tool = select_tool(&snapshot, SYSTEM, "nested.demo").unwrap();
    let lock: ToolRecord =
        serde_json::from_slice(&serde_json::to_vec(&tool.record()).unwrap()).unwrap();
    let replay = |source: &LargeSource<'_>, lock: &ToolRecord| {
        select_tool_locked(source, SYSTEM, "nested.demo", lock)
    };
    assert_eq!(replay(&snapshot, &lock).unwrap().record(), lock);
    let changed = archive(&format!("{MODULE}\n"));
    assert!(matches!(
        replay(&source(&changed), &lock),
        Err(SelectError::LockMismatch)
    ));
    let mut forged = lock.clone();
    forged.main_program = "different".into();
    assert!(matches!(
        replay(&snapshot, &forged),
        Err(SelectError::LockMismatch)
    ));
    forged = lock;
    forged.selection = select(&snapshot, SYSTEM, "nested.demo", "out")
        .unwrap()
        .record()
        .clone();
    assert!(matches!(
        replay(&snapshot, &forged),
        Err(SelectError::LockMismatch)
    ));
}

#[test]
fn checks_signed_contents_and_requires_an_executable_without_running_it() {
    let nar = archive(MODULE);
    let tool = select_tool(&source(&nar), SYSTEM, "nested.demo").unwrap();
    let object = &tool.output().record().store_path;
    let executable = directory_with_mode(&[("bin/demo", "inert fixture")], true);
    for (bytes, ok) in [
        (executable, true),
        (directory(&[("bin/demo", "data")]), false),
    ] {
        let parent = private_dir();
        let store = parent.path().join("store");
        let prefix = fresh_root(parent.path(), "tool");
        let (client, cache) = signed_cache(&[(object, bytes, &[])]);
        let fetch = |key: &str| Ok(&cache[key][..]);
        assert!(matches!(
            tool.install(&Client::default(), &store, &prefix, fetch),
            Err(InstallError::Cache(_))
        ));
        assert_eq!(prefix.read_dir().unwrap().count(), 0);
        let result = tool.install(&client, &store, &prefix, fetch);
        writable(&store);
        if ok {
            assert_eq!(result.unwrap().objects[0].source.store_path, *object);
        } else {
            assert!(
                matches!(result, Err(InstallError::Local(e)) if e.kind() == io::ErrorKind::InvalidInput)
            );
        }
    }
}
