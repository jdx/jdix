#[path = "tool.rs"]
mod tool;

use super::{SYSTEM, base64, fresh_root, nar_tokens, private_dir, signed_cache};
use jdix_lib::group::{Error, Local};
use jdix_lib::nix::nixpkgs::{
    ArchiveProfile, LargeSource, Output, SelectError, install_group, select, select_library,
    select_library_locked, select_library_locked_with_profile, select_library_with_profile,
    select_locked_with_profile, select_tool_locked_with_profile, select_tool_with_profile,
    select_with_profile,
};
use jdix_lib::nix::{Client, InstallError};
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
    let selected = select_library(&source, system, "demo").unwrap();
    let records: Vec<_> = selected.iter().map(|o| o.record().clone()).collect();
    select_library_locked(&source, system, "demo", &records)
        .unwrap()
        .try_into()
        .unwrap()
}

#[test]
fn library_replay_requires_exact_intrinsic_outputs_in_discovery_order() {
    let nar = directory(&[("default.nix", SOURCE)]);
    let pin = format!("sha256-{}", base64(&Sha256::digest(&nar)));
    let source = LargeSource::verify(&nar, &pin).unwrap();
    let [dev, out] = ["dev", "out"].map(|name| {
        select(&source, SYSTEM, "demo", name)
            .unwrap()
            .record()
            .clone()
    });
    let replay = |lock: &[_]| select_library_locked(&source, SYSTEM, "demo", lock);
    let lock = [dev.clone(), out.clone()];
    replay(&lock).unwrap();
    for bad in [
        &lock[..0],
        &lock[..1],
        &lock[1..],
        &[out.clone(), dev.clone()],
        &[dev.clone(), out.clone(), out.clone()],
    ] {
        assert!(matches!(replay(bad), Err(SelectError::LockMismatch)));
    }
    for i in 0..2 {
        let mut bad = lock.clone();
        bad[i].store_path.push('x');
        assert!(matches!(replay(&bad), Err(SelectError::LockMismatch)));
    }
    let other = directory(&[("default.nix", &format!("{SOURCE}\n"))]);
    let pin = format!("sha256-{}", base64(&Sha256::digest(&other)));
    let changed = LargeSource::verify(&other, &pin).unwrap();
    assert!(matches!(
        select_library_locked(&changed, SYSTEM, "demo", &lock),
        Err(SelectError::LockMismatch)
    ));
}

#[test]
fn only_an_absent_development_output_permits_out_alone() {
    let module = r#"{ system, ... }:
      let mk = outputs: derivation {
        inherit system outputs; name = "lib"; builder = "/never-run";
      } // { version = "edge"; };
      single = mk [ "out" ];
      split = mk [ "out" "dev" ];
      in {
        demo = single // { dev = throw "passthrough"; meta.mainProgram = throw "unused"; };
        forged = split // { dev = single.out; };
        invalid = split // { version = null; };
        missing = mk [ "dev" ];
        rejected = split // { out = single.out; version = throw "unused version"; };
        rejectedTool = single // { out = split.out; meta.mainProgram = throw "unused name"; };
        broken = split // { dev = throw "bad dev"; };
        badVersion = single // { version = throw "bad version"; };
      }"#;
    let nar = directory(&[("default.nix", module)]);
    let pin = format!("sha256-{}", base64(&Sha256::digest(&nar)));
    let source = LargeSource::verify(&nar, &pin).unwrap();
    let out = select(&source, SYSTEM, "demo", "out").unwrap();
    let lock = std::slice::from_ref(out.record());
    let selected = select_library_locked(&source, SYSTEM, "demo", lock).unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].record(), out.record());
    assert!(matches!(
        select(&source, SYSTEM, "rejected", "out"),
        Err(SelectError::InvalidOutput)
    ));
    assert!(matches!(
        jdix_lib::nix::nixpkgs::select_tool(&source, SYSTEM, "rejectedTool"),
        Err(SelectError::InvalidOutput)
    ));
    for attr in ["forged", "invalid", "missing", "rejected"] {
        assert!(
            matches!(
                select_library(&source, SYSTEM, attr),
                Err(SelectError::InvalidOutput)
            ),
            "{attr}"
        );
        assert!(
            matches!(
                select_library_locked(&source, SYSTEM, attr, lock),
                Err(SelectError::InvalidOutput)
            ),
            "{attr}"
        );
    }
    for attr in ["broken", "badVersion"] {
        assert!(
            matches!(
                select_library(&source, SYSTEM, attr),
                Err(SelectError::Evaluation(_))
            ),
            "{attr}"
        );
        assert!(
            matches!(
                select_library_locked(&source, SYSTEM, attr, lock),
                Err(SelectError::Evaluation(_))
            ),
            "{attr}"
        );
    }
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
        (
            "lib/pkgconfig/demo.pc",
            &format!("libdir={out}/lib\nLibs: -L${{libdir}} -ldemo\n"),
        ),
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
    let relocated = reports[0].objects[1].path.join("lib");
    assert_eq!(
        fs::read_to_string(pc.join("demo.pc")).unwrap(),
        format!(
            "libdir={}\nLibs: -L${{libdir}} -ldemo\n",
            relocated.display()
        )
    );
    // The group's pkg-config directory adds runtime paths and leaves the
    // relocated outputs as installed.
    let overlay = root.join(jdix_lib::group::NIX_PKG_CONFIG_DIR);
    assert_eq!(
        fs::read_to_string(overlay.join("demo.pc")).unwrap(),
        format!(
            "libdir={}\nLibs: -L${{libdir}} -ldemo -Wl,-rpath,${{libdir}}\n",
            relocated.display()
        )
    );
    assert_eq!(fs::read_to_string(overlay.join("lib.pc")).unwrap(), "");
    let package = installed.environment;
    assert_eq!(package.include_dirs, [headers.join("include")]);
    assert_eq!(
        package.library_dirs,
        [headers.join("lib"), libs.join("lib")]
    );
    let env = jdix_env::activation(&[package], &BTreeMap::new()).unwrap();
    assert_eq!(
        env,
        BTreeMap::from([
            ("PKG_CONFIG_PATH".into(), overlay.clone().into()),
            ("PKG_CONFIG_LIBDIR".into(), overlay.into()),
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
        .get_mut(&jdix_lib::narinfo_path(out).unwrap())
        .unwrap();
    let i = info.len() - 8;
    info[i] = if info[i] == b'A' { b'B' } else { b'A' };
    let error =
        install_group(&selected, &client, &store, &root, |key| Ok(&cache[key][..])).unwrap_err();
    writable(&store);
    assert!(matches!(error, Error::NixInstall(InstallError::Cache(_))));
    assert_eq!(root.join("1").read_dir().unwrap().count(), 0);
}

#[test]
fn select_helpers_support_explicit_archive_profile() {
    let nar = directory(&[("default.nix", SOURCE)]);
    let pin = format!("sha256-{}", base64(&Sha256::digest(&nar)));
    let source = LargeSource::verify(&nar, &pin).unwrap();

    let out = select_with_profile(&source, SYSTEM, "demo", "out", ArchiveProfile::Nixpkgs).unwrap();
    assert_eq!(
        out.record(),
        select(&source, SYSTEM, "demo", "out").unwrap().record()
    );

    let lib =
        select_library_with_profile(&source, SYSTEM, "demo", ArchiveProfile::Nixpkgs).unwrap();
    assert_eq!(lib.len(), 2);
    assert_eq!(lib[0].record().output, "dev");
    assert_eq!(lib[1].record().output, "out");

    let tool = select_tool_with_profile(&source, SYSTEM, "demo", ArchiveProfile::Nixpkgs).unwrap();
    assert_eq!(tool.record().main_program, "demo");
    assert_eq!(tool.output().record(), out.record());

    // Locked replay helpers match under the same profile and fail closed on mismatch.
    let replayed_out = select_locked_with_profile(
        &source,
        SYSTEM,
        "demo",
        "out",
        out.record(),
        ArchiveProfile::Nixpkgs,
    )
    .unwrap();
    assert_eq!(replayed_out.record(), out.record());

    let lib_records: Vec<_> = lib.iter().map(|o| o.record().clone()).collect();
    let replayed_lib = select_library_locked_with_profile(
        &source,
        SYSTEM,
        "demo",
        &lib_records,
        ArchiveProfile::Nixpkgs,
    )
    .unwrap();
    assert_eq!(replayed_lib.len(), 2);

    let tool_record = tool.record();
    let replayed_tool = select_tool_locked_with_profile(
        &source,
        SYSTEM,
        "demo",
        &tool_record,
        ArchiveProfile::Nixpkgs,
    )
    .unwrap();
    assert_eq!(replayed_tool.record(), tool_record);

    let mut bad_record = out.record().clone();
    bad_record.store_path.push('x');
    assert!(matches!(
        select_locked_with_profile(
            &source,
            SYSTEM,
            "demo",
            "out",
            &bad_record,
            ArchiveProfile::Nixpkgs,
        ),
        Err(SelectError::LockMismatch)
    ));
    assert!(matches!(
        select_library_locked_with_profile(
            &source,
            SYSTEM,
            "demo",
            &lib_records[..1],
            ArchiveProfile::Nixpkgs,
        ),
        Err(SelectError::LockMismatch)
    ));
    let mut bad_tool = tool_record.clone();
    bad_tool.main_program.push('x');
    assert!(matches!(
        select_tool_locked_with_profile(
            &source,
            SYSTEM,
            "demo",
            &bad_tool,
            ArchiveProfile::Nixpkgs,
        ),
        Err(SelectError::LockMismatch)
    ));
}
