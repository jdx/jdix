//! Explicit development commands over already realised, unrelocated inputs.

use super::store::{Context, LocalObject, Placeholders, Pool, StorePlan, check_sandbox_paths};
use super::{Derivation, STORE, references};
#[cfg(target_os = "linux")]
use crate::sandbox::{ShellData, Workspace, files};
use crate::{BuildError, Input};
#[cfg(target_os = "linux")]
use crate::{SandboxError, check_sandbox};
use BuildError::{Invalid, Unsupported};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::source::{Entry, LargeSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "linux")]
use std::{
    ffi::OsStr,
    process::{Command, ExitStatus, Output},
};

mod capture;
mod host;
pub use host::{DevShellLaunch, DevShellProgram, HookExports};
#[cfg(target_os = "macos")]
mod darwin;
mod reuse;
mod share;
#[doc(hidden)]
pub use capture::SANDBOX_ONLY as DEV_SHELL_SANDBOX_ONLY;
pub(crate) use capture::is_after_setup_started;
pub use capture::{DataVariables, DevShellEnv};
mod environment;
#[cfg(target_os = "linux")]
mod libraries;
mod output;
#[cfg(target_os = "linux")]
mod state;
pub use environment::{DevEnvironment, DevShellOutput, ShellVariable};
#[cfg(target_os = "linux")]
pub use libraries::DevShellLibraries;

#[cfg(target_os = "linux")]
const READ_LIBRARIES: &str = r#"
readonly mise_pkg_config="$1" mise_cmake="$2" || exit 125
shift 2
"#;

#[cfg(target_os = "linux")]
const EXPORT_LIBRARIES: &str = r#"
if [[ -n $mise_pkg_config ]]; then
    export PKG_CONFIG_PATH="$mise_pkg_config${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" || exit 125
fi
if [[ -n $mise_cmake ]]; then
    export CMAKE_PREFIX_PATH="$mise_cmake${CMAKE_PREFIX_PATH:+:$CMAKE_PREFIX_PATH}" || exit 125
fi
"#;

// Source at Bash top level so declarations survive. Keep the original argv
// even if setup uses `set --`. Never interpolate user text into shell code.
const ENTER: &str = r#"
set -e
readonly mise_dev_home="$NIX_BUILD_TOP"
readonly mise_dev_dir="$1"
readonly mise_dev_root="$2"
shift 2
readonly -a mise_dev_argv=("$@")
set --
# Check access under the actual sandbox identity before setup runs.
if [[ $mise_dev_dir != "$mise_dev_home" ]] &&
   [[ ! -r $mise_dev_root || ! -x $mise_dev_root || ! -r $mise_dev_dir || ! -x $mise_dev_dir ]]; then
    echo "development checkout or working directory is inaccessible in the sandbox" >&2
    exit 125
fi
"#;

const RUN_SETUP: &str = r#"
trap 'if (( $? == 0 )); then echo "stdenv setup exited before the command" >&2; exit 125; fi' EXIT
if [[ -n ${NIX_ATTRS_SH_FILE-} ]]; then
    . "$NIX_ATTRS_SH_FILE" </dev/null >&2
fi
. "$stdenv/setup" </dev/null >&2
mise_setup_status=$?
if (( mise_setup_status != 0 )); then exit "$mise_setup_status"; fi
"#;

const LEAVE: &str = r#"
export HOME="$mise_dev_home"
builtin cd -P -- "$mise_dev_dir" || exit 125
[[ . -ef "$mise_dev_dir" ]] || exit 125
if [[ $mise_dev_dir != "$mise_dev_home" && $PWD != "$mise_dev_root" && $PWD != "$mise_dev_root"/* ]]; then
    exit 125
fi
"#;

/// stdenv's setup turns this on for builds, and `nix develop` leaves it out.
/// With it, the compiler wrappers ignore every path outside of the store and
/// the build directory, such as the project's own, and need
/// `NIX_BUILD_TOP`, which a shell on the host does not have. Another value
/// than setup's is somebody's own, so it stays.
const NO_PURITY: &str = r#"
if [[ ${NIX_ENFORCE_PURITY-} == 1 ]]; then
    builtin unset -v NIX_ENFORCE_PURITY 2>/dev/null || :
fi
"#;

#[cfg(target_os = "linux")]
const HOOK: &str = r#"
IFS= builtin read -r -d '' shellHook < /mise-shell-hook || exit 125
# Match nix develop: a hook may exit the session, including with 0.
# An ordinary false command does not abort unless the hook opts in.
trap - EXIT
set +eu
set +o pipefail
# nix develop starts another Bash after capturing stdenv. Do not
# pass setup's arguments or its glob and substitution modes to hooks.
set --
shopt -u nullglob
if shopt -q inherit_errexit 2>/dev/null; then shopt -u inherit_errexit; fi
export shellHook || exit 125
builtin eval -- "$shellHook"
"#;

/// For a capture: like `nix print-dev-env`, setup sees the hook as an
/// exported `shellHook`, and the capture records what setup left. Nothing
/// runs it.
#[cfg(target_os = "linux")]
const SETUP_HOOK: &str = r#"
IFS= builtin read -r -d '' shellHook < /mise-shell-hook || exit 125
export shellHook || exit 125
"#;

/// How a launch uses the prepared shell hook.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum Hook<'a> {
    /// Run it after setup, before the command.
    Run(&'a str),
    /// Export it to setup as data, for a capture.
    Setup(&'a str),
}

const EXEC: &str = r#"
exec -- "${mise_dev_argv[@]}"
"#;

/// A development shell for a stdenv derivation using Bash.
/// On Linux structured shell roots (`__structuredAttrs = true`) stage
/// `.attrs.json` and `.attrs.sh` in `/build`; macOS relocated runs refuse
/// structured roots. A structured stdenv input may provide the shell on both.
///
/// Like `nix develop --command`, run the tool in the environment initialized
/// by the shell's stdenv instead of building the shell output. This is a pure,
/// disposable environment with no host network or inherited environment.
/// Project files require explicit opt-in per invocation. Only Linux also
/// supports opting into a live checkout or running the shell hook.
pub struct DevShellPlan {
    plan: StorePlan,
    /// The store paths of the inputs that a binary cache signed.
    signed: BTreeSet<String>,
    hook: Option<String>,
    /// The hook with resolved placeholders. On Linux the output is
    /// `/build/out` here, as in the rest of the environment.
    command_hook: Option<String>,
    /// Whether the derivation has a `NIX_ENFORCE_PURITY` of its own.
    own_purity: bool,
    /// Safe build-directory slot name for each declared output.
    #[cfg(target_os = "linux")]
    output_slots: BTreeMap<String, String>,
}

/// A shell configuration that passed [DevShellPlan::preflight].
struct Checked {
    shell: String,
    drv: Derivation,
    /// The shell's output paths, which Linux rewrites to /build/<output> here.
    /// macOS rewrites them at execution, once the work directory is known.
    #[cfg(target_os = "linux")]
    outputs: BTreeMap<String, String>,
    bindings: BTreeMap<Input, String>,
}

/// The sandbox's build directory is private and every value naming it is dropped, so
/// inputs there would lose their variables.
#[cfg(target_os = "linux")]
fn not_in_build(dir: &Path) -> Result<(), BuildError> {
    if dir.starts_with("/build") {
        return Err(Invalid(format!(
            "relocated inputs cannot be under /build: {}",
            dir.display()
        )));
    }
    Ok(())
}

impl DevShellPlan {
    /// Maximum number of non-root files, directories and links combined
    /// in a development snapshot. Hosts can check this before staging inputs.
    pub const MAX_SNAPSHOT_ENTRIES: usize = 16_384;

    /// Fixed byte overhead appended to `scratch` for a relocated development
    /// shell prefix (`<scratch>/dXXXXXX/s`).
    pub const SCRATCH_PREFIX_OVERHEAD: usize = 10;

    /// Maximum byte length of a `scratch` directory guaranteed to fit every
    /// valid store reference (including dangling references) after adding
    /// [Self::SCRATCH_PREFIX_OVERHEAD].
    pub const fn max_scratch_len() -> usize {
        jdix_relocate::MAX_PREFIX_LEN - Self::SCRATCH_PREFIX_OVERHEAD
    }

    /// Plan without running anything. Supply the selected flake closure and
    /// authenticated, immutable store objects for its direct inputs and their
    /// transitive references, including the stdenv shell. On Linux ordinary
    /// passAsFile values are staged in the command's private /build. The
    /// shell hook and shell control variables cannot use file transport.
    /// Extra objects are not mounted. No shell output, package build or host Nix is needed.
    pub fn new(closure: &FlakeClosure, objects: &[LocalObject]) -> Result<Self, BuildError> {
        let Checked {
            shell,
            drv,
            #[cfg(target_os = "linux")]
            outputs,
            bindings,
        } = Self::checked(closure)?;
        let mut pool = Pool::new(objects)?;
        pool.add_input_addressed(crate::closure::input_addressed_outputs(closure));
        let sandbox_paths = BTreeMap::from([("/bin/sh".into(), shell.clone())]);
        check_sandbox_paths(&sandbox_paths, &pool)?;
        let context = Context {
            // Only used to derive a build directory. Development commands
            // use a private tmpfs instead of reserving an output on the host.
            builds: Path::new("/build"),
            pool: &pool,
            sandbox_paths: &sandbox_paths,
            sandboxed: true,
            cores: None,
        };
        let mut plan = StorePlan::prepare_unbuilt(&drv, b"dev-shell", &context, &bindings)?;
        let (hook, command_hook) = match &drv.structured_attrs {
            Some(attrs) => {
                let stdenv = attrs.get("stdenv").and_then(|v| v.as_str());
                if !bindings.values().any(|path| Some(path.as_str()) == stdenv) {
                    return Err(Invalid("stdenv is not a direct input".into()));
                }
                let top_hook = match attrs.get("shellHook") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(_) => return Err(Unsupported("non-string shellHook".into())),
                };
                let env_hook = match attrs.get("env").and_then(|v| v.get("shellHook")) {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(_) => return Err(Unsupported("non-string shellHook".into())),
                };
                if top_hook.is_some() && env_hook.is_some() {
                    return Err(Unsupported(
                        "conflicting shellHook in structuredAttrs and env".into(),
                    ));
                }
                let hook = env_hook.or(top_hook);
                // The shell has its own values for these. A script that reads the
                // attributes would replace them.
                let own = ["shellHook", "HOME", "TMPDIR", "TMP", "TEMP", "TEMPDIR"];
                let env = attrs.get("env").and_then(|v| v.as_object());
                if (own.iter()).any(|name| {
                    attrs.contains_key(*name) || env.is_some_and(|m| m.contains_key(*name))
                }) {
                    let mut filtered = attrs.clone();
                    for name in own {
                        filtered.remove(name);
                        if let Some(env) = filtered.get_mut("env").and_then(|v| v.as_object_mut()) {
                            env.remove(name);
                        }
                    }
                    plan.replace_attributes(filtered);
                }
                plan.render_graphs()?;
                let placeholders = Placeholders::new(&plan.outputs);
                let command_hook = hook.as_ref().map(|text| placeholders.resolve(text));
                (hook, command_hook)
            }
            None => {
                // Never let passAsFile turn the withheld hook into a readable
                // shellHookPath, or replace a required setup binding by a file.
                for key in ["shellHook", "stdenv", "IN_NIX_SHELL", "HOME"]
                    .into_iter()
                    .chain(drv.outputs.keys().map(String::as_str))
                {
                    if drv.env.contains_key(key) && !plan.env.contains_key(key) {
                        return Err(Unsupported(format!("passAsFile for {key}")));
                    }
                }
                if !bindings
                    .values()
                    .any(|path| Some(path) == plan.env.get("stdenv"))
                {
                    return Err(Invalid("stdenv is not a direct input".into()));
                }
                (
                    drv.env.get("shellHook").cloned(),
                    plan.env.remove("shellHook"),
                )
            }
        };
        plan.builder = shell;
        plan.args = vec!["--noprofile".into(), "--norc".into(), "-c".into()];
        // On macOS the work directory is only known at execution. Rewrite
        // the resolved output placeholders there along with the inputs.
        #[cfg(target_os = "linux")]
        let mut command_hook = command_hook;
        #[cfg(target_os = "linux")]
        let output_slots = output_slots(outputs.keys().cloned());
        #[cfg(target_os = "linux")]
        {
            for (name, out) in &outputs {
                let output = format!("{STORE}{out}");
                let target = format!("/build/{}", output_slots[name]);
                for value in plan
                    .env
                    .values_mut()
                    .chain(plan.build_files.iter_mut().map(|(_, text)| text))
                    .chain(command_hook.iter_mut())
                {
                    if value.contains(&output) {
                        *value = value.replace(&output, &target);
                    }
                }
            }
        }
        plan.env.insert("HOME".into(), "/homeless-shelter".into());
        plan.env.insert("IN_NIX_SHELL".into(), "pure".into());
        let own_purity = match &drv.structured_attrs {
            Some(attrs) => {
                let env = attrs.get("env").and_then(|v| v.as_object());
                attrs.contains_key("NIX_ENFORCE_PURITY")
                    || env.is_some_and(|env| env.contains_key("NIX_ENFORCE_PURITY"))
            }
            None => drv.env.contains_key("NIX_ENFORCE_PURITY"),
        };
        Ok(Self {
            command_hook,
            own_purity,
            plan,
            signed: BTreeSet::new(),
            hook,
            #[cfg(target_os = "linux")]
            output_slots,
        })
    }

    /// Verify that `inputs` already holds this plan's relocated input closure,
    /// without mutating `inputs`.
    pub(crate) fn verify_reused_inputs(&self, inputs: &Path) -> Result<(), BuildError> {
        reuse::verify_reused_inputs(&self.plan, inputs)?;
        Ok(())
    }

    /// Check everything about the shell that needs no store objects, so a
    /// planner can reject it before any of its inputs are fetched or built.
    pub(crate) fn preflight(closure: &FlakeClosure) -> Result<(), BuildError> {
        let Checked { drv, .. } = Self::checked(closure)?;
        // Before anything is built, the builder must also be a store object
        // the graph declares, and no value may hold NUL. Staging, here and
        // in cache-only callers, checks the builder against the realized
        // runtime closure instead, which a planner only knows afterwards.
        let declared = |name: &str| {
            closure
                .derivations
                .values()
                .flat_map(|node| node.outputs.values())
                .chain(&closure.sources)
                .any(|path| path.strip_prefix(STORE) == Some(name))
        };
        super::store::check_references(&drv, declared, false)
    }

    /// [Self::preflight], returning the stdenv shell, the parsed shell
    /// derivation with its output, and the store path of each input.
    fn checked(closure: &FlakeClosure) -> Result<Checked, BuildError> {
        let shell = crate::closure::dev_shell(closure)?;
        // The shell is mounted as /bin/sh, so its path takes the sandbox
        // path rules: no empty, `.` or `..` component below the store name.
        super::store::check_sandbox_source(&shell)?;
        let name = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a store derivation".into()))?;
        let root = &closure.derivations[&closure.drv_path];
        let drv: Derivation = serde_json::from_value(root.json.clone())?;
        // Never built, so lists that only check its outputs do not apply.
        drv.validate_dev_root(name)?;
        #[cfg(target_os = "macos")]
        {
            for name in ["passAsFile", references::ATTRIBUTE] {
                if drv.env.get(name).is_some_and(|v| !v.is_empty()) {
                    return Err(Unsupported(name.into()));
                }
            }
            if drv.structured_attrs.is_some() {
                return Err(Unsupported(
                    "structured attributes need original store paths; use BuildGraph".into(),
                ));
            }
        }
        let outputs: BTreeMap<String, String> = drv
            .outputs
            .iter()
            .map(|(name, output)| (name.clone(), output.path.clone()))
            .collect();
        if root.outputs.len() != outputs.len()
            || outputs
                .keys()
                .any(|name| root.outputs.get(name) != drv.env.get(name))
        {
            return Err(Invalid("inconsistent shell outputs".into()));
        }
        match &drv.structured_attrs {
            Some(attrs) => {
                for key in attrs.keys() {
                    check_structured_shell_key(key)?;
                }
                // A graph would replace what the shell reads or withholds.
                for name in references::parse_structured(attrs)?.keys() {
                    check_structured_shell_key(name)?;
                    if matches!(
                        name.as_str(),
                        "shellHook"
                            | "HOME"
                            | "env"
                            | "stdenv"
                            | "outputs"
                            | "TMPDIR"
                            | "TMP"
                            | "TEMP"
                            | "TEMPDIR"
                    ) {
                        return Err(Unsupported(format!(
                            "{} named {name}",
                            references::ATTRIBUTE
                        )));
                    }
                }
                if let Some(env_value) = attrs.get("env") {
                    if let Some(env_map) = env_value.as_object() {
                        for (key, value) in env_map {
                            if key.is_empty() || key.contains(['=', '\0']) {
                                return Err(Invalid(format!("bad environment key {key:?}")));
                            }
                            check_structured_shell_key(key)?;
                            if key == "shellHook" && !value.is_null() && !value.is_string() {
                                return Err(Unsupported("non-string shellHook".into()));
                            }
                        }
                    } else if !env_value.is_null() {
                        return Err(Unsupported("non-attrset env in structured shell".into()));
                    }
                }
                if let Some(hook) = attrs.get("shellHook")
                    && !hook.is_null()
                    && !hook.is_string()
                {
                    return Err(Unsupported("non-string shellHook".into()));
                }
                if attrs.get("shellHook").is_some_and(|v| !v.is_null())
                    && attrs
                        .get("env")
                        .and_then(|v| v.get("shellHook"))
                        .is_some_and(|v| !v.is_null())
                {
                    return Err(Unsupported(
                        "conflicting shellHook in structuredAttrs and env".into(),
                    ));
                }
            }
            None => {
                for key in drv.env.keys() {
                    check_shell_key(key)?;
                }
                // Outputs are directories next to the graphs.
                let graphs = drv.env.get(references::ATTRIBUTE);
                let graphs = references::parse(graphs.map_or("", String::as_str))?;
                for slot in output_slots(outputs.keys().cloned()).values() {
                    if graphs.contains_key(slot) {
                        return Err(Unsupported(format!(
                            "{} named {slot}",
                            references::ATTRIBUTE
                        )));
                    }
                }
                // Never let passAsFile turn the withheld hook into a readable
                // shellHookPath, or replace a required setup binding by a file.
                let pass_as_file = drv.pass_as_file();
                for key in ["shellHook", "stdenv", "IN_NIX_SHELL", "HOME"]
                    .into_iter()
                    .chain(outputs.keys().map(String::as_str))
                {
                    if drv.env.contains_key(key) && pass_as_file.contains(&key) {
                        return Err(Unsupported(format!("passAsFile for {key}")));
                    }
                }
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
        let stdenv = match &drv.structured_attrs {
            Some(attrs) => attrs.get("stdenv").and_then(|v| v.as_str()),
            None => drv.env.get("stdenv").map(String::as_str),
        };
        if !bindings.values().any(|path| Some(path.as_str()) == stdenv) {
            return Err(Invalid("stdenv is not a direct input".into()));
        }
        Ok(Checked {
            #[cfg(target_os = "linux")]
            outputs,
            shell,
            drv,
            bindings,
        })
    }

    /// What runs between setup and the hook or the command.
    fn leave(&self) -> String {
        let no_purity = if self.own_purity { "" } else { NO_PURITY };
        format!("{LEAVE}{no_purity}")
    }

    /// The hook for a host where the inputs are at `names`.
    fn host_hook(&self, names: &BTreeMap<&str, &str>) -> Option<String> {
        let hook = self.hook.as_deref()?;
        Some(reuse::relocated_hook(hook, names))
    }

    /// The derivation's original hook, for inspection only.
    pub fn shell_hook(&self) -> Option<&str> {
        self.hook.as_deref()
    }

    /// The verified store objects the shell uses: its inputs, the stdenv
    /// shell and their complete reference closures, in store path order.
    /// These are the objects the sandbox mounts, and that
    /// [Self::relocate_inputs] relocates.
    pub fn inputs(&self) -> impl Iterator<Item = &LocalObject> {
        self.plan.closure.values()
    }

    /// Relocate [Self::inputs] into a private prefix with `jdix_relocate`,
    /// for a host shell that uses a captured [DevEnvironment]. `output` and
    /// `prefix` follow [jdix_relocate::relocate_trees]: empty, private
    /// (0700), user-owned, exclusively held, and a prefix reserved for this
    /// exact closure and short enough for its store paths. Publish `output`
    /// at `prefix` only after success, and discard it on error. Each
    /// reported object's `path` is its host path; pass the report to
    /// [DevEnvironment::relocate]. Keep the prefix unchanged while any shell
    /// uses it, and check it with [jdix_relocate::Report::verify_at]
    /// before reusing it. The shell's own output is not an input and is
    /// never relocated.
    pub fn relocate_inputs(
        &self,
        output: &Path,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        let trees = super::store::relocation_trees(self.inputs());
        Ok(jdix_relocate::relocate_trees(&trees, output, prefix)?)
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
        self.invoke(argv, None, None, Command::output)
    }

    /// Run stdenv setup once with no checkout, network or hook, and capture
    /// the environment it leaves as data instead of running a command. The
    /// variables name inputs at their original store paths, as this
    /// sandbox mounts them. See [DevShellEnv] for what is kept. The caller
    /// must trust setup and its inputs, as for [Self::run_trusted].
    pub fn capture_env(&self) -> Result<DevShellEnv, BuildError> {
        let output = self.launch(
            None,
            script(None, "", &self.leave(), capture::CAPTURE)?,
            &[] as &[&OsStr],
            |command| output::collect(command, output::Errors::Kept),
        )?;
        DevShellEnv::parse(
            output,
            self.hook.as_deref(),
            "/build",
            self.plan.outputs.keys().map(String::as_str),
        )
    }

    /// Run with inherited stdin, stdout and stderr, in a fresh private /build.
    /// The caller hands over its own streams, also a terminal: the command can
    /// use it as any program started there. This does not allocate a terminal
    /// or enable hooks.
    ///
    /// As with every other method here that returns only a status, setup runs
    /// before that in a sandbox of its own, without a checkout. It gets null
    /// stdin, and what it prints is copied to stderr. The command starts in the
    /// state that setup left in its shell: variables, functions, aliases,
    /// options, traps, umask and limits. What setup leaves there runs with
    /// the hook and the command. Both see the files, directories
    /// and links that setup left in /build: up to 256 entries and 64 MiB. If
    /// there is more, all of them are left out, with a warning. Processes that
    /// setup starts end with its sandbox.
    ///
    /// See [Self::run_trusted] for the trust and exit status contract. If setup
    /// fails, its status is returned and nothing else runs. If it ends
    /// successfully without returning to its shell, this fails.
    pub fn status_trusted(&self, argv: &[impl AsRef<OsStr>]) -> Result<ExitStatus, BuildError> {
        self.status(argv, None, None)
    }

    /// Like [Self::status_trusted], with an explicit read-only checkout.
    ///
    /// Supply an absolute checkout directory and a relative working directory
    /// within it (use `.` for the root). Neither may traverse symlinks or
    /// parent components. The entire checkout is visible at /workspace,
    /// including untracked files, Git metadata, sockets and nested mounts.
    /// Only supply a trusted tree safe to expose to setup and the command.
    /// Setup runs without it, but what it leaves runs with it.
    /// Keep it and its ancestors stable until the command exits. The sandbox
    /// may lack host supplementary groups. It returns 125 before the command if
    /// it cannot read and traverse the checkout root and working directory.
    ///
    /// Requires Linux openat2 and Bubblewrap --ro-bind-fd. Failure never
    /// retries with a path-based mount or outside the sandbox.
    pub fn status_trusted_in(
        &self,
        argv: &[impl AsRef<OsStr>],
        checkout: &Path,
        cwd: &Path,
    ) -> Result<ExitStatus, BuildError> {
        self.status(argv, Some(Checkout::open(checkout, cwd)?), None)
    }

    /// Run in a read-only checkout with one verified library group.
    /// Prepend its discovery paths after setup. This never runs shellHook.
    pub fn status_trusted_in_with_libraries(
        &self,
        argv: &[impl AsRef<OsStr>],
        checkout: &Path,
        cwd: &Path,
        libraries: &DevShellLibraries,
    ) -> Result<ExitStatus, BuildError> {
        let mut checkout = Checkout::open(checkout, cwd)?;
        checkout.libraries = Some(libraries);
        self.status(argv, Some(checkout), None)
    }

    /// Run setup with null stdin in a fresh private /build, copy what it
    /// prints to stderr, then record the variables and functions it defined, as
    /// `nix print-dev-env` does. Setup sees the prepared hook as the exported
    /// variable `shellHook`, and what setup leaves there is recorded. The
    /// hook itself never runs.
    /// See [DevEnvironment] for what is recorded. Values name store objects
    /// at their logical `/nix/store` paths, which exist only inside the
    /// sandbox. Use [Self::relocate_inputs] and [DevEnvironment::relocate]
    /// to rewrite them for the host. The shell's output is `/build/out`, as
    /// [DevEnvironment::outputs] reports.
    ///
    /// Trust setup and all inputs, and impose resource limits, as for
    /// [Self::run_trusted]. A failed setup returns [BuildError::Failed].
    /// Setup must return normally: if it exits or replaces the shell, this
    /// fails. Whatever setup prints, and traps it leaves until capture
    /// clears them, goes to stderr. Capturing needs stdenv's Bash to be
    /// 4.4 or later.
    pub fn environment_trusted(&self) -> Result<DevEnvironment, BuildError> {
        let output = self.launch(
            None,
            script(
                self.command_hook.as_deref().map(Hook::Setup),
                environment::KEEP_STDOUT,
                // Recorded as setup left it, like `nix print-dev-env`.
                LEAVE,
                environment::CAPTURE,
            )?,
            &[] as &[&str],
            |command| output::collect(command, output::Errors::Shown),
        )?;
        if !output.status.success() {
            return Err(BuildError::Failed(output.status));
        }
        let mut environment = environment::parse(&output.stdout)?;
        for (name, path) in &self.plan.outputs {
            environment.outputs.insert(
                name.clone(),
                DevShellOutput {
                    store_path: format!("{STORE}{path}"),
                    path: format!("/build/{}", self.output_slots[name]),
                },
            );
        }
        Ok(environment)
    }

    /// Like [Self::run_trusted], explicitly trusting the shell hook as Bash
    /// code for this invocation. The hook runs after setup in the shell
    /// that launches the command, with access to its streams and arguments.
    /// It can export variables, change directories, replace the command or
    /// exit early, even with status zero. A plain `false` does not abort
    /// unless the hook enables errexit. A missing hook is a no-op.
    /// The prepared hook is exported as `shellHook`. Its full environment
    /// entry including the NUL terminator must fit in 128 KiB. The combined
    /// environment and argv remain subject to the host's exec limits.
    pub fn run_trusted_with_hook(&self, argv: &[impl AsRef<OsStr>]) -> Result<Output, BuildError> {
        self.invoke(argv, None, self.command_hook.as_deref(), Command::output)
    }

    /// Like [Self::run_trusted_with_hook] with inherited standard streams.
    /// The trusted hook can read stdin before the requested command.
    pub fn status_trusted_with_hook(
        &self,
        argv: &[impl AsRef<OsStr>],
    ) -> Result<ExitStatus, BuildError> {
        self.status(argv, None, self.command_hook.as_deref())
    }

    /// Like [Self::status_trusted_in], explicitly trusting the hook with the
    /// entire checkout and inherited streams. The hook starts in the requested
    /// directory. See [Self::run_trusted_with_hook] for exit status semantics.
    pub fn status_trusted_in_with_hook(
        &self,
        argv: &[impl AsRef<OsStr>],
        checkout: &Path,
        cwd: &Path,
    ) -> Result<ExitStatus, BuildError> {
        self.status(
            argv,
            Some(Checkout::open(checkout, cwd)?),
            self.command_hook.as_deref(),
        )
    }

    /// Run a command in a disposable writable copy of selected project files.
    /// Like [Self::status_trusted_in], this does not run the shell hook.
    ///
    /// Pass a [LargeSource] such as [crate::LocalFlake::source] or a selected
    /// [jdix_store::source::SourceSnapshot::index] safe to share with
    /// setup and the command. No live checkout is mounted. Each invocation
    /// creates a fresh /workspace in tmpfs, including any selected Git metadata.
    /// Writes disappear on exit. Use a relative directory in the snapshot as
    /// `cwd`, or `.` for its root. Links are not followed when choosing it.
    ///
    /// Limited to [Self::MAX_SNAPSHOT_ENTRIES]. Up to 512 entries use
    /// Bubblewrap --args, one descriptor per regular
    /// file and at most 1 MiB of metadata. Larger snapshots require Linux
    /// openat2, a private tmpfs mounted at `/run/user/<uid>` and Bubblewrap
    /// --tmp-overlay. Links in large snapshots must resolve within the source.
    /// Copies serialize under `.mise-pkg-snapshots`. Staging requires room
    /// to leave half the mount’s blocks and inodes free. Commands run unlocked.
    /// A killed supervisor can leave a private input copy there. Check
    /// [BuildError::snapshot_cleanup] for a reported status on cleanup failure.
    /// Supply external memory and runtime limits as for [Self::run_trusted].
    pub fn status_trusted_in_snapshot(
        &self,
        argv: &[impl AsRef<OsStr>],
        snapshot: &LargeSource<'_>,
        cwd: &Path,
    ) -> Result<ExitStatus, BuildError> {
        self.status(argv, Some(Checkout::snapshot(snapshot, cwd)?), None)
    }

    /// Like [Self::status_trusted_in_snapshot], explicitly running the
    /// trusted hook first. It may edit the private copy, read the command's
    /// streams or exit before the command runs. See [Self::run_trusted_with_hook].
    pub fn status_trusted_in_snapshot_with_hook(
        &self,
        argv: &[impl AsRef<OsStr>],
        snapshot: &LargeSource<'_>,
        cwd: &Path,
    ) -> Result<ExitStatus, BuildError> {
        self.status(
            argv,
            Some(Checkout::snapshot(snapshot, cwd)?),
            self.command_hook.as_deref(),
        )
    }

    /// Run setup in a sandbox of its own, without the checkout and with pipes.
    /// Then run the hook and the command in another one, with the caller's
    /// streams and in the state that setup left in its shell. A failed setup
    /// ends this with its status.
    fn status(
        &self,
        argv: &[impl AsRef<OsStr>],
        checkout: Option<Checkout<'_>>,
        hook: Option<&str>,
    ) -> Result<ExitStatus, BuildError> {
        check_command(argv)?;
        let setup = Script {
            text: format!("{ENTER}{}{RUN_SETUP}{}", state::BEFORE, state::RECORD),
            data: None,
            files: None,
        };
        check_hook(hook)?;
        let info = crate::sandbox::files::info()?;
        let result = self.launch_with(None, setup, Some(&info), &[] as &[&OsStr], |command| {
            run_setup(command, &info)
        });
        // Nothing of it is left, so the command hasn't started.
        let SetupRun { output, left } = result.map_err(|error| match error {
            BuildError::Sandbox(SandboxError::Command(error)) => SandboxError::Launch(error).into(),
            error => error,
        })?;
        if !output.status.success() {
            return Ok(output.status);
        }
        let (state, entries) = state::parse(&output.stdout)?;
        let left = left.ok_or_else(state::incomplete)?;
        let (before, after) = match (&checkout, hook) {
            (Some(checkout), _) if checkout.libraries.is_some() => {
                (READ_LIBRARIES, EXPORT_LIBRARIES)
            }
            (_, Some(_)) => ("", HOOK),
            _ => ("", ""),
        };
        let leave = self.leave();
        let run = |files| {
            let command = Script {
                text: format!("{before}{ENTER}{}{leave}{after}{EXEC}", state::RESTORE),
                data: Some([hook.unwrap_or_default().as_bytes(), b"\0", state].concat()),
                files,
            };
            self.launch(checkout.as_ref(), command, argv, Command::status)
        };
        let reason = match left.read().and_then(files::Files::check) {
            // The project can leave too little room for them. Setup has run, so
            // go on without them then.
            Ok(files) => match run(Some(files)) {
                Err(error) if !error.may_have_launched() && error.snapshot_cleanup().is_none() => {
                    error.to_string()
                }
                result => return result,
            },
            Err(reason) => reason,
        };
        if left.left_more(&self.plan.build_files, entries) {
            let _paused = jdix_core::progress::pause();
            eprintln!(
                "warning: the hook and the command run without the files that setup left in \
                 /build: {reason}"
            );
        }
        // They would stay in memory for as long as the command runs.
        drop(left);
        run(None)
    }

    fn invoke<T: CommandOutcome>(
        &self,
        argv: &[impl AsRef<OsStr>],
        checkout: Option<Checkout<'_>>,
        hook: Option<&str>,
        run: impl FnOnce(&mut Command) -> std::io::Result<T>,
    ) -> Result<T, BuildError> {
        check_command(argv)?;
        let script = script(hook.map(Hook::Run), "", &self.leave(), EXEC)?;
        self.launch(checkout.as_ref(), script, argv, run)
    }

    /// Like [Self::capture_env], over a durable relocated copy of the inputs
    /// in `inputs` instead of the original store paths, so the captured
    /// variables name paths that exist on the host. An empty `inputs`
    /// receives a read-only relocation. A populated one is verified against
    /// the inputs and is never changed. It skips reading every byte only when
    /// a usable fingerprint kept beside it, as `.mise-pkg-fingerprint-<name>`
    /// in the same private parent (see [jdix_relocate::Check]), shows the
    /// directory unchanged since its relocation or last full check. Without
    /// one, every byte is read. Remove that file with the directory. A
    /// mismatch is an error and leaves the directory as found. An empty
    /// directory that no later run could verify, such as one carrying an
    /// SELinux label, is refused as `Unsupported` before anything is written,
    /// and one whose relocated files the host labels is refused the same way
    /// and emptied again, before setup runs.
    ///
    /// Supply a canonical, private (0700), user-owned directory dedicated
    /// to this exact input closure, outside the inputs, and short enough
    /// for every store path to relocate into (see
    /// [jdix_relocate::relocate_trees]). Hold exclusive access while it
    /// may be empty. Setup runs in Bubblewrap as for [Self::capture_env],
    /// with only `inputs` mounted, read-only, at its own path.
    pub fn capture_env_reused(&self, inputs: &Path) -> Result<DevShellEnv, BuildError> {
        self.capture_env_with(inputs, reuse::reused_inputs)
    }

    /// Like [Self::capture_env_reused], for inputs of which some are in `shared`, from
    /// [Self::shared_objects_by_closure], and only the others in `inputs`, which can stay
    /// empty. The caller has just checked that the shared ones are in their
    /// directory with [jdix_relocate::SharedObjects::check], and keeps them there
    /// unchanged for as long as the environment is used.
    ///
    /// `store` is a canonical directory that holds both. The environment has it as
    /// `NIX_STORE`, since nixpkgs' linker wrapper lets a program find only the libraries below
    /// that. Setup sees nothing else there.
    ///
    /// Each input is a mount of its own. With more than Bubblewrap takes, this is an
    /// [std::io::ErrorKind::Unsupported] error, before anything is written.
    /// [Self::capture_env_reused] has no such limit.
    pub fn capture_env_beside(
        &self,
        shared: &jdix_relocate::SharedObjects,
        inputs: &Path,
        store: &Path,
    ) -> Result<DevShellEnv, BuildError> {
        self.check_reused(inputs)?;
        // Of the store, the inputs in it are what counts.
        for dir in self.shared_dir(shared)?.into_iter().chain([store]) {
            not_in_build(dir)?;
        }
        self.check_mounts()?;
        check_sandbox()?;
        let own = reuse::reused_inputs_beside(self, shared, inputs)?;
        let placed = self.placed(shared, &own, store)?;
        self.capture_env_at(
            &placed,
            &placed.values().copied().collect::<Vec<_>>(),
            store,
        )
    }

    /// Like [Self::capture_env_reused], for an `inputs` that no later run can verify, which
    /// that method refuses as `Unsupported`, such as where the host labels every new file.
    /// It must be empty and receives a read-only relocation, which this doesn't check for
    /// labels. Use the environment as long as `inputs` stays in place and unchanged, but
    /// don't take the directory for another capture: empty it first.
    pub fn capture_env_relocated(&self, inputs: &Path) -> Result<DevShellEnv, BuildError> {
        self.capture_env_with(inputs, reuse::relocated_inputs)
    }

    fn capture_env_with(
        &self,
        inputs: &Path,
        provide: impl FnOnce(
            &StorePlan,
            &Path,
        ) -> Result<Vec<jdix_relocate::RelocatedObject>, BuildError>,
    ) -> Result<DevShellEnv, BuildError> {
        self.check_reused(inputs)?;
        check_sandbox()?;
        let objects = provide(&self.plan, inputs)?;
        let placed = (objects.iter())
            .map(|object| (&*object.source.store_path, &*object.path))
            .collect();
        self.capture_env_at(&placed, &[inputs], inputs)
    }

    fn check_reused(&self, inputs: &Path) -> Result<(), BuildError> {
        not_in_build(inputs)?;
        super::store::private_dir(inputs)?;
        self.check_outside_inputs(inputs)
    }

    /// Capture the environment with each input where `placed` has it, by store path. The
    /// sandbox shows `mounts` alone, which hold them all.
    fn capture_env_at(
        &self,
        placed: &BTreeMap<&str, &Path>,
        mounts: &[&Path],
        store: &Path,
    ) -> Result<DevShellEnv, BuildError> {
        use super::{rewrite, store::store_name};

        let plan = &self.plan;
        let mut names = BTreeMap::new();
        for (path, place) in placed {
            names.insert(store_name(path)?, super::physical(place)?);
        }
        let shell = rewrite(&plan.builder, &names)?;
        let mut env = BTreeMap::new();
        for (key, value) in &plan.env {
            env.insert(key.clone(), reuse::environment_value(value, &names)?);
        }
        env.insert("NIX_STORE".into(), super::physical(store)?.to_owned());
        let mut files = Vec::with_capacity(plan.build_files.len());
        for (name, text) in &plan.build_files {
            files.push((name.clone(), reuse::environment_value(text, &names)?));
        }
        let etc = tempfile::tempdir()?;
        StorePlan::write_etc(etc.path())?;
        // The script, its name and both directories.
        let mut command =
            plan.relocated_dev_command(etc.path(), mounts, &shell, &env, &files, 4)?;
        command
            .arg(format!(
                "{ENTER}{RUN_SETUP}{}{}",
                self.leave(),
                capture::CAPTURE
            ))
            .arg("mise-develop")
            .arg("/build")
            .arg("/workspace");
        let output = output::collect(&mut command, output::Errors::Kept)
            .map_err(|error| output::failed(error, SandboxError::Launch))?;
        DevShellEnv::parse(
            output,
            self.host_hook(&names).as_deref(),
            "/build",
            self.plan.outputs.keys().map(String::as_str),
        )
    }

    /// Run `script`, which receives `argv`. Every error raised once `run` is
    /// called is one [BuildError::may_have_launched] reports; every earlier one
    /// is raised before anything starts.
    fn launch<T: CommandOutcome>(
        &self,
        checkout: Option<&Checkout<'_>>,
        script: Script,
        argv: &[impl AsRef<OsStr>],
        run: impl FnOnce(&mut Command) -> std::io::Result<T>,
    ) -> Result<T, BuildError> {
        self.launch_with(checkout, script, None, argv, run)
    }

    /// Like [Self::launch], and Bubblewrap writes about its processes to `info`.
    fn launch_with<T: CommandOutcome>(
        &self,
        checkout: Option<&Checkout<'_>>,
        script: Script,
        info: Option<&std::fs::File>,
        argv: &[impl AsRef<OsStr>],
        run: impl FnOnce(&mut Command) -> std::io::Result<T>,
    ) -> Result<T, BuildError> {
        check_sandbox()?;
        let etc = tempfile::tempdir()?;
        StorePlan::write_etc(etc.path())?;
        let (root, cwd, libraries) = match checkout {
            Some(checkout) => (Some(&checkout.root), &*checkout.cwd, checkout.libraries),
            None => (None, Path::new("/build"), None),
        };
        // Keep the private lower tree alive until the child has exited.
        // The script, its name, both directories and the library paths.
        let more = argv.len() + 4 + if libraries.is_some() { 2 } else { 0 };
        let data = ShellData {
            hook: script.data.as_deref(),
            info,
            files: script.files.as_ref(),
        };
        let (mut command, lower) =
            self.plan
                .dev_command(etc.path(), root, data, libraries, more)?;
        command.arg(script.text).arg("mise-develop");
        if let Some(group) = libraries {
            command.arg(&group.pkg_config).arg(&group.cmake);
        }
        let outcome = run(command.arg(cwd).arg("/workspace").args(argv));
        drop(command);
        if let Some(lower) = lower {
            let path = lower.path().to_owned();
            if let Err(source) = lower.close() {
                return Err(crate::SnapshotCleanup {
                    directory: path,
                    started: true,
                    outcome: outcome.map(CommandOutcome::status),
                    source,
                }
                .into());
            }
        }
        outcome.map_err(|err| output::failed(err, SandboxError::Command))
    }
}

/// What a development shell's Bash runs.
#[cfg(target_os = "linux")]
struct Script {
    /// Only fixed fragments belong in here, neither a hook nor arguments.
    text: String,
    /// The contents of `/mise-shell-hook`, without the last NUL.
    data: Option<Vec<u8>>,
    /// What `/build` holds instead of the files that the derivation declares.
    files: Option<files::Files>,
}

/// How setup ended, and what it left in `/build` if it started.
#[cfg(target_os = "linux")]
struct SetupRun {
    output: Output,
    left: Option<files::Setup>,
}

/// Run `command` with [state::BEFORE], and copy what setup prints to stderr
/// meanwhile. No process of its sandbox is left when this returns.
#[cfg(target_os = "linux")]
fn run_setup(command: &mut Command, info: &std::fs::File) -> std::io::Result<SetupRun> {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;
    let mut relay = crate::relay::Relay::new()?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(relay.to(std::io::stderr())?)
        .spawn()?;
    let mut finish = || {
        let mut stdout = BufReader::new(child.stdout.take().expect("piped"));
        let mut ready = String::new();
        stdout.by_ref().take(64).read_line(&mut ready)?;
        let mut setup = match &*ready {
            "ready\n" => Some(files::Setup::new(info)?),
            _ => None,
        };
        // Now it starts setup.
        drop(child.stdin.take());
        let mut state = Vec::new();
        let max = output::MAX_BYTES;
        stdout.take(max as u64 + 1).read_to_end(&mut state)?;
        if state.len() > max {
            return Err(output::too_much());
        }
        let status = child.wait()?;
        if let Some(setup) = &mut setup {
            setup.wait()?;
        }
        Ok((status, state, setup))
    };
    let result: std::io::Result<_> = finish();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let (status, stdout, setup) = result?;
    Ok(SetupRun {
        left: setup,
        output: Output {
            status,
            stdout,
            stderr: Vec::new(),
        },
    })
}

/// Run the fixed `head` fragment, setup, `leave` and then the fixed `tail` fragment:
/// [EXEC] for a command, or a capture script for the environment.
#[cfg(target_os = "linux")]
fn script(
    hook: Option<Hook<'_>>,
    head: &str,
    leave: &str,
    tail: &str,
) -> Result<Script, BuildError> {
    let (text, before, after) = match hook {
        Some(Hook::Run(text)) => (Some(text), "", HOOK),
        Some(Hook::Setup(text)) => (Some(text), SETUP_HOOK, ""),
        None => (None, "", ""),
    };
    check_hook(text)?;
    Ok(Script {
        text: format!("{head}{before}{ENTER}{RUN_SETUP}{leave}{after}{tail}"),
        data: text.map(|text| text.as_bytes().to_owned()),
        files: None,
    })
}

/// Linux limits each exec string to 32 pages. Enforce the 4 KiB page bound
/// even on larger-page hosts, before any setup or hook side effects. `hook` is
/// the prepared text after placeholder expansion.
#[cfg(target_os = "linux")]
fn check_hook(hook: Option<&str>) -> Result<(), BuildError> {
    const MAX_HOOK_BYTES: usize = 128 * 1024 - b"shellHook=\0".len();
    if hook.is_some_and(|text| text.len() > MAX_HOOK_BYTES) {
        return Err(Unsupported(
            "shellHook environment entry exceeds 128 KiB".into(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_command(argv: &[impl AsRef<OsStr>]) -> Result<(), BuildError> {
    if argv.first().is_none_or(|arg| {
        let program = arg.as_ref().as_encoded_bytes();
        program.is_empty() || program.starts_with(b"-")
    }) {
        return Err(Invalid("expected a development command".into()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
trait CommandOutcome {
    fn status(self) -> ExitStatus;
}

#[cfg(target_os = "linux")]
impl CommandOutcome for ExitStatus {
    fn status(self) -> ExitStatus {
        self
    }
}

#[cfg(target_os = "linux")]
impl CommandOutcome for SetupRun {
    fn status(self) -> ExitStatus {
        self.output.status
    }
}

#[cfg(target_os = "linux")]
impl CommandOutcome for Output {
    fn status(self) -> ExitStatus {
        self.status
    }
}

fn check_shell_key(key: &str) -> Result<(), BuildError> {
    if matches!(
        key,
        "BASH_ENV" | "ENV" | "PROMPT_COMMAND" | "SHELLOPTS" | "BASHOPTS"
    ) || key.starts_with("BASH_FUNC_")
    {
        return Err(Unsupported(format!("shell startup variable {key}")));
    }
    Ok(())
}

fn check_structured_shell_key(key: &str) -> Result<(), BuildError> {
    check_shell_key(key)?;
    if matches!(
        key,
        "PATH"
            | "IN_NIX_SHELL"
            | "NIX_STORE"
            | "NIX_BUILD_TOP"
            | "NIX_BUILD_CORES"
            | "NIX_ATTRS_JSON_FILE"
            | "NIX_ATTRS_SH_FILE"
            | "NIX_LOG_FD"
            | "PWD"
            | "TERM"
    ) {
        return Err(Unsupported(key.to_owned()));
    }
    Ok(())
}

fn relative_directory(cwd: &Path) -> Result<PathBuf, BuildError> {
    let mut directory = PathBuf::new();
    for component in cwd.components() {
        match component {
            Component::Normal(name) => directory.push(name),
            Component::CurDir => (),
            _ => {
                return Err(Invalid(
                    "expected a checkout-relative working directory".into(),
                ));
            }
        }
    }
    Ok(directory)
}

fn snapshot_directory(source: &LargeSource<'_>, cwd: &Path) -> Result<PathBuf, BuildError> {
    let directory = relative_directory(cwd)?;
    const MAX_ENTRIES: usize = DevShellPlan::MAX_SNAPSHOT_ENTRIES;
    // The root itself is not copied. Check before allocating file descriptors.
    if source.entries().nth(MAX_ENTRIES + 1).is_some() {
        return Err(Unsupported(format!(
            "development snapshot exceeds {MAX_ENTRIES} entries"
        )));
    }
    if !source.entries().any(|(path, node)| {
        path == directory.as_os_str().as_encoded_bytes() && matches!(node, Entry::Directory)
    }) {
        return Err(Invalid(
            "expected a directory in the checkout snapshot".into(),
        ));
    }
    Ok(directory)
}

#[cfg(target_os = "linux")]
struct Checkout<'a> {
    libraries: Option<&'a DevShellLibraries>,
    root: Workspace<'a>,
    cwd: PathBuf,
}

#[cfg(target_os = "linux")]
impl<'a> Checkout<'a> {
    fn snapshot(source: &'a LargeSource<'a>, cwd: &Path) -> Result<Self, BuildError> {
        Ok(Self {
            libraries: None,
            root: Workspace::Snapshot(source),
            cwd: Path::new("/workspace").join(snapshot_directory(source, cwd)?),
        })
    }

    fn open(root: &Path, cwd: &Path) -> Result<Self, BuildError> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};

        if !root.is_absolute()
            || root.parent().is_none()
            || root.components().any(|c| c == Component::ParentDir)
            || ["/proc", "/sys", "/dev"]
                .iter()
                .any(|p| root.starts_with(p))
        {
            return Err(Invalid("expected an absolute checkout directory".into()));
        }
        let directory = Path::new("/workspace").join(relative_directory(cwd)?);
        // Pin the mount source without following links in any component.
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let root = openat2(CWD, root, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)
            .map_err(|err| Invalid(format!("opening checkout: {err}")))?;
        if !cwd.as_os_str().is_empty() {
            openat2(
                &root,
                cwd,
                flags,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(|err| Invalid(format!("opening checkout working directory: {err}")))?;
        }
        Ok(Self {
            libraries: None,
            root: Workspace::ReadOnly(root),
            cwd: directory,
        })
    }
}

/// Assign each declared output a safe, unique directory name under the
/// private build directory.
///
/// The `out` output keeps the name `out` for compatibility. Every other
/// output gets a fixed-width `slot-<hex>` name so names containing `=` or `?`,
/// relative components like `.` or `..`, or case-folded pairs like `dev`
/// and `Dev` never fail path validation, escape the build directory, alias
/// on case-insensitive volumes, or turn one output path into a prefix of
/// another (for example `$out-0` vs another output's slot).
pub(super) fn output_slots(outputs: impl IntoIterator<Item = String>) -> BTreeMap<String, String> {
    let mut slots = BTreeMap::new();
    let mut index = 0usize;
    for name in outputs {
        let slot = if name == "out" {
            "out".to_owned()
        } else {
            let slot = format!("slot-{index:016x}");
            index += 1;
            slot
        };
        slots.insert(name, slot);
    }
    slots
}

#[cfg(test)]
mod tests {
    use super::output_slots;
    #[cfg(target_os = "linux")]
    use super::*;
    use std::collections::BTreeSet;

    /// A shell with these attributes, whose `stdenv` is its only input.
    #[cfg(target_os = "linux")]
    fn closure(attributes: &str) -> FlakeClosure {
        use jdix_nix_eval::verified::{Installable, installable_closure};
        use jdix_store::source::{nar_from_files, nar_hash};

        let system = crate::derivation::host_system();
        let flake = format!(
            r#"{{ outputs = {{ self }}: let
              system = "{system}";
              boot = derivation {{ name = "boot"; inherit system; builder = "/never"; }};
              shell = "${{boot}}/bin/sh";
              stdenv = derivation {{ name = "stdenv"; inherit system shell; builder = shell; }};
              out = builtins.placeholder "out";
            in {{ devShells.{system}.default = derivation {{
              name = "dev"; inherit system stdenv; builder = shell; {attributes}
            }}; }}; }}"#
        );
        let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
        let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        installable_closure(
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
            &root,
            &BTreeMap::new(),
            &system,
            Installable::DevShell(None),
        )
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn plan(attributes: &str) -> Result<DevShellPlan, BuildError> {
        let closure = closure(attributes);
        let temp = tempfile::tempdir().unwrap();
        let objects: Vec<_> = ["stdenv", "boot"]
            .into_iter()
            .map(|name| {
                let drv = closure
                    .derivations
                    .values()
                    .find(|drv| drv.json["name"] == name)
                    .unwrap();
                let path = temp.path().canonicalize().unwrap().join(name);
                std::fs::create_dir_all(path.join("bin")).unwrap();
                std::fs::write(path.join("bin/sh"), "").unwrap();
                LocalObject {
                    store_path: drv.outputs["out"].clone(),
                    nar_hash: format!("sha256:{}", "0".repeat(52)),
                    path,
                    references: Default::default(),
                }
            })
            .collect();
        DevShellPlan::new(&closure, &objects)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listed_values_become_files_that_name_the_private_output() {
        let shell = plan(
            r#"a = "${out}/a"; b = "${out}/b"; passAsFile = "b\t\r\n";
               shellHook = "echo ${out}";"#,
        )
        .unwrap();
        assert_eq!(shell.plan.env["a"], "/build/out/a");
        assert!(!shell.plan.env.contains_key("b"));
        let [(file, text)] = &shell.plan.build_files[..] else {
            panic!("{:?}", shell.plan.build_files)
        };
        assert_eq!(shell.plan.env["bPath"], format!("/build/{file}"));
        assert_eq!(text, "/build/out/b");
        assert_eq!(shell.command_hook.as_deref(), Some("echo /build/out"));
        // The original stays available for inspection.
        let original = format!("echo {}", jdix_store::identity::placeholder("out"));
        assert_eq!(shell.shell_hook(), Some(original.as_str()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hook_never_reaches_setup_as_a_file() {
        let with_list = |list: &str| {
            plan(&format!(
                r#"passAsFile = {list}; shellHook = "secret-hook";"#
            ))
        };
        for list in [
            r#""shellHook""#,
            r#"" name\tshellHook\n""#,
            r#""name\r\nshellHook\r""#,
            r#"[ "name" "shellHook" ]"#,
        ] {
            assert!(
                matches!(with_list(list), Err(Unsupported(m)) if m == "passAsFile for shellHook"),
                "{list}"
            );
        }
        // These are names of other variables, which do not exist.
        for list in [r#""shellHook,""#, r#""shellHookPath""#, r#""shellhook""#] {
            let shell = with_list(list).unwrap();
            assert!(shell.plan.build_files.is_empty());
            for name in ["shellHook", "shellHookPath"] {
                assert!(!shell.plan.env.contains_key(name), "{list}");
            }
        }
        // With structured attributes the list means nothing, and the hook is
        // left out of both files.
        let shell = plan(
            r#"__structuredAttrs = true; passAsFile = [ "shellHook" ];
               shellHook = "secret-hook ${out}"; a = out;"#,
        )
        .unwrap();
        assert_eq!(shell.plan.build_files.len(), 2);
        for (_, text) in &shell.plan.build_files {
            assert!(!text.contains("secret-hook"), "{text}");
            assert!(text.contains("/build/out"), "{text}");
        }
        let hook = shell.command_hook.as_deref();
        assert_eq!(hook, Some("secret-hook /build/out"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_output_placeholder_in_a_variable_name_fails_before_staging() {
        for attributes in [
            r#""${out}" = "x";"#,
            r#""a${out}b" = "x"; passAsFile = "a${out}b";"#,
        ] {
            for result in [
                DevShellPlan::preflight(&closure(attributes)),
                plan(attributes).map(|_| ()),
            ] {
                assert!(
                    matches!(&result, Err(Unsupported(m)) if m.contains("variable name")),
                    "{attributes}: {result:?}"
                );
            }
        }
        // Any other placeholder is plain text, and structured attributes are
        // not variables.
        for attributes in [
            r#""${builtins.placeholder "nope"}" = "x"; a = out;"#,
            r#"__structuredAttrs = true; "${out}" = "x";"#,
        ] {
            DevShellPlan::preflight(&closure(attributes)).unwrap();
            plan(attributes).unwrap();
        }
    }

    #[test]
    fn output_slots_are_safe_unique_and_case_distinct() {
        let mut names: Vec<String> = ["out", "Out", "dev", "Dev", "a=b", "c?d", ".", "..", "out-0"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        for i in 0..16 {
            names.push(format!("extra-{i}"));
        }
        let slots = output_slots(names);
        assert_eq!(slots["out"], "out");
        let lowered: Vec<String> = slots.values().map(|s| s.to_ascii_lowercase()).collect();
        let unique: BTreeSet<&String> = lowered.iter().collect();
        assert_eq!(unique.len(), slots.len());
        for (i, a) in lowered.iter().enumerate() {
            for (j, b) in lowered.iter().enumerate() {
                if i != j {
                    assert!(!b.starts_with(a), "slot {a:?} is a prefix of {b:?}");
                }
            }
        }
        for slot in slots.values() {
            assert!(
                slot.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "unsafe slot {slot:?}"
            );
            assert!(!slot.is_empty());
        }
        // Appending trailing text like `-0` to `out` must never collide with another slot.
        assert!(!lowered.iter().any(|s| s == "out-0"));
    }
}
