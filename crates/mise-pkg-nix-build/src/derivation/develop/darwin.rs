//! Seatbelt has no bind mounts. Relocate only the validated input closure
//! before launching its shell, keeping the writable directory separate.

use super::DevShellPlan;
use crate::derivation::store::{
    private_dir, references, relocate_objects, remove_tree, store_name,
};
use crate::derivation::{STORE, physical, rewrite};
use crate::{BuildError, BuildError::Invalid, SandboxError, check_sandbox, paths, sandbox};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};

impl DevShellPlan {
    /// Relocate the verified inputs into a fresh short directory under
    /// `scratch` and run an explicit command under macOS Seatbelt. Pass a
    /// program name on the setup PATH and literal arguments. Stdin is null
    /// and stdout and stderr are captured. No checkout is exposed.
    ///
    /// Supply an exclusive canonical private scratch directory outside the
    /// immutable inputs. The generated prefix must fit the shortest store
    /// path (see [mise_pkg_relocate::relocate]). Trust setup, inputs and the
    /// command, impose resource limits, and ensure they wait for children.
    /// The status describes the whole sandbox, including setup. No host
    /// shell, original store mount or unsandboxed fallback is provided.
    pub fn run_relocated_trusted(
        &self,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
    ) -> Result<Output, BuildError> {
        if argv.first().is_none_or(|arg| {
            let program = arg.as_ref().as_encoded_bytes();
            program.is_empty() || program.starts_with(b"-") || program.contains(&b'/')
        }) {
            return Err(Invalid("expected a development command name".into()));
        }
        private_dir(scratch)?;
        let plan = &self.plan;
        if plan
            .closure
            .values()
            .any(|object| scratch.starts_with(&object.path))
        {
            return Err(Invalid("scratch overlaps a shell input".into()));
        }
        check_sandbox()?;
        let temp = tempfile::Builder::new()
            .prefix("d")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(scratch)?;
        let prefix = temp.path().join("s");
        let build = temp.path().join("b");
        let work = build.join("work");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::create_dir(&build)?;
        fs::create_dir(&work)?;

        let objects: Vec<_> = plan.closure.values().cloned().collect();
        let report = relocate_objects(&objects, &prefix, &prefix)?;
        let mut names = BTreeMap::new();
        let mut inputs = Vec::new();
        for object in &report.objects {
            names.insert(
                store_name(&object.source.store_path)?,
                physical(&object.path)?,
            );
            inputs.push(object.path.clone());
        }
        let shell = rewrite(&plan.builder, &names)?;
        if !paths::resolve(Path::new(&shell), &inputs)?.is_file() {
            return Err(Invalid("expected a relocated stdenv shell".into()));
        }
        let out = work.join("out");
        names.insert(&plan.output, physical(&out)?);
        let mut command = Command::new(shell);
        command.env_clear().args(&plan.args).arg(&work).args(argv);
        for (key, value) in &plan.env {
            command.env(key, environment_value(value, &names)?);
        }
        command.env("NIX_STORE", &prefix);
        for name in ["PWD", "NIX_BUILD_TOP", "TMP", "TEMP", "TMPDIR", "TEMPDIR"] {
            command.env(name, &work);
        }
        let output = sandbox::isolate_command(&inputs, &build, &command)?
            .stdin(Stdio::null())
            .output();
        // Setup and the command can leave populated read-only directories.
        // Use the build cleaner even when collecting the output failed.
        remove_tree(&temp.keep())?;
        Ok(output.map_err(SandboxError::Launch)?)
    }
}

// The shell environment can also contain plain text mentioning the store
// directory. Replace only complete references, once, in the original value.
fn environment_value(value: &str, names: &BTreeMap<&str, &str>) -> Result<String, BuildError> {
    let mut result = String::with_capacity(value.len());
    let mut copied = 0;
    for (start, name) in references(value)? {
        result.push_str(&value[copied..start]);
        result.push_str(
            names
                .get(name)
                .ok_or_else(|| Invalid(format!("unbound {STORE}{name}")))?,
        );
        copied = start + STORE.len() + name.len();
    }
    result.push_str(&value[copied..]);
    Ok(result)
}

#[test]
fn rewrites_only_complete_selected_references() {
    let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
    let names = BTreeMap::from([(name, "/private/tool")]);
    let value = format!("/nix/store/:/nix/store/x:/nix/store{STORE}{name}/bin:{STORE}{name}");
    assert_eq!(
        environment_value(&value, &names).unwrap(),
        "/nix/store/:/nix/store/x:/nix/store/private/tool/bin:/private/tool"
    );
    assert!(environment_value(&format!("{STORE}{name}-other"), &names).is_err());
}
