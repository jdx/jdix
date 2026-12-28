//! What a capture and the command get from setup.
use super::*;
use jdix_nix_build::ShellVariable;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

/// A shell with this `setup`, and an empty directory for its relocated inputs.
fn shell(temp: &Path, setup: &str) -> Option<(FlakeClosure, Vec<LocalObject>, PathBuf)> {
    let (closure, objects) = fixture(temp);
    if !stage_bash_with_cc(temp, &objects[1]) {
        return None;
    }
    fs::write(objects[0].path.join("setup"), setup).unwrap();
    // Relocation needs a private chain of directories.
    fs::set_permissions(temp, fs::Permissions::from_mode(0o700)).unwrap();
    let inputs = temp.canonicalize().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    Some((closure, objects, inputs))
}

#[test]
fn setup_that_leaves_too_much_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let setup = "printf -v BIG '%*s' \"$SIZE\" ''; export BIG";
    let Some((mut closure, objects, inputs)) = shell(temp.path(), setup) else {
        return;
    };
    let mut run = |size: usize| {
        let drv_path = closure.drv_path.clone();
        let root = closure.derivations.get_mut(&drv_path).unwrap();
        root.json["env"]["SIZE"] = json!(size.to_string());
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        [
            plan.environment_trusted().map(drop),
            plan.capture_env().map(drop),
            plan.capture_env_reused(&inputs).map(drop),
            // Linux starts no program with such a variable, so only that it was tried shows.
            plan.status_trusted(&["/bin/sh", "-c", ":"]).map(drop),
        ]
    };
    for (n, result) in run(65 << 20).into_iter().enumerate() {
        let error = result.expect_err(&n.to_string());
        assert!(!error.may_have_launched(), "{n}: {error}");
        let error = error.to_string();
        assert!(error.contains("leaves more than 64 MiB"), "{n}: {error}");
    }
    for (n, result) in run(33 << 20).into_iter().enumerate() {
        assert!(result.is_ok(), "{n}: {result:?}");
    }
}

/// Measured with the official Nix 2.36.0: `nix print-dev-env` and `nix develop` show setup
/// and the command the value of the derivation.
#[test]
fn a_shell_keeps_the_store_that_it_declares() {
    let temp = tempfile::tempdir().unwrap();
    let setup = "export PATH=\"$nativeBuildInputs/bin\" SEEN=\"$NIX_STORE\"";
    let Some((mut closure, objects, inputs)) = shell(temp.path(), setup) else {
        return;
    };
    let relocated = inputs.to_str().unwrap();
    for (own, seen, reused) in [
        (None, "/nix/store", relocated),
        (Some("/nix/store"), "/nix/store", relocated),
        (Some("/own/store"), "/own/store", "/own/store"),
    ] {
        let drv_path = closure.drv_path.clone();
        let root = closure.derivations.get_mut(&drv_path).unwrap();
        if let Some(own) = own {
            root.json["env"]["NIX_STORE"] = json!(own);
        }
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let environment = plan.environment_trusted().unwrap();
        let captured = plan.capture_env().unwrap();
        let kept = plan.capture_env_reused(&inputs).unwrap();
        for name in ["NIX_STORE", "SEEN"] {
            let value = ShellVariable::Exported(seen.into());
            assert_eq!(environment.variables[name], value, "{own:?}");
            assert_eq!(captured.variables[name], seen, "{own:?}");
            assert_eq!(kept.variables[name], reused, "{own:?}");
        }
    }
}
