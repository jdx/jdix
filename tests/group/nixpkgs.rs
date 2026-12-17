#[path = "tool.rs"]
mod tool;

use super::{SYSTEM, base64, fresh_root, nar_tokens, private_dir, signed_cache};
use mise_pkg::group::{Error, Local};
use mise_pkg::nix::nixpkgs::{LargeSource, Output, install_group, select, select_locked};
use mise_pkg::nix::{Client, InstallError};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const DEP: &str = "/nix/store/11111111111111111111111111111111-private";
const SOURCE: &str = r#"{ system, ... }: {
  demo = derivation {
    name = "demo"; inherit system; builder = "/never-run";
    outputs = [ "out" "dev" ];
  } // { version = "rolling"; };
}"#;

// Each fixture has at most one file below each top-level directory.
// Entries are supplied in NAR order.
fn directory(entries: &[(&str, &str)]) -> Vec<u8> {
    directory_with_mode(entries, false)
}

fn directory_with_mode(entries: &[(&str, &str)], executable: bool) -> Vec<u8> {
    let mut tokens = vec!["nix-archive-1", "(", "type", "directory"];
    for &(path, contents) in entries {
        let mut depth = 0;
        for component in path.split('/') {
            if depth > 0 {
                tokens.extend(["type", "directory"]);
            }
            tokens.extend(["entry", "(", "name", component, "node", "("]);
            depth += 1;
        }
        tokens.extend(["type", "regular"]);
        if executable {
            tokens.extend(["executable", ""]);
        }
        tokens.extend(["contents", contents]);
        tokens.extend(std::iter::repeat_n(")", 2 * depth));
    }
    tokens.push(")");
    nar_tokens(&tokens.iter().map(|s| s.as_bytes()).collect::<Vec<_>>())
}

fn outputs(system: &str, module: &str) -> [Output; 2] {
    let nar = directory(&[("default.nix", module)]);
    let pin = format!("sha256-{}", base64(&Sha256::digest(&nar)));
    let source = LargeSource::verify(&nar, &pin).unwrap();
    ["dev", "out"].map(|name| {
        let output = select(&source, system, "demo", name).unwrap();
        select_locked(&source, system, "demo", name, output.record()).unwrap()
    })
}

// The cache publishes read-only trees. Restore owner permissions for cleanup.
fn writable(root: &Path) {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            writable(&entry.path());
        }
    }
}

#[test]
fn discovers_selected_outputs_without_activating_transitive_dependencies() {
    let parent = private_dir();
    let store = parent.path().join("store");
    let root = fresh_root(parent.path(), "group");
    let selected = outputs(SYSTEM, SOURCE);
    let dev = &selected[0].record().store_path;
    let out = &selected[1].record().store_path;
    let headers = directory(&[
        ("include/demo.h", ""),
        ("lib/pkgconfig/demo.pc", &format!("libdir={out}/lib\n")),
        ("nix-support/setup-hook", "exit 1"),
        ("share/cmake/demo/config.cmake", ""),
    ]);
    let libs = directory(&[("lib/libdemo.so", DEP), ("share/pkgconfig/lib.pc", "")]);
    let dep = directory(&[
        ("include/private.h", ""),
        ("lib/pkgconfig/private.pc", ""),
        ("share/cmake/private/config.cmake", ""),
    ]);
    let (client, cache) =
        signed_cache(&[(dev, headers, &[out]), (out, libs, &[DEP]), (DEP, dep, &[])]);
    let installed =
        install_group(&selected, &client, &store, &root, |key| Ok(&cache[key][..])).unwrap();
    writable(&store);
    let Local::Nix(reports) = installed.local else {
        panic!("expected Nix")
    };
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].objects.len(), 3);
    assert_eq!(reports[1].objects.len(), 2);
    let headers = &reports[0].objects[0].path;
    let libs = &reports[1].objects[0].path;
    assert!(headers.starts_with(root.join("0")));
    assert!(libs.starts_with(root.join("1")));
    let pc = headers.join("lib/pkgconfig");
    assert_eq!(
        fs::read_to_string(pc.join("demo.pc")).unwrap(),
        format!("libdir={}/lib\n", reports[0].objects[1].path.display())
    );
    let package = installed.environment;
    assert_eq!(package.include_dirs, [headers.join("include")]);
    assert_eq!(
        package.library_dirs,
        [headers.join("lib"), libs.join("lib")]
    );
    let env = mise_pkg_env::activation(&[package], &BTreeMap::new()).unwrap();
    assert_eq!(
        env,
        BTreeMap::from([
            (
                "PKG_CONFIG_PATH".into(),
                std::env::join_paths([pc, libs.join("share/pkgconfig")]).unwrap()
            ),
            ("CMAKE_PREFIX_PATH".into(), headers.as_os_str().to_owned()),
        ])
    );
}

#[test]
fn rejects_incoherent_groups_before_fetch_or_output_creation() {
    let parent = private_dir();
    let store = parent.path().join("store");
    let root = fresh_root(parent.path(), "group");
    let check = |outputs: &[Output], store: &Path| {
        install_group(
            outputs,
            &Client::default(),
            store,
            &root,
            |_| -> io::Result<&[u8]> { panic!("invalid group reached the cache") },
        )
        .unwrap_err()
    };
    assert!(matches!(check(&[], &store), Error::EmptyGroup));
    for [_, other] in [
        outputs("aarch64-darwin", SOURCE),
        outputs(SYSTEM, &format!("{SOURCE}\n")),
    ] {
        let [dev, _] = outputs(SYSTEM, SOURCE);
        assert!(matches!(check(&[dev, other], &store), Error::Local(_)));
    }
    let [dev, _] = outputs(SYSTEM, SOURCE);
    let [again, _] = outputs(SYSTEM, SOURCE);
    assert!(matches!(check(&[dev, again], &store), Error::Local(_)));
    assert!(matches!(
        check(&outputs(SYSTEM, SOURCE), &root.join("store")),
        Error::Local(_)
    ));
    assert_eq!(root.read_dir().unwrap().count(), 0);
}

#[test]
fn a_bad_signature_on_the_second_output_fails_the_group() {
    let parent = private_dir();
    let store = parent.path().join("store");
    let root = fresh_root(parent.path(), "group");
    let selected = outputs(SYSTEM, SOURCE);
    let dev = &selected[0].record().store_path;
    let out = &selected[1].record().store_path;
    let (client, mut cache) =
        signed_cache(&[(dev, directory(&[]), &[]), (out, directory(&[]), &[])]);
    let info = cache
        .get_mut(&mise_pkg::narinfo_path(out).unwrap())
        .unwrap();
    let i = info.len() - 8;
    info[i] = if info[i] == b'A' { b'B' } else { b'A' };
    let error =
        install_group(&selected, &client, &store, &root, |key| Ok(&cache[key][..])).unwrap_err();
    writable(&store);
    assert!(matches!(error, Error::NixInstall(InstallError::Cache(_))));
    assert_eq!(root.join("1").read_dir().unwrap().count(), 0);
}
