use super::*;
use crate::{AppProgram, Installable, ResolvedInstallable};
use jdix_store::source::nar_from_directory;
use std::os::unix::fs::symlink;

impl Fixture {
    fn app(&self) -> ResolvedInstallable {
        let root = self.tmp.path().canonicalize().unwrap();
        let local = LocalFlake::snapshot(&root, |p| p == Path::new("flake.nix")).unwrap();
        let inputs = local
            .fetch::<io::Empty>(|_| panic!("no flake inputs"))
            .unwrap();
        local
            .resolve_installable(&inputs, "aarch64-darwin", Installable::App(None))
            .unwrap()
    }
}

#[test]
fn signed_app_selects_bin_and_keeps_the_program_alias() {
    let mut fixture = Fixture::new();
    let resolved = fixture.app();
    let app = AppProgram::new(&resolved).unwrap();
    assert_eq!(app.output(), "bin");
    assert_eq!(app.store_path(), resolved.closure.outputs()["bin"]);
    assert_eq!(app.relative_executable(), Some(Path::new("file")));

    let tmp = tempfile::tempdir().unwrap();
    symlink(format!("{RUNTIME}/file"), tmp.path().join("file")).unwrap();
    let nar = nar_from_directory(tmp.path(), |_| true).unwrap();
    fixture.add_nar(&resolved.closure.outputs()[app.output()], RUNTIME, nar);
    fixture.add(RUNTIME, "", b"inert fixture", true);
    let (mut report, receipt) = fixture.record().unwrap().unwrap();
    let verify = || {
        receipt.verify_relocated(
            &resolved.closure,
            app.output(),
            &fixture.client,
            &fixture.store,
            &fixture.prefix,
        )
    };
    if fixture.supports_reuse() {
        let reused = verify().unwrap();
        assert_eq!(reused, report);
        report = reused;
    } else {
        assert!(verify().is_err());
    }
    let path = app.path(&report, &fixture.prefix).unwrap();
    assert_eq!(path, report.objects[0].path.join("file"));
    assert_eq!(
        path.canonicalize().unwrap(),
        report.objects[1].path.join("file")
    );
    assert!(app.path(&report, &fixture.store).is_err());
    report.objects.swap(0, 1);
    assert!(app.path(&report, &fixture.prefix).is_err());
    report.objects.swap(0, 1);
    let runtime = report.objects.pop().unwrap();
    assert!(app.path(&report, &fixture.prefix).is_err());
    report.objects.push(runtime);
    // Relocation published the file read-only. Root ignores modes.
    if !rustix::process::geteuid().is_root() {
        assert!(fs::write(&path, b"changed bytes").is_err());
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&path, b"changed bytes").unwrap();
    assert!(verify().is_err());
    assert_eq!(fs::read(&path).unwrap(), b"changed bytes");
    assert!(app.path(&report, &fixture.prefix).is_err());
}

#[test]
fn rejects_invalid_or_ambiguous_program_metadata() {
    let fixture = Fixture::new();
    let mut resolved = fixture.app();
    let root = resolved.closure.outputs()["bin"].clone();
    resolved.program = None;
    assert!(AppProgram::new(&resolved).is_err());
    for bad in [
        "-other/file",
        "/../file",
        "/./file",
        "//file",
        "/file/",
        "/file\0",
    ] {
        resolved.program = Some(format!("{root}{bad}"));
        assert!(AppProgram::new(&resolved).is_err(), "{bad:?}");
    }
    resolved.program = Some(format!("{RUNTIME}/file"));
    assert!(AppProgram::new(&resolved).is_err());
    resolved.program = Some(format!("{root}/file"));
    let drv = resolved.closure.drv_path.clone();
    let root_drv = resolved.closure.derivations.get_mut(&drv).unwrap();
    root_drv.outputs.insert("out".into(), root);
    assert!(AppProgram::new(&resolved).is_err());
    let root_drv = resolved.closure.derivations.get_mut(&drv).unwrap();
    root_drv.outputs.remove("out");
    root_drv.json["outputs"]["bin"]["path"] = "mismatch".into();
    assert!(AppProgram::new(&resolved).is_err());
    resolved.closure.derivations.remove(&drv);
    assert!(AppProgram::new(&resolved).is_err());
}

#[test]
fn rejects_non_executable_files() {
    let mut fixture = Fixture::new();
    let resolved = fixture.app();
    fixture.add_root(b"inert fixture", false);
    fixture.add(RUNTIME, "", b"also inert", true);
    let report = fixture.install().unwrap().unwrap();
    report.verify_at(&fixture.prefix).unwrap();
    let app = AppProgram::new(&resolved).unwrap();
    assert!(matches!(
        app.path(&report, &fixture.prefix),
        Err(Invalid(_))
    ));
}

#[test]
fn checks_selected_output_even_if_the_same_relative_path_is_executable() {
    let mut fixture = Fixture::new();
    let mut resolved = fixture.app();
    fixture.add_root(b"inert fixture", true);
    fixture.add(RUNTIME, "", b"also inert", true);
    let report = fixture.install().unwrap().unwrap();
    let app = AppProgram::new(&resolved).unwrap();
    assert_eq!(
        app.path(&report, &fixture.prefix).unwrap(),
        report.objects[0].path.join("file")
    );
    resolved.program = Some(resolved.closure.outputs()["bin"].clone());
    assert_eq!(
        AppProgram::new(&resolved).unwrap().relative_executable(),
        None
    );
    for program in [
        resolved.closure.outputs()["bin"].clone(),
        format!("{}/missing", resolved.closure.outputs()["bin"]),
        format!("{}/file", resolved.closure.outputs()["out"]),
    ] {
        resolved.program = Some(program);
        let app = AppProgram::new(&resolved).unwrap();
        assert!(app.path(&report, &fixture.prefix).is_err());
    }
}

#[test]
fn rejects_escape_and_reentry_even_when_the_final_target_is_in_the_closure() {
    let mut fixture = Fixture::new();
    fixture.add_root(b"inert fixture", true);
    fixture.add(RUNTIME, "", b"also inert", true);
    let report = fixture.install().unwrap().unwrap();
    let roots = report
        .objects
        .iter()
        .map(|o| o.path.clone())
        .collect::<Vec<_>>();
    let path = report.objects[0].path.join("file");
    assert_eq!(crate::paths::resolve(&path, &roots).unwrap(), path);
    let root = &report.objects[0].path;
    fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(&path).unwrap();
    let outside = fixture.tmp.path().join("outside");
    symlink(report.objects[1].path.join("file"), &outside).unwrap();
    symlink(outside, &path).unwrap();
    assert_eq!(
        path.canonicalize().unwrap(),
        report.objects[1].path.join("file")
    );
    // Exercise confinement separately from detection of the changed digest.
    assert!(crate::paths::resolve(&path, &roots).is_err());
    assert!(report.verify_at(&fixture.prefix).is_err());
    let resolved = fixture.app();
    assert!(
        AppProgram::new(&resolved)
            .unwrap()
            .path(&report, &fixture.prefix)
            .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandboxed_app_checks_generated_imports_before_staging_and_on_replay() {
    let mut fixture = Fixture::new();
    fixture.add_root(RUNTIME.as_bytes(), true);
    fixture.add(RUNTIME, "", b"signed runtime", false);
    let mut resolved = fixture.app();
    resolved
        .closure
        .imported_outputs
        .insert(RUNTIME.to_owned(), format!("sha256:{}", "0".repeat(52)));
    let clients = [&fixture.client];
    let narinfo = |_: usize, key: &str| {
        assert!(
            key.ends_with(".narinfo"),
            "fetched archive before checking imports"
        );
        fixture.fetch(key)
    };
    let blocked = AppProgram::new(&resolved).unwrap();
    for stage in [
        blocked.stage_recorded(&fixture.store, &clients, narinfo),
        blocked.stage_recorded_concurrent(&fixture.store, &clients, narinfo),
    ] {
        assert!(matches!(stage, Err(BuildError::Invalid(msg)) if msg.contains(RUNTIME)));
    }
    assert!(fixture.store.read_dir().unwrap().next().is_none());

    // A valid receipt for the same executable under a different evaluation
    // must still satisfy the current app's exclusions.
    let plain = fixture.app();
    let allowed = AppProgram::new(&plain).unwrap();
    let (_, receipt) = allowed
        .stage_recorded(&fixture.store, &clients, |_, key| fixture.fetch(key))
        .unwrap()
        .unwrap();
    allowed.replay(&receipt, &fixture.store, &clients).unwrap();
    // A concurrent staging of an empty store records the same receipt, and
    // a miss of the root alone is no failure.
    let other = tempfile::tempdir().unwrap();
    let store = other.path().join("store");
    let (_, concurrent) = allowed
        .stage_recorded_concurrent(&store, &clients, |_, key| fixture.fetch(key))
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&concurrent).unwrap(),
        serde_json::to_value(&receipt).unwrap()
    );
    allowed.replay(&concurrent, &store, &clients).unwrap();
    let missing = |_: usize, _: &str| Err::<io::Empty, _>(io::ErrorKind::NotFound.into());
    let miss = allowed.stage_recorded_concurrent(&store, &clients, missing);
    assert!(miss.unwrap().is_none());
    assert!(
        matches!(blocked.replay(&receipt, &fixture.store, &clients), Err(BuildError::Invalid(msg)) if msg.contains(RUNTIME))
    );

    // Matching the evaluated NAR digest permits both staging and offline replay.
    let runtime_narinfo = fixture
        .client
        .resolve(RUNTIME, |key| fixture.fetch(key))
        .unwrap();
    let mut matching = fixture.app();
    matching
        .closure
        .imported_outputs
        .insert(RUNTIME.to_owned(), runtime_narinfo[0].nar_hash.clone());
    let matching_app = AppProgram::new(&matching).unwrap();
    matching_app
        .stage_recorded(&fixture.store, &clients, |_, key| fixture.fetch(key))
        .unwrap()
        .unwrap();
    matching_app
        .replay(&receipt, &fixture.store, &clients)
        .unwrap();
}
