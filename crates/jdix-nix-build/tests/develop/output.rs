//! What a capture and the command get from setup.
use super::*;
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
    let temp = TempDir::from(tempfile::tempdir().unwrap());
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
    for (n, result) in run(64 << 20).into_iter().enumerate() {
        let error = result.expect_err(&n.to_string());
        assert!(!error.may_have_launched(), "{n}: {error}");
        assert!(error.may_have_started_setup(), "{n}: {error}");
        let error = error.to_string();
        assert!(error.contains("leaves more than 64 MiB"), "{n}: {error}");
    }
    for (n, result) in run(63 << 20).into_iter().enumerate() {
        assert!(result.is_ok(), "{n}: {result:?}");
    }
}

#[test]
fn a_capture_tells_a_failed_setup_from_what_failed_before_it() {
    for (setup, says) in [
        ("echo broken >&2; exit 81", "(exit status: 81): broken"),
        ("export BAD=$'\\xff'", "non-UTF-8"),
    ] {
        let temp = TempDir::from(tempfile::tempdir().unwrap());
        let Some((closure, objects, inputs)) = shell(temp.path(), setup) else {
            return;
        };
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        for result in [plan.capture_env(), plan.capture_env_reused(&inputs)] {
            let error = result.unwrap_err();
            assert!(error.to_string().contains(says), "{error}");
            assert!(error.may_have_started_setup(), "{error}");
            assert!(!error.may_have_launched(), "{error}");
        }
        // A directory that overlaps an input, and one that changed.
        let error = plan.capture_env_reused(&objects[0].path).unwrap_err();
        assert!(matches!(error, BuildError::Invalid(_)));
        assert!(!error.may_have_started_setup(), "{error}");
        let first = inputs.read_dir().unwrap().next().unwrap().unwrap().path();
        fs::set_permissions(first, fs::Permissions::from_mode(0o700)).unwrap();
        let error = plan.capture_env_reused(&inputs).unwrap_err();
        assert!(!error.may_have_started_setup(), "{error}");
    }
}
