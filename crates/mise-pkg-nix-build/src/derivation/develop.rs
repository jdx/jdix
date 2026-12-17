//! Explicit development commands over already realised, unrelocated inputs.

use super::store::{Context, LocalObject, Pool, StorePlan, check_sandbox_paths};
use super::{Derivation, STORE};
use crate::{BuildError, Input};
#[cfg(target_os = "linux")]
use crate::{SandboxError, check_sandbox};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::verified::FlakeClosure;
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::Output;

#[cfg(target_os = "macos")]
mod darwin;

// Source at Bash top level so declarations survive. Keep the original argv
// even if setup uses `set --`. Never interpolate user text into shell code.
const SETUP: &str = r#"
set -e
readonly mise_dev_home="$NIX_BUILD_TOP"
readonly -a mise_dev_argv=("$@")
set --
trap 'if (( $? == 0 )); then echo "stdenv setup exited before the command" >&2; exit 125; fi' EXIT
. "$stdenv/setup" >&2
mise_setup_status=$?
if (( mise_setup_status != 0 )); then exit "$mise_setup_status"; fi
export HOME="$mise_dev_home"
exec -- "${mise_dev_argv[@]}"
"#;

/// A development shell for a single-output stdenv derivation using Bash.
/// Structured shell roots are unsupported. A structured stdenv input may
/// still provide the shell used to run a conventional root.
///
/// Like `nix develop --command`, run the tool in the environment initialized
/// by the shell's stdenv instead of building the shell output. This is a pure,
/// disposable environment: no host checkout, network, credentials or shell
/// startup files. The user shell hook is returned as data and never evaluated.
pub struct DevShellPlan {
    plan: StorePlan,
    hook: Option<String>,
}

impl DevShellPlan {
    /// Plan without running anything. Supply the selected flake closure and
    /// authenticated, immutable store objects for its direct inputs and their
    /// transitive references, including the stdenv shell. Extra objects are
    /// not mounted. No shell output, package build or host Nix is needed.
    pub fn new(closure: &FlakeClosure, objects: &[LocalObject]) -> Result<Self, BuildError> {
        let shell = crate::closure::dev_shell(closure)?;
        let name = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a store derivation".into()))?;
        let root = &closure.derivations[&closure.drv_path];
        let drv: Derivation = serde_json::from_value(root.json.clone())?;
        // A structured shell can supply hooks and startup settings through
        // .attrs.sh, outside the environment checks below. Never source it.
        if drv.structured_attrs.is_some() {
            return Err(Unsupported(
                "structured development shell attributes".into(),
            ));
        }
        let out = drv.validate(name)?;
        if root.outputs.len() != 1 || root.outputs.get("out") != drv.env.get("out") {
            return Err(Invalid(format!("inconsistent shell output {out}")));
        }
        for key in drv.env.keys() {
            if matches!(key.as_str(), "BASH_ENV" | "ENV" | "SHELLOPTS" | "BASHOPTS")
                || key.starts_with("BASH_FUNC_")
            {
                return Err(Unsupported(format!("shell startup variable {key}")));
            }
        }
        let mut bindings = BTreeMap::new();
        for edge in drv.inputs.required()? {
            let path = match &edge {
                Input::Source(src) => {
                    let path = format!("{STORE}{src}");
                    if !closure.sources.contains(&path) {
                        return Err(Invalid(format!("undeclared shell source {path}")));
                    }
                    path
                }
                Input::Output { drv, output } => closure.derivations[&format!("{STORE}{drv}")]
                    .outputs
                    .get(output)
                    .ok_or_else(|| Invalid(format!("missing shell input {drv}:{output}")))?
                    .clone(),
            };
            bindings.insert(edge, path);
        }
        let pool = Pool::new(objects)?;
        let sandbox_paths = BTreeMap::from([("/bin/sh".into(), shell.clone())]);
        check_sandbox_paths(&sandbox_paths, &pool)?;
        let context = Context {
            // Only used to derive a build directory. Development commands
            // use a private tmpfs instead of reserving an output on the host.
            builds: Path::new("/build"),
            pool: &pool,
            sandbox_paths: &sandbox_paths,
        };
        let mut plan = StorePlan::prepare(&drv, b"dev-shell", &context, &bindings)?;
        if !bindings
            .values()
            .any(|path| Some(path) == plan.env.get("stdenv"))
        {
            return Err(Invalid("stdenv is not a direct input".into()));
        }
        plan.env.remove("shellHook");
        let hook = drv.env.get("shellHook").cloned();
        plan.builder = shell;
        plan.args = vec![
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            SETUP.into(),
            "mise-develop".into(),
        ];
        // On macOS the work directory is only known at execution. Rewrite
        // the resolved output placeholders there along with the inputs.
        #[cfg(target_os = "linux")]
        {
            let output = format!("{STORE}{out}");
            for value in plan.env.values_mut() {
                if value.contains(&output) {
                    *value = value.replace(&output, "/build/out");
                }
            }
        }
        plan.env.insert("IN_NIX_SHELL".into(), "pure".into());
        Ok(Self { plan, hook })
    }

    /// The derivation's original hook, for inspection only.
    pub fn shell_hook(&self) -> Option<&str> {
        self.hook.as_deref()
    }
}

#[cfg(target_os = "linux")]
impl DevShellPlan {
    /// Run one explicit argv with null stdin and captured stdout and stderr.
    /// The caller must trust setup, all inputs and the command, keep the
    /// objects immutable and impose resource limits. Every call gets a fresh /build.
    ///
    /// The status describes the whole sandbox invocation. A plain `exit 0`
    /// during setup is reported as 125. Setup must return normally: it can
    /// replace the EXIT trap or exec another program, so success alone cannot
    /// attest that the requested command ran.
    pub fn run_trusted(&self, argv: &[impl AsRef<OsStr>]) -> Result<Output, BuildError> {
        if argv.first().is_none_or(|arg| {
            let program = arg.as_ref().as_encoded_bytes();
            program.is_empty() || program.starts_with(b"-")
        }) {
            return Err(Invalid("expected a development command".into()));
        }
        check_sandbox()?;
        let etc = tempfile::tempdir()?;
        StorePlan::write_etc(etc.path())?;
        self.plan
            .dev_command(etc.path())
            .args(argv)
            .output()
            .map_err(|err| SandboxError::Launch(err).into())
    }
}
