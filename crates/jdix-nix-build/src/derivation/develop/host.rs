//! Start a development session on the host, outside any sandbox, from a
//! captured environment: a command, the user's shell, or an interactive
//! Bash with stdenv's functions. The shell hook runs only when asked.

use super::capture::{RESERVED, SANDBOX_ONLY, list_exports, raw_records, too_long};
use crate::BuildError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run the hook, record its exports when asked, then set again what the
/// layers above the shell set, so that they still win over the hook. The
/// files sit in `$mise_dev_dir`, so no path is written into shell source.
/// `read -d ''` fails at the end of a file without NUL, so its status is
/// ignored. The exports the hook starts with are recorded as the baseline
/// it is compared with, since Bash resets some of them, such as `IFS`, and
/// [STARTUP] keeps others out until after the hook. So is the `PATH` it
/// starts with, since Bash supplies one when the environment has none.
///
/// The hook starts with Bash's default options, as in the sandbox:
/// [STARTUP] keeps inherited options out of Bash's environment. It is
/// sourced, not evaluated, so that a `return` ends only the hook and the
/// rest still runs; a hook that turned on `set -e` and returns a failure
/// ends the session, as any failed command would then. The options that
/// change how the launcher's own commands behave (`-e`, `-u`, `-a`, `-x`,
/// `-C`) are put aside while it records and sets values again, so no value
/// is traced or exported by accident, and an interactive session gets them
/// back at the end of its rcfile; a command never runs with them.
///
/// The record is complete only once `complete` exists, so a failed write
/// never leaves a snapshot to read. `set_again!` describes how values are
/// set again after the hook.
macro_rules! hook_body {
    () => {
        concat!(
            r#"
builtin set +eu
if [[ -n $mise_dev_record ]]; then
    # Created only if absent: a second run of the same command stops here
    # rather than leave the first run's record to be read as its own.
    builtin set -C
    builtin printf '%s' "${PATH-}" > "$mise_dev_dir/path0" || builtin exit 125
    {
"#,
            list_exports!(),
            r#"
    } > "$mise_dev_dir/exports0" || builtin exit 125
    builtin set +C
fi
# A hook that cannot be opened ends the session, rather than run it
# without its hook. `read` also fails at the end of a file without a NUL,
# so only the redirection decides.
{ IFS= builtin read -r -d '' shellHook || builtin true; } < "$mise_dev_dir/hook" || builtin exit 125
builtin export shellHook
builtin source "$mise_dev_dir/hook"
# Unset directly, not checked in a subshell, which a redirection failure
# would let pass. `unset -n` clears a nameref rather than the variable it
# names, and leaves an ordinary variable for `unset -v`. Neither changes
# `$-`.
if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403 )); then
    builtin unset -n mise_dev_opts mise_dev_set mise_dev_name mise_dev_value mise_dev_end mise_dev_arg mise_dev_argv mise_dev_count mise_dev_exclude mise_dev_excount mise_dev_ex mise_dev_cmd mise_dev_found mise_dev_noexec mise_dev_rest mise_dev_entry mise_dev_skip mise_dev_cand &&
        builtin unset -v mise_dev_opts mise_dev_set mise_dev_name mise_dev_value mise_dev_end mise_dev_arg mise_dev_argv mise_dev_count mise_dev_exclude mise_dev_excount mise_dev_ex mise_dev_cmd mise_dev_found mise_dev_noexec mise_dev_rest mise_dev_entry mise_dev_skip mise_dev_cand
else
    builtin unset mise_dev_opts mise_dev_set mise_dev_name mise_dev_value mise_dev_end mise_dev_arg mise_dev_argv mise_dev_count mise_dev_exclude mise_dev_excount mise_dev_ex mise_dev_cmd mise_dev_found mise_dev_noexec mise_dev_rest mise_dev_entry mise_dev_skip mise_dev_cand
fi || {
    builtin printf 'the shell hook made a mise_dev_ variable read-only\n' >&2
    builtin exit 125
}
mise_dev_opts=$-
builtin set +euaxCET
if [[ -n $mise_dev_record ]]; then
    # A `DEBUG`, `ERR` or `RETURN` trap the hook left would run during the
    # listing and could write into the record. A subshell runs none of them
    # without `set -E` or `set -T`, which an interactive session gets back
    # with the hook's other options.
    (
"#,
            list_exports!(),
            r#"
    ) > "$mise_dev_dir/exports" || builtin exit 125
    builtin true > "$mise_dev_dir/complete" || builtin exit 125
fi
"#,
            set_again!("above"),
        )
    };
}

/// Export each `name=value` in a launcher file again, after the hook. In
/// `above`, `PATH` holds entries to prepend to the hook's. Whatever the hook
/// declared the name as (an array, `declare -u`, `declare -i`, a nameref)
/// is cleared first, so that the value is an exported scalar, and the whole
/// value is then compared with `test`, which `nocasematch` does not change.
/// A file that cannot be read, or a value that cannot be set, such as a
/// read-only one, stops the session rather than letting it run with the
/// hook's value. Each file ends with an empty record, so a read error or a
/// cut-short file is not taken for the end of the file.
macro_rules! set_again {
    ($file:literal) => {
        concat!(
            r#"
mise_dev_end=
while IFS= builtin read -r -d '' mise_dev_set; do
    if builtin test -z "$mise_dev_set"; then
        mise_dev_end=end
        builtin break
    fi
    mise_dev_name=${mise_dev_set%%=*}
    mise_dev_value=${mise_dev_set#*=}
    if builtin test "$mise_dev_name" = PATH; then
        mise_dev_value=$mise_dev_value${PATH+:$PATH}
    fi
    if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403 )); then
        builtin unset -n "$mise_dev_name" && builtin unset -v "$mise_dev_name"
    else
        builtin unset -v "$mise_dev_name"
    fi && builtin export "$mise_dev_name=$mise_dev_value" &&
        builtin test "${!mise_dev_name}" = "$mise_dev_value" || {
        builtin printf 'cannot set %s again\n' "$mise_dev_name" >&2
        builtin exit 125
    }
done < "$mise_dev_dir/"#,
            $file,
            r#"" && builtin test -n "$mise_dev_end" || {
    builtin printf 'cannot read the launcher file %s\n' "#,
            $file,
            r#" >&2
    builtin exit 125
}
builtin unset mise_dev_set mise_dev_name mise_dev_value mise_dev_end
"#
        )
    };
}

/// Export what [STARTUP] kept out of Bash's environment, last.
macro_rules! restore {
    () => {
        set_again!("restore")
    };
}

/// Variables that change how Bash starts, before the hook or rcfile runs:
/// `SHELLOPTS` and `BASHOPTS` set its options, such as `noexec`, and
/// `POSIXLY_CORRECT` makes an interactive Bash read `$ENV` instead of its
/// rcfile. Bash-backed sessions start without them. `SHELLOPTS` and
/// `BASHOPTS` describe a shell, so they are not passed on; the others are
/// exported again after the hook.
const STARTUP: [&str; 3] = ["SHELLOPTS", "BASHOPTS", "POSIXLY_CORRECT"];
const NOT_RESTORED: [&str; 2] = ["SHELLOPTS", "BASHOPTS"];

/// Read `argv` and `exclude_dirs`, resolve a bare command name on `PATH`
/// (or Bash's default search path when `PATH` was absent from the
/// environment) skipping excluded directories while leaving the child's
/// `PATH` unchanged, then replace Bash with the command.
macro_rules! lookup_and_exec {
    () => {
        r#"
# `argv` starts with the number of arguments, so a read error or a file cut
# short stops here rather than running a shorter command.
mise_dev_argv=()
{
    IFS= builtin read -r -d '' mise_dev_count &&
        builtin test -n "$mise_dev_count" && builtin test -z "${mise_dev_count//[0-9]/}" &&
        builtin test "$mise_dev_count" -gt 0 || builtin exit 125
    while builtin test "${#mise_dev_argv[@]}" -lt "$mise_dev_count"; do
        IFS= builtin read -r -d '' mise_dev_arg || builtin exit 125
        mise_dev_argv+=("$mise_dev_arg")
    done
} < "$mise_dev_dir/argv" || builtin exit 125
# `exclude_dirs` starts with the number of excluded PATH directories, so a
# read error or a file cut short stops here rather than running unfiltered.
mise_dev_exclude=()
{
    IFS= builtin read -r -d '' mise_dev_excount &&
        builtin test -n "$mise_dev_excount" && builtin test -z "${mise_dev_excount//[0-9]/}" || builtin exit 125
    while builtin test "${#mise_dev_exclude[@]}" -lt "$mise_dev_excount"; do
        IFS= builtin read -r -d '' mise_dev_ex || builtin exit 125
        mise_dev_exclude+=("$mise_dev_ex")
    done
} < "$mise_dev_dir/exclude_dirs" || builtin exit 125
if builtin test "$mise_dev_excount" -gt 0; then
    mise_dev_cmd=${mise_dev_argv[0]}
    case "$mise_dev_cmd" in
        */*) ;;
        *)
            mise_dev_found=
            mise_dev_noexec=
            if builtin test -n "${PATH+x}"; then
                mise_dev_rest=$PATH:
            else
                mise_dev_rest=
            fi
            while builtin test -n "$mise_dev_rest"; do
                mise_dev_entry=${mise_dev_rest%%:*}
                mise_dev_rest=${mise_dev_rest#*:}
                if builtin test -z "$mise_dev_entry"; then
                    mise_dev_entry=.
                else
                    while builtin test "$mise_dev_entry" != / && case "$mise_dev_entry" in */) builtin true;; *) builtin false;; esac; do
                        mise_dev_entry=${mise_dev_entry%/}
                    done
                fi
                mise_dev_skip=
                for mise_dev_ex in "${mise_dev_exclude[@]}"; do
                    if builtin test "$mise_dev_entry" = "$mise_dev_ex" || builtin test "$mise_dev_entry" -ef "$mise_dev_ex"; then
                        mise_dev_skip=1
                        builtin break
                    fi
                done
                if builtin test -n "$mise_dev_skip"; then
                    builtin continue
                fi
                if builtin test "$mise_dev_entry" = /; then
                    mise_dev_cand="/$mise_dev_cmd"
                else
                    mise_dev_cand="$mise_dev_entry/$mise_dev_cmd"
                fi
                if builtin test -f "$mise_dev_cand"; then
                    if builtin test -x "$mise_dev_cand"; then
                        mise_dev_found=$mise_dev_cand
                        builtin break
                    elif builtin test -z "$mise_dev_noexec"; then
                        mise_dev_noexec=$mise_dev_cand
                    fi
                fi
            done
            if builtin test -n "$mise_dev_found"; then
                mise_dev_argv[0]=$mise_dev_found
            elif builtin test -n "$mise_dev_noexec"; then
                mise_dev_argv[0]=$mise_dev_noexec
            else
                builtin printf 'mise-develop: %s: command not found\n' "$mise_dev_cmd" >&2
                builtin exit 127
            fi
            ;;
    esac
fi
builtin unset mise_dev_arg mise_dev_count mise_dev_opts mise_dev_exclude mise_dev_excount mise_dev_ex mise_dev_cmd mise_dev_found mise_dev_noexec mise_dev_rest mise_dev_entry mise_dev_skip mise_dev_cand
builtin exec -- "${mise_dev_argv[@]}"
"#
    };
}

/// Load stdenv's functions, run the hook, optionally record what it
/// exported, set the layers above the shell again, then replace Bash with
/// the command. `$1` is the launcher's directory and `$2` is `record` or
/// empty. `BASH_ENV` is kept out of Bash's own environment, so its file is
/// not sourced before the hook, and exported again here from the private
/// `bash_env` file, never from an argument another process could list. Like `nix develop`, a hook may end the session, even
/// with status 0, and an ordinary false command does not abort unless the
/// hook opts in. The functions are not exported, so the command never sees
/// them. The command's arguments are read from `argv` only after the hook,
/// so they are never in the hook's shell variables. This keeps them out of
/// the hook's way; it is not isolation from the hook, which is trusted
/// code on the host.
const HOOK_THEN_EXEC: &str = concat!(
    r#"
readonly mise_dev_dir="$1" mise_dev_record="$2"
set --
"#,
    set_again!("bash_env"),
    r#"
builtin source "$mise_dev_dir/functions" || builtin exit 125
"#,
    hook_body!(),
    restore!(),
    lookup_and_exec!(),
);

/// Restore `BASH_ENV` and `POSIXLY_CORRECT`, look up a bare command in the
/// session's working directory skipping `exclude_dirs`, and replace Bash
/// with it. Used when no hook is configured so the lookup runs after the
/// caller's working directory is applied and honors Bash's default search
/// path when `PATH` is absent.
const LOOKUP_THEN_EXEC: &str = concat!(
    r#"
readonly mise_dev_dir="$1"
set --
"#,
    set_again!("bash_env"),
    restore!(),
    lookup_and_exec!(),
);

/// The start of an interactive Bash rcfile's own part, after the functions.
const RC_START: &str = r#"
mise_dev_dir=${BASH_SOURCE[0]%/*}
"#;

/// The hook, in an interactive Bash rcfile.
const RC_HOOK: &str = hook_body!();

/// The end of an interactive rcfile: the options the hook set come back
/// last, `-x` after everything else, so the launcher's own work is never
/// traced.
const RC_END: &str = concat!(
    restore!(),
    r#"
builtin unset mise_dev_dir mise_dev_record
# The hook's `nocasematch` would let a saved `E` match `*e*`, so the options
# are compared without it, and it comes back after them, marked by `%`,
# which `$-` never holds.
if builtin shopt -q nocasematch; then
    builtin shopt -u nocasematch
    mise_dev_opts=$mise_dev_opts%
fi
[[ $mise_dev_opts != *e* ]] || builtin set -e
[[ $mise_dev_opts != *u* ]] || builtin set -u
[[ $mise_dev_opts != *a* ]] || builtin set -a
[[ $mise_dev_opts != *C* ]] || builtin set -C
[[ $mise_dev_opts != *E* ]] || builtin set -E
[[ $mise_dev_opts != *T* ]] || builtin set -T
[[ $mise_dev_opts != *%* ]] || builtin shopt -s nocasematch
if [[ $mise_dev_opts == *x* ]]; then
    builtin unset mise_dev_opts
    builtin set -x
else
    builtin unset mise_dev_opts
fi
"#
);

/// What to start after the environment and optional hook.
pub enum DevShellProgram<'a> {
    /// An executable and its arguments, such as the user's `$SHELL` or one
    /// command. Without a hook it is started directly, without Bash.
    Command(&'a [OsString]),
    /// Like [Self::Command], but skips `exclude_dirs` when looking up a bare
    /// command name (one without `/`) on `PATH` in the session's working
    /// directory. The child's `PATH` environment variable is left unchanged.
    /// With a hook, the lookup runs after the hook and [DevShellLaunch::above]
    /// have updated `PATH`; without a hook, a bare command with non-empty
    /// `exclude_dirs` still uses [DevShellLaunch::bash] so the lookup runs
    /// after the caller's working directory is applied.
    CommandExcluding {
        argv: &'a [OsString],
        exclude_dirs: &'a [PathBuf],
    },
    /// An interactive Bash whose rcfile loads [DevShellLaunch::functions]
    /// and then runs the hook. The functions stay defined in the session.
    /// The user's own `~/.bashrc` is not read, as with `nix develop`. A
    /// Bash built to read a system bashrc, such as Debian's
    /// `/etc/bash.bashrc`, reads it first, as it does for every interactive
    /// shell; `--norc` would skip the rcfile too. The values in
    /// [DevShellLaunch::above] are set again after it and the hook.
    Bash,
}

/// A development session on the host, with no sandbox: it gets the
/// caller's terminal, network, files and credentials. The caller trusts the
/// hook and the captured functions as code, composes the complete
/// environment, and sets the working directory on the returned command.
pub struct DevShellLaunch<'a> {
    /// The complete environment of the session. Nothing else is inherited.
    /// A session that starts Bash leaves out `SHELLOPTS` and `BASHOPTS`, and
    /// exports `POSIXLY_CORRECT` only after the hook (see [STARTUP]).
    pub env: &'a BTreeMap<OsString, OsString>,
    /// The Bash that runs the hook and, for [DevShellProgram::Bash], the
    /// session.
    pub bash: &'a Path,
    /// The shell hook to run first, or `None` to skip it.
    pub hook: Option<&'a str>,
    /// stdenv's functions (the captured [super::DevShellEnv::functions]),
    /// defined before the hook so that it can call them, as in
    /// `nix develop`. They are code: never exported, so a command or the
    /// user's shell started after the hook does not get them.
    pub functions: &'a str,
    /// Names of the captured functions as reported by Bash (the captured
    /// [super::DevShellEnv::function_names]), used to drop inherited
    /// `BASH_FUNC_<name>%%` exports without scanning [Self::functions].
    pub function_names: &'a [String],
    /// What the layers above the shell set in [Self::env], such as project
    /// tools, `[env]` and a task's variables. After the hook they are set
    /// again, so the hook cannot override them; a hook that keeps one from
    /// being set ends the session. `PATH` here holds entries to prepend
    /// again; an empty one prepends nothing. Unused without a hook.
    pub above: &'a BTreeMap<OsString, OsString>,
    /// Record what the hook exported, for [Self::recorded_exports].
    pub record: bool,
    /// A canonical path to an empty, private (0700), user-owned directory
    /// for the launcher's files, whose ancestors belong to root or the user
    /// and are not writable by others unless sticky. Keep it until the
    /// session exits, then remove it. It is absolute so that
    /// [Self::recorded_exports] reads the same directory whatever the
    /// caller's working directory is then.
    pub runtime: &'a Path,
}

/// What a shell hook exported, kept as data so that later commands can
/// apply it without running the hook again.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HookExports {
    /// Variables the hook added or changed. `PATH` is not among them.
    pub variables: BTreeMap<String, String>,
    /// Entries the hook prepended to `PATH`, joined with `:`, if any.
    pub path_prepend: Option<String>,
    /// Entries the hook removed from `PATH`, joined with `:`, if any. A
    /// replay removes them only from the shell's own entries: numtide's
    /// devshell, for example, removes stdenv's `/path-not-set`.
    pub path_remove: Option<String>,
    /// Variables the hook unset. A replay leaves out the shell's value for
    /// them; it does not unset a value the shell inherited.
    pub removed: Vec<String>,
    /// Variables the hook changed in ways that cannot be replayed: host
    /// identity and private directories, and a `PATH` it removed,
    /// reordered or appended to.
    pub dropped: Vec<String>,
}

impl HookExports {
    /// The names among [Self::variables] that carry code (see
    /// [jdix_core::is_code_bearing]).
    pub fn code_bearing(&self) -> Vec<&str> {
        self.variables
            .keys()
            .map(String::as_str)
            .filter(|name| jdix_core::is_code_bearing(name))
            .collect()
    }

    /// What a later consumer may replay as data. Under
    /// [jdix_core::EnvPolicy::Denylist], a recorded hook export that
    /// carries code is applied only by running the hook again, explicitly,
    /// never from the record. `DenylistExcept` replays the names it lists,
    /// code-bearing or not: those must come from the user's own grants,
    /// never from project configuration.
    pub fn data_variables(&self, policy: jdix_core::EnvPolicy<'_>) -> super::DataVariables {
        super::DataVariables::split(&self.variables, policy)
    }
}

impl DevShellLaunch<'_> {
    /// Build the command. Files it needs are written to [Self::runtime].
    pub fn command(&self, program: DevShellProgram<'_>) -> Result<Command, BuildError> {
        // The caller sets the session's directory, so Bash must not resolve
        // the launcher's files against it.
        let runtime = self.runtime;
        check_runtime(runtime)?;
        if fs::read_dir(runtime)?.next().is_some() {
            return Err(BuildError::Invalid(format!(
                "expected an empty launcher directory: {}",
                runtime.display()
            )));
        }
        if let Some(name) = self
            .env
            .keys()
            .find(|name| name.to_string_lossy().starts_with(RESERVED))
        {
            return Err(BuildError::Invalid(format!(
                "{name:?} uses the launcher's reserved prefix {RESERVED}"
            )));
        }
        // No program can start with a NUL in its environment.
        if let Some(name) = self
            .env
            .iter()
            .find(|(name, value)| name.as_bytes().contains(&0) || value.as_bytes().contains(&0))
            .map(|(name, _)| name)
        {
            return Err(BuildError::Invalid(format!("{name:?} contains NUL")));
        }
        // Everything is checked and serialized before any file is written,
        // so a refused launch leaves the directory empty for a retry.
        let mut env = self.env.clone();
        let mut files: Vec<(&str, Vec<u8>)> = Vec::new();
        let needs_bash = match (&program, self.hook) {
            (DevShellProgram::Bash, _) | (_, Some(_)) => true,
            (DevShellProgram::CommandExcluding { argv, exclude_dirs }, None) => {
                !exclude_dirs.is_empty()
                    && argv
                        .first()
                        .is_some_and(|p| !p.is_empty() && !p.as_bytes().contains(&b'/'))
            }
            (DevShellProgram::Command(_), None) => false,
        };
        if needs_bash {
            let mut restore = Vec::new();
            for name in STARTUP {
                if let Some(value) = env.remove(OsStr::new(name))
                    && !NOT_RESTORED.contains(&name)
                {
                    if value.as_bytes().contains(&0) {
                        return Err(BuildError::Invalid(format!("{name} contains NUL")));
                    }
                    restore.extend_from_slice(name.as_bytes());
                    restore.push(b'=');
                    restore.extend_from_slice(value.as_bytes());
                    restore.push(0);
                }
            }
            restore.push(0);
            files.push(("restore", restore));
            if self.hook.is_some() || matches!(program, DevShellProgram::Bash) {
                // A captured function replaces an inherited one of the same
                // name, but Bash would keep the inherited one's export, and so
                // pass the captured code to every command.
                for name in self.function_names {
                    env.remove(OsStr::new(&format!("BASH_FUNC_{name}%%")));
                }
            }
        }
        let mut command = match (&program, self.hook) {
            (DevShellProgram::Command(argv), None) => {
                let (program, args) = argv
                    .split_first()
                    .filter(|(program, _)| !program.is_empty())
                    .ok_or_else(|| BuildError::Invalid("expected a development command".into()))?;
                let mut command = Command::new(program);
                command.args(args);
                command
            }
            (DevShellProgram::CommandExcluding { argv, exclude_dirs }, None) => {
                let (program, args) = argv
                    .split_first()
                    .filter(|(program, _)| !program.is_empty())
                    .ok_or_else(|| BuildError::Invalid("expected a development command".into()))?;
                let excluded = exclude_dirs_file(exclude_dirs)?;
                if !needs_bash {
                    let mut command = Command::new(program);
                    command.args(args);
                    command
                } else {
                    files.push(("argv", argv_file(argv)?));
                    files.push(("exclude_dirs", excluded));
                    files.push(("bash_env", bash_env_file(&mut env)));
                    let mut command = Command::new(self.bash);
                    command
                        .args([
                            "--noprofile",
                            "--norc",
                            "-c",
                            LOOKUP_THEN_EXEC,
                            "mise-develop",
                        ])
                        .arg(runtime);
                    command
                }
            }
            (
                DevShellProgram::Command(argv) | DevShellProgram::CommandExcluding { argv, .. },
                Some(hook),
            ) => {
                let exclude_dirs: &[PathBuf] = match &program {
                    DevShellProgram::CommandExcluding { exclude_dirs, .. } => exclude_dirs,
                    _ => &[],
                };
                if argv.first().is_none_or(|program| program.is_empty()) {
                    return Err(BuildError::Invalid("expected a development command".into()));
                }
                let args = argv_file(argv)?;
                let excluded = exclude_dirs_file(exclude_dirs)?;
                files.push(("hook", hook.as_bytes().to_vec()));
                files.push(("above", self.above_file()?));
                files.push(("functions", self.functions.as_bytes().to_vec()));
                files.push(("argv", args));
                files.push(("exclude_dirs", excluded));
                let record = if self.record { "record" } else { "" };
                files.push(("bash_env", bash_env_file(&mut env)));
                let mut command = Command::new(self.bash);
                command
                    .args([
                        "--noprofile",
                        "--norc",
                        "-c",
                        HOOK_THEN_EXEC,
                        "mise-develop",
                    ])
                    .arg(runtime)
                    .arg(record);
                command
            }
            (DevShellProgram::Bash, hook) => {
                let mut rc = String::new();
                rc.push_str(self.functions);
                rc.push_str(RC_START);
                if let Some(hook) = hook {
                    files.push(("hook", hook.as_bytes().to_vec()));
                    files.push(("above", self.above_file()?));
                    rc.push_str(if self.record {
                        "\nmise_dev_record=record\n"
                    } else {
                        "\nmise_dev_record=\n"
                    });
                    rc.push_str(RC_HOOK);
                }
                rc.push_str(RC_END);
                files.push(("rc", rc.into_bytes()));
                let mut command = Command::new(self.bash);
                command.arg("--rcfile").arg(runtime.join("rc")).arg("-i");
                command
            }
        };
        write_files(runtime, &files)?;
        command.env_clear().envs(env);
        Ok(command)
    }

    /// The values set again after the hook, as `name=value` records.
    fn above_file(&self) -> Result<Vec<u8>, BuildError> {
        let mut above = Vec::new();
        for (name, value) in self.above {
            let name = name
                .to_str()
                .filter(|name| is_identifier(name))
                .ok_or_else(|| BuildError::Invalid(format!("invalid variable name {name:?}")))?;
            let value = value.as_encoded_bytes();
            if value.contains(&0) {
                return Err(BuildError::Invalid(format!("{name} contains NUL")));
            }
            // An empty prefix would make `PATH` start with `:`, the working
            // directory. Bash's own option variables are never passed on, so
            // they are never set again either.
            if (name == "PATH" && value.is_empty()) || NOT_RESTORED.contains(&name) {
                continue;
            }
            above.extend_from_slice(name.as_bytes());
            above.push(b'=');
            above.extend_from_slice(value);
            above.push(0);
        }
        above.push(0);
        Ok(above)
    }

    /// After a session with [Self::record] has run its hook, read what the
    /// hook exported compared with the exports it started with, before
    /// [Self::above] was set again. Returns `None` if the hook never finished, for example
    /// because it ended the session, or the record was not completely
    /// written. Values are compared as bytes, so an unchanged value need
    /// not be UTF-8; a changed one that is not is reported in
    /// [HookExports::dropped].
    pub fn recorded_exports(&self) -> Result<Option<HookExports>, BuildError> {
        check_runtime(self.runtime)?;
        match fs::symlink_metadata(self.runtime.join("complete")) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let read = |file: &str| -> Result<Vec<(String, OsString)>, BuildError> {
            let malformed = || BuildError::Invalid("malformed shell hook record".into());
            let path = self.runtime.join(file);
            // The inherited umask applies to the baseline, and the hook's
            // to the record written after it, so make the file readable
            // first.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            let bytes = fs::read(&path)?;
            let (records, functions) = raw_records(&bytes)?;
            if functions.is_some() {
                return Err(malformed());
            }
            records
                .into_iter()
                .map(|(name, value)| {
                    let name = std::str::from_utf8(name).map_err(|_| malformed())?;
                    // Only the sandbox's capture reports a file it could not
                    // read as a value.
                    let value = value.ok_or_else(malformed)?;
                    Ok((name.to_owned(), OsString::from_vec(value.to_vec())))
                })
                .collect()
        };
        let after = read("exports")?;
        let mut before: BTreeMap<OsString, OsString> = read("exports0")?
            .into_iter()
            .map(|(name, value)| (name.into(), value))
            .collect();
        if !before.contains_key(OsStr::new("PATH")) && after.iter().any(|(name, _)| name == "PATH")
        {
            let path0 = self.runtime.join("path0");
            fs::set_permissions(&path0, fs::Permissions::from_mode(0o600))?;
            let path0 = fs::read(path0)?;
            before.insert("PATH".into(), OsString::from_vec(path0));
        }
        Ok(Some(diff(&before, after)))
    }
}

/// Variables Bash or the launcher change on their own, never the hook.
/// `SHELLOPTS` and `BASHOPTS` are rewritten by Bash to its current options.
const BASH_MANAGED: [&str; 7] = [
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "shellHook",
    "SHELLOPTS",
    "BASHOPTS",
];

fn diff(before: &BTreeMap<OsString, OsString>, after: Vec<(String, OsString)>) -> HookExports {
    let mut exports = HookExports::default();
    let after: BTreeMap<_, _> = after
        .into_iter()
        .filter(|(name, _)| !name.starts_with(RESERVED))
        .collect();
    let old = |name: &str| before.get(OsStr::new(name));
    for (name, value) in &after {
        if BASH_MANAGED.contains(&name.as_str()) || old(name) == Some(value) {
            continue;
        }
        // Host identity and private directories are never replayed, but a
        // change to them is reported. So is a changed value that is not
        // UTF-8, which cannot be kept as data, and one too long for a later
        // command to start with.
        let value = match value.to_str() {
            Some(value)
                if !SANDBOX_ONLY.contains(&name.as_str())
                    && !too_long(name.as_bytes(), value.as_bytes()) =>
            {
                value
            }
            _ => {
                exports.dropped.push(name.clone());
                continue;
            }
        };
        if name == "PATH" {
            let change = match old("PATH") {
                None => path_change(None, value),
                Some(old) => old.to_str().and_then(|old| path_change(Some(old), value)),
            };
            match change {
                Some((prepend, remove)) => {
                    exports.path_prepend = (!prepend.is_empty()).then(|| prepend.join(":"));
                    exports.path_remove = (!remove.is_empty()).then(|| remove.join(":"));
                }
                None => exports.dropped.push(name.clone()),
            }
            continue;
        }
        exports.variables.insert(name.clone(), value.to_owned());
    }
    // Bash imports only exported scalars with identifier names, so only
    // their absence means the hook removed them.
    for name in before.keys() {
        if let Some(name) = name.to_str()
            && is_identifier(name)
            && !after.contains_key(name)
            && !BASH_MANAGED.contains(&name)
            && !name.starts_with(RESERVED)
        {
            if name == "PATH" || SANDBOX_ONLY.contains(&name) {
                exports.dropped.push(name.to_owned());
            } else {
                exports.removed.push(name.to_owned());
            }
        }
    }
    exports
}

/// Express a hook's `PATH` change as entries it prepended and entries it
/// removed, or `None` when it reordered or appended entries, or added or
/// removed an empty entry, which means the working directory and cannot be
/// replayed. A `PATH` that is set but empty is one empty entry; only an
/// absent one has none.
fn path_change<'a>(
    before: Option<&'a str>,
    after: &'a str,
) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
    let before: Vec<&str> = before
        .map(|value| value.split(':').collect())
        .unwrap_or_default();
    let after: Vec<&str> = after.split(':').collect();
    // Sets for membership, so a long PATH replaced by another costs linear
    // time; the vectors keep the order.
    let present: HashSet<&str> = after.iter().copied().collect();
    let mut removed = HashSet::new();
    let mut remove = Vec::new();
    for entry in &before {
        if !present.contains(entry) && removed.insert(*entry) {
            remove.push(*entry);
        }
    }
    let kept: Vec<&str> = before
        .into_iter()
        .filter(|entry| !removed.contains(entry))
        .collect();
    let prefix = after.len().checked_sub(kept.len())?;
    let prepend = &after[..prefix];
    (after[prefix..] == kept[..] && !prepend.contains(&"") && !removed.contains(""))
        .then(|| (prepend.to_vec(), remove))
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn strip_trailing_slashes(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    &path[..end]
}

fn validate_exclude_dirs(exclude_dirs: &[PathBuf]) -> Result<(), BuildError> {
    for dir in exclude_dirs {
        let bytes = dir.as_os_str().as_bytes();
        if bytes.is_empty() {
            return Err(BuildError::Invalid(
                "excluded PATH directory must not be empty".into(),
            ));
        }
        if bytes.contains(&0) {
            return Err(BuildError::Invalid(format!("{dir:?} contains NUL")));
        }
    }
    Ok(())
}

fn argv_file(argv: &[OsString]) -> Result<Vec<u8>, BuildError> {
    let mut args = argv.len().to_string().into_bytes();
    args.push(0);
    for arg in argv {
        if arg.as_bytes().contains(&0) {
            return Err(BuildError::Invalid(format!("{arg:?} contains NUL")));
        }
        args.extend_from_slice(arg.as_bytes());
        args.push(0);
    }
    Ok(args)
}

fn bash_env_file(env: &mut BTreeMap<OsString, OsString>) -> Vec<u8> {
    let mut bash_env = Vec::new();
    if let Some(value) = env.remove(OsStr::new("BASH_ENV")) {
        bash_env.extend_from_slice(b"BASH_ENV=");
        bash_env.extend_from_slice(value.as_bytes());
        bash_env.push(0);
    }
    bash_env.push(0);
    bash_env
}

/// Serialize excluded PATH directories as `<count>\0<dir1>\0...`, with
/// trailing slashes stripped (preserving `/`).
fn exclude_dirs_file(exclude_dirs: &[PathBuf]) -> Result<Vec<u8>, BuildError> {
    validate_exclude_dirs(exclude_dirs)?;
    let mut out = exclude_dirs.len().to_string().into_bytes();
    out.push(0);
    for dir in exclude_dirs {
        let normalized = strip_trailing_slashes(dir.as_os_str().as_bytes());
        out.extend_from_slice(normalized);
        out.push(0);
    }
    Ok(out)
}

/// The launcher writes and reads its files by path, and Bash opens them by
/// path too, so every directory on the way must be one no other user can
/// change: the path is canonical, with no symlink to replace, and each
/// ancestor belongs to root or the user and is not writable by others
/// unless it is sticky, like `/tmp`, where others cannot replace an entry
/// they do not own.
fn check_runtime(dir: &Path) -> Result<(), BuildError> {
    use std::os::unix::fs::MetadataExt;
    let invalid = || {
        BuildError::Invalid(format!(
            "expected a canonical, private launcher directory whose \
             ancestors no other user can change: {}",
            dir.display()
        ))
    };
    let euid = rustix::process::geteuid().as_raw();
    if !dir.is_absolute() || dir.canonicalize()? != dir {
        return Err(invalid());
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 || meta.uid() != euid {
        return Err(invalid());
    }
    for ancestor in dir.ancestors().skip(1) {
        let meta = ancestor.symlink_metadata()?;
        let mode = meta.permissions().mode();
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != euid)
            || (mode & 0o022 != 0 && mode & 0o1000 == 0)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Write each file in `dir`, each one created only if absent. A failure
/// removes the files this call created, the one it failed to fill included,
/// so the directory is as it was for a retry. A file it could not create
/// belongs to someone else, such as a launch preparing the same directory
/// at the same time, and is left alone.
fn write_files(dir: &Path, files: &[(&str, Vec<u8>)]) -> io::Result<()> {
    let mut created = Vec::new();
    for (name, bytes) in files {
        let path = dir.join(name);
        let written = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut file| {
                created.push(path);
                file.write_all(bytes)?;
                file.set_permissions(fs::Permissions::from_mode(0o400))
            });
        if let Err(err) = written {
            for path in &created {
                let _ = fs::remove_file(path);
            }
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::process::Stdio;

    struct Fixture {
        _temp: tempfile::TempDir,
        runtime: std::path::PathBuf,
        env: BTreeMap<OsString, OsString>,
        above: BTreeMap<OsString, OsString>,
        function_names: Vec<String>,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        // A umask such as 002 leaves it group-writable, which the
        // launcher refuses for an ancestor.
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        // macOS's temporary directory is under the `/var` symlink.
        let runtime = temp.path().canonicalize().unwrap().join("run");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        let env = BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("KEEP".into(), "same".into()),
            ("GONE".into(), "x".into()),
        ]);
        Fixture {
            _temp: temp,
            runtime,
            env,
            above: BTreeMap::new(),
            function_names: vec!["greet".into()],
        }
    }

    fn launch<'a>(fixture: &'a Fixture, hook: Option<&'a str>, record: bool) -> DevShellLaunch<'a> {
        DevShellLaunch {
            env: &fixture.env,
            bash: Path::new("/bin/bash"),
            hook,
            functions: "greet () \n{ \n    echo \"hello $1\"\n}\n",
            function_names: &fixture.function_names,
            above: &fixture.above,
            record,
            runtime: &fixture.runtime,
        }
    }

    /// `command` in a new session, without a controlling terminal. An
    /// interactive Bash given a pipe opens the terminal the tests run
    /// under for job control, and in a background process group of it, as
    /// nextest runs each test on a CI pseudo-terminal, Bash stops there
    /// until it is brought to the foreground, which never happens. The
    /// crate forbids the `unsafe` a `setsid` before `exec` needs, so a
    /// helper calls it: util-linux `setsid`, or Perl where there is none,
    /// as on macOS.
    fn detached(launcher: Command) -> Command {
        let mut command = match ["/usr/bin/setsid", "/bin/setsid"]
            .into_iter()
            .find(|path| Path::new(path).exists())
        {
            Some(setsid) => {
                let mut command = Command::new(setsid);
                command.arg("-w");
                command
            }
            None => {
                let mut command = Command::new("/usr/bin/perl");
                command.args([
                    "-MPOSIX",
                    "-e",
                    r#"POSIX::setsid() >= 0 or die "setsid: $!"; exec { $ARGV[0] } @ARGV or die "exec: $!""#,
                ]);
                command
            }
        };
        command
            .arg(launcher.get_program())
            .args(launcher.get_args())
            .env_clear()
            .envs(
                launcher
                    .get_envs()
                    .filter_map(|(name, value)| Some((name, value?))),
            );
        if let Some(dir) = launcher.get_current_dir() {
            command.current_dir(dir);
        }
        command
    }

    fn argv(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_command_without_a_hook_runs_directly_in_the_given_environment() {
        let fixture = fixture();
        let args = argv(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s|%s' "$KEEP" "$1" "${HOME-unset}""#,
            "sh",
            "two words",
        ]);
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"same|two words|unset");
        assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);
        assert!(
            launch(&fixture, None, false)
                .command(DevShellProgram::Command(&[]))
                .is_err()
        );
    }

    #[test]
    fn the_hook_runs_first_and_its_exports_are_recorded_as_data() {
        let fixture = fixture();
        let hook = r#"
echo hook-ran
export FROM_HOOK="a b
c" KEEP=same PATH="/hook/bin:$PATH" PROMPT_COMMAND="touch pwned"
unset GONE
false
set -- replaced
"#;
        let args = argv(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s|%s|%s' "$FROM_HOOK" "$PATH" "$1" "${shellHook:+set}""#,
            "sh",
            "$(exit 9)",
        ]);
        let session = launch(&fixture, Some(hook), true);
        let output = session
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "hook-ran\na b\nc|/hook/bin:/usr/bin:/bin|$(exit 9)|set"
        );
        let exports = session.recorded_exports().unwrap().unwrap();
        assert_eq!(
            exports.variables,
            BTreeMap::from([
                ("FROM_HOOK".to_owned(), "a b\nc".to_owned()),
                ("PROMPT_COMMAND".to_owned(), "touch pwned".to_owned()),
            ])
        );
        // Replayed as data, the prompt command is left out and reported.
        assert_eq!(exports.code_bearing(), ["PROMPT_COMMAND"]);
        let data = exports.data_variables(jdix_core::EnvPolicy::Denylist);
        assert_eq!(
            data.variables,
            BTreeMap::from([("FROM_HOOK".to_owned(), "a b\nc".to_owned())])
        );
        assert_eq!(data.dropped, ["PROMPT_COMMAND"]);
        assert_eq!(exports.path_prepend.as_deref(), Some("/hook/bin"));
        assert_eq!(exports.removed, ["GONE"]);
        assert!(exports.dropped.is_empty(), "{exports:?}");
        // Files stay private to the launcher, and are never reused.
        let mode = fs::metadata(fixture.runtime.join("hook"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o400);
        assert!(session.command(DevShellProgram::Command(&args)).is_err());
    }

    #[test]
    fn a_hook_can_end_the_session_and_then_nothing_is_recorded() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", "echo command-ran"]);
        for (hook, code) in [("exit 0", 0), ("exit 42", 42), ("set -e; false", 1)] {
            let fixture = self::fixture();
            let session = launch(&fixture, Some(hook), true);
            let output = session
                .command(DevShellProgram::Command(&args))
                .unwrap()
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{hook}");
            assert!(output.stdout.is_empty(), "{hook}");
            assert_eq!(session.recorded_exports().unwrap(), None, "{hook}");
        }
        drop(fixture);
    }

    #[test]
    fn a_hook_file_that_cannot_be_opened_ends_the_session() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", "exit 0"]);
        let session = launch(&fixture, Some("export FROM_HOOK=1"), true);
        let mut command = session.command(DevShellProgram::Command(&args)).unwrap();
        // Prepared, then gone before Bash opens it.
        fs::remove_file(fixture.runtime.join("hook")).unwrap();
        let status = command.status().unwrap();
        assert_eq!(status.code(), Some(125));
        assert_eq!(session.recorded_exports().unwrap(), None);
    }

    #[test]
    fn path_changes_are_recorded_as_prepends_and_removals() {
        let mut fixture = fixture();
        fixture
            .env
            .insert("PATH".into(), "/proj/bin:/path-not-set:/usr/bin".into());
        let args = argv(&["/bin/sh", "-c", ":"]);
        let record = |hook| {
            let fixture = &fixture;
            let session = launch(fixture, Some(hook), true);
            session
                .command(DevShellProgram::Command(&args))
                .unwrap()
                .status()
                .unwrap();
            let exports = session.recorded_exports().unwrap().unwrap();
            fs::remove_dir_all(&fixture.runtime).unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&fixture.runtime)
                .unwrap();
            exports
        };
        // numtide's devshell removes stdenv's placeholder, then prepends.
        let exports = record(r#"PATH=/ds/bin:${PATH//\/path-not-set:/}"#);
        assert_eq!(exports.path_prepend.as_deref(), Some("/ds/bin"));
        assert_eq!(exports.path_remove.as_deref(), Some("/path-not-set"));
        assert!(exports.dropped.is_empty());
        let exports = record("export PATH=/only");
        assert_eq!(exports.path_prepend.as_deref(), Some("/only"));
        assert_eq!(
            exports.path_remove.as_deref(),
            Some("/proj/bin:/path-not-set:/usr/bin")
        );
        // Appending or reordering is not replayed.
        for hook in ["PATH=$PATH:/late", "PATH=/usr/bin:/proj/bin:/path-not-set"] {
            let exports = record(hook);
            assert_eq!(exports.path_prepend, None, "{hook}");
            assert_eq!(exports.dropped, ["PATH"], "{hook}");
        }
    }

    #[test]
    fn the_hook_can_call_stdenv_functions_but_the_command_never_gets_them() {
        let fixture = fixture();
        let args = argv(&[
            "/bin/bash",
            "-c",
            "type greet >/dev/null 2>&1 && echo leaked; echo command-ran",
        ]);
        let output = launch(&fixture, Some("greet hook"), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "hello hook\ncommand-ran\n"
        );
    }

    #[test]
    fn layers_above_the_shell_are_set_again_after_the_hook() {
        let mut fixture = fixture();
        fixture
            .env
            .insert("PATH".into(), "/proj/bin:/usr/bin".into());
        fixture.env.insert("GOROOT".into(), "/proj/go".into());
        fixture.above = BTreeMap::from([
            ("PATH".into(), "/proj/bin".into()),
            ("GOROOT".into(), "/proj/go".into()),
            ("ODD".into(), "a b\nc$(x)".into()),
        ]);
        let args = argv(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s|%s|%s' "$PATH" "$GOROOT" "$FROM_HOOK" "$ODD""#,
        ]);
        let hook = "export PATH=/hook/bin:$PATH GOROOT=/hook/go FROM_HOOK=1";
        let session = launch(&fixture, Some(hook), true);
        let output = session
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "/proj/bin:/hook/bin:/proj/bin:/usr/bin|/proj/go|1|a b\nc$(x)"
        );
        // The record is what the hook itself exported.
        let exports = session.recorded_exports().unwrap().unwrap();
        assert_eq!(exports.variables["GOROOT"], "/hook/go");
        assert_eq!(exports.path_prepend.as_deref(), Some("/hook/bin"));
        let bad = BTreeMap::from([("A-B".into(), "x".into())]);
        let mut session = launch(&fixture, Some(":"), false);
        session.above = &bad;
        fs::remove_dir_all(&fixture.runtime).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.runtime)
            .unwrap();
        assert!(session.command(DevShellProgram::Command(&args)).is_err());
    }

    #[test]
    fn interactive_bash_loads_functions_then_runs_the_hook() {
        let fixture = fixture();
        // A `return` ends the hook, never the launcher's own steps.
        let session = launch(
            &fixture,
            Some("export FROM_HOOK=1; greet hook; return; export LATE=1"),
            true,
        );
        let mut child = session
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"greet user; echo \"$FROM_HOOK|${mise_dev_dir-unset}\"; exit 3\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "hello hook\nhello user\n1|unset\n"
        );
        let exports = session.recorded_exports().unwrap().unwrap();
        assert_eq!(exports.variables["FROM_HOOK"], "1");
        assert!(!exports.variables.contains_key("LATE"));
    }

    fn run_recorded(fixture: &Fixture, hook: &str) -> HookExports {
        let args = argv(&["/bin/sh", "-c", ":"]);
        let session = launch(fixture, Some(hook), true);
        let status = session
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .status()
            .unwrap();
        assert!(status.success(), "{hook}");
        session.recorded_exports().unwrap().unwrap()
    }

    #[test]
    fn inherited_errexit_and_bash_env_do_not_stop_the_hook() {
        let mut fixture = fixture();
        let rc = fixture.runtime.parent().unwrap().join("rc.sh");
        fs::write(&rc, "echo sourced; exit 7\n").unwrap();
        fixture.env.insert("SHELLOPTS".into(), "errexit".into());
        fixture.env.insert("BASH_ENV".into(), rc.clone().into());
        let args = argv(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s' "$FROM_HOOK" "$BASH_ENV""#,
        ]);
        // The hook starts without errexit or nounset: neither the false
        // command nor the unset variable ends it.
        let output = launch(&fixture, Some("false; : $UNSET; export FROM_HOOK=1"), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("1|{}", rc.display())
        );
        // Bash's rewrite of SHELLOPTS is not the hook's export, and a hook
        // that opts into errexit and nounset still gets recorded.
        let mut fixture = self::fixture();
        fixture.env.insert("SHELLOPTS".into(), "errexit".into());
        let exports = run_recorded(&fixture, "set -eu; export FROM_HOOK=1");
        assert_eq!(exports.variables.keys().collect::<Vec<_>>(), ["FROM_HOOK"]);
    }

    #[test]
    fn records_compare_with_what_the_hook_started_with() {
        // Without PATH, Bash supplies one: that is not the hook's change.
        let mut fixture = fixture();
        fixture.env.remove(OsStr::new("PATH"));
        let exports = run_recorded(&fixture, ":");
        assert_eq!(exports.path_prepend, None);
        assert!(!exports.dropped.contains(&"PATH".to_owned()));
        // Host identity is never replayed, but changing it is reported.
        let mut fixture = self::fixture();
        fixture.env.insert("HOME".into(), "/home/u".into());
        fixture.env.insert("TMPDIR".into(), "/tmp/u".into());
        fixture
            .env
            .insert("BASH_FUNC_f%%".into(), "() { :; }".into());
        fixture.env.insert("A-B".into(), "1".into());
        let exports = run_recorded(&fixture, "export HOME=/elsewhere; unset TMPDIR");
        assert!(exports.variables.is_empty(), "{exports:?}");
        assert!(exports.removed.is_empty(), "{exports:?}");
        let mut dropped = exports.dropped.clone();
        dropped.sort();
        assert_eq!(dropped, ["HOME", "TMPDIR"].map(String::from));
        let exports = run_recorded(&self::fixture(), ":");
        assert!(exports.dropped.is_empty(), "{exports:?}");
        // An empty PATH entry means the working directory: not replayed.
        let exports = run_recorded(&self::fixture(), "PATH=:$PATH");
        assert_eq!(exports.dropped, ["PATH"]);
        // Nor is an empty PATH, which is one empty entry.
        let exports = run_recorded(&self::fixture(), "PATH=");
        assert_eq!(exports.dropped, ["PATH"]);
        // Unsetting PATH cannot be replayed as a removal either.
        let exports = run_recorded(&self::fixture(), "unset PATH");
        assert_eq!(exports.dropped, ["PATH"]);
        assert!(exports.removed.is_empty(), "{exports:?}");
    }

    #[test]
    fn the_runtime_must_be_absolute_and_empty() {
        let fixture = fixture();
        let args = argv(&["true"]);
        let mut session = launch(&fixture, Some(":"), true);
        session.runtime = Path::new("run");
        assert!(session.command(DevShellProgram::Command(&args)).is_err());
        assert!(session.recorded_exports().is_err());
        // A previous session's record must not be read as this one's.
        fs::write(fixture.runtime.join("exports"), "").unwrap();
        let session = launch(&fixture, Some(":"), true);
        assert!(session.command(DevShellProgram::Command(&args)).is_err());
        // Nor may another user be able to change the way to it: a symlink,
        // or an ancestor others can write that is not sticky.
        let parent = fixture.runtime.parent().unwrap();
        let link = parent.join("link");
        std::os::unix::fs::symlink(&fixture.runtime, &link).unwrap();
        let shared = parent.join("shared");
        fs::DirBuilder::new().mode(0o700).create(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let inner = shared.join("run");
        fs::DirBuilder::new().mode(0o700).create(&inner).unwrap();
        for runtime in [&link, &inner] {
            let mut session = launch(&fixture, Some(":"), true);
            session.runtime = runtime;
            assert!(
                session.command(DevShellProgram::Command(&args)).is_err(),
                "{runtime:?}"
            );
            assert!(session.recorded_exports().is_err(), "{runtime:?}");
        }
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let mut session = launch(&fixture, None, false);
        session.runtime = &inner;
        assert!(session.command(DevShellProgram::Command(&args)).is_ok());
    }

    fn fresh(fixture: &Fixture) {
        fs::remove_dir_all(&fixture.runtime).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.runtime)
            .unwrap();
    }

    #[test]
    fn a_record_that_was_not_completely_written_is_not_read() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", ":"]);
        let session = launch(&fixture, Some("ulimit -f 0; export FROM_HOOK=1"), true);
        let status = session
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .status()
            .unwrap();
        assert!(!status.success());
        assert_eq!(session.recorded_exports().unwrap(), None);
    }

    #[test]
    fn a_hook_that_keeps_a_value_above_from_being_set_again_ends_the_session() {
        let mut fixture = fixture();
        fixture.above = BTreeMap::from([("X".into(), "caller".into())]);
        let args = argv(&["/bin/sh", "-c", "echo ran"]);
        // What the hook declared the name as never changes the value.
        let print = argv(&["/bin/sh", "-c", r#"printf %s "$X""#]);
        for hook in [
            // macOS's Bash 3.2 has no `declare -u`.
            "if ((BASH_VERSINFO[0] >= 4)); then declare -u X; else declare -i X; fi",
            "declare -i X",
            "declare -a X=(hook)",
            "shopt -s nocasematch; export X=CALLER",
        ] {
            fresh(&fixture);
            let output = launch(&fixture, Some(hook), false)
                .command(DevShellProgram::Command(&print))
                .unwrap()
                .output()
                .unwrap();
            assert_eq!(output.stdout, b"caller", "{hook}: {output:?}");
        }
        fixture.above.insert("PATH".into(), "/123".into());
        fresh(&fixture);
        let print = argv(&["/bin/sh", "-c", r#"printf %s "$PATH""#]);
        let hook = "PATH=/hook; if ((BASH_VERSINFO[0] >= 4)); then declare -u PATH; fi";
        let output = launch(&fixture, Some(hook), false)
            .command(DevShellProgram::Command(&print))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"/123:/hook", "{output:?}");
        fixture.above.remove(OsStr::new("PATH"));
        // A value that cannot be set again ends the session.
        for hook in [
            "readonly X=hook",
            "readonly mise_dev_set=",
            "readonly mise_dev_opts=",
            "readonly mise_dev_set=; ulimit -n 3",
            "readonly mise_dev_argv",
        ] {
            fresh(&fixture);
            let output = launch(&fixture, Some(hook), false)
                .command(DevShellProgram::Command(&args))
                .unwrap()
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(125), "{hook}: {output:?}");
            assert!(output.stdout.is_empty(), "{hook}: {output:?}");
        }
        // An empty PATH prefix prepends nothing, not the working directory.
        fixture.above = BTreeMap::from([("PATH".into(), "".into())]);
        fresh(&fixture);
        let args = argv(&["/bin/sh", "-c", "printf %s \"$PATH\""]);
        let output = launch(&fixture, Some("PATH=/bin"), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"/bin", "{output:?}");
        // So does a file to set again from that cannot be opened, in an
        // interactive session too.
        fixture.above = BTreeMap::from([("X".into(), "caller".into())]);
        fresh(&fixture);
        let mut child = launch(&fixture, Some("export X=hook; ulimit -n 3"), false)
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The session can end before it reads the command at all.
        match child.stdin.take().unwrap().write_all(b"echo \"X=$X\"\n") {
            Err(err) if err.kind() != io::ErrorKind::BrokenPipe => panic!("{err}"),
            _ => {}
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }

    #[test]
    fn the_hook_never_has_the_commands_arguments() {
        let fixture = fixture();
        let args = argv(&[
            "/bin/sh",
            "-c",
            r#"printf '%s|%s' "$SEEN" "$1""#,
            "sh",
            "a b",
        ]);
        let hook = r#"export SEEN="$#:${mise_dev_argv[*]-}""#;
        let output = launch(&fixture, Some(hook), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "0:|a b");
    }

    #[test]
    fn a_hook_that_does_nothing_records_nothing() {
        // Values kept out until after the hook, or reset by Bash at startup,
        // are not the hook's changes.
        let mut fixture = fixture();
        fixture.env.insert("POSIXLY_CORRECT".into(), "1".into());
        fixture.env.insert("IFS".into(), ",".into());
        let exports = run_recorded(&fixture, ":");
        assert_eq!(exports, HookExports::default());
        // A startup value with NUL is refused rather than cut short.
        let mut fixture = self::fixture();
        fixture.env.insert(
            "POSIXLY_CORRECT".into(),
            OsString::from_vec(b"a\0b".to_vec()),
        );
        let args = argv(&["true"]);
        assert!(
            launch(&fixture, Some(":"), false)
                .command(DevShellProgram::Command(&args))
                .is_err()
        );
    }

    #[test]
    fn startup_options_never_reach_bash_but_posixly_correct_is_kept() {
        let mut fixture = fixture();
        fixture.env.insert("SHELLOPTS".into(), "noexec".into());
        fixture.env.insert("BASHOPTS".into(), "nullglob".into());
        fixture.env.insert("POSIXLY_CORRECT".into(), "1".into());
        // `env`, not a shell: macOS's /bin/sh rewrites both variables.
        let args = argv(&["/usr/bin/env"]);
        let hook = "[[ $- != *n* ]] && ! shopt -q nullglob && export FROM_HOOK=1";
        let output = launch(&fixture, Some(hook), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        let env = String::from_utf8(output.stdout).unwrap();
        let env: Vec<&str> = env.lines().collect();
        assert!(env.contains(&"FROM_HOOK=1"), "{env:?}");
        assert!(env.contains(&"POSIXLY_CORRECT=1"), "{env:?}");
        assert!(
            !env.iter()
                .any(|line| line.starts_with("SHELLOPTS=") || line.starts_with("BASHOPTS=")),
            "{env:?}"
        );
        // An interactive Bash reads its rcfile, not $ENV.
        let mut fixture = self::fixture();
        fixture.env.insert("SHELLOPTS".into(), "posix".into());
        let env_file = fixture.runtime.parent().unwrap().join("env.sh");
        fs::write(&env_file, "echo from-env\n").unwrap();
        fixture.env.insert("ENV".into(), env_file.into());
        let mut child = launch(&fixture, None, false)
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"greet user; exit 0\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "hello user\n");
    }

    #[test]
    fn records_hold_only_what_the_hook_exported_as_bytes() {
        // A passAsFile path from the hook is not read as a variable.
        let fixture = fixture();
        let top = fixture
            .runtime
            .parent()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        fs::write(fixture.runtime.parent().unwrap().join(".attr-0"), "text").unwrap();
        let hook = format!("export NIX_BUILD_TOP={top} notePath={top}/.attr-0");
        let exports = run_recorded(&fixture, &hook);
        assert!(!exports.variables.contains_key("note"), "{exports:?}");
        // An unchanged value need not be UTF-8; a changed one is dropped.
        let mut fixture = self::fixture();
        fixture
            .env
            .insert("RAW".into(), OsString::from_vec(b"a\xff".to_vec()));
        fixture
            .env
            .insert("RAW2".into(), OsString::from_vec(b"b\xff".to_vec()));
        let exports = run_recorded(&fixture, "export GOOD=1 RAW2=$'c\\xff'");
        assert_eq!(exports.variables.keys().collect::<Vec<_>>(), ["GOOD"]);
        assert_eq!(exports.dropped, ["RAW2"]);
    }

    #[test]
    fn options_the_hook_sets_never_reach_the_launchers_own_work() {
        let mut fixture = fixture();
        fixture.env.insert("SECRET".into(), "s3cret".into());
        fixture.above = BTreeMap::from([("X".into(), "above-value".into())]);
        // Tracing would print every recorded export and every value set
        // again, and `set -a` would export the launcher's own variables.
        let args = argv(&["/usr/bin/env"]);
        let output = launch(&fixture, Some("set -xa; Y=hook"), true)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("s3cret"), "{stderr}");
        assert!(!stderr.contains("above-value"), "{stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.lines().any(|line| line == "Y=hook"), "{stdout}");
        assert!(!stdout.contains(RESERVED), "{stdout}");
        // An interactive session gets the options back at the end.
        fresh(&fixture);
        let mut child = launch(&fixture, Some("set -x"), true)
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"case $- in *x*) echo traced;; esac\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"traced\n", "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("s3cret"));
    }

    #[test]
    fn a_second_run_of_the_same_command_never_reads_the_first_record() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", "true"]);
        let launcher = launch(&fixture, Some("export SEEN=$((SEEN + 1))"), true);
        let mut command = launcher.command(DevShellProgram::Command(&args)).unwrap();
        assert!(command.status().unwrap().success());
        assert_eq!(command.status().unwrap().code(), Some(125));
        assert_eq!(
            launcher.recorded_exports().unwrap().unwrap().variables["SEEN"],
            "1"
        );
    }

    #[test]
    fn options_come_back_exactly_under_nocasematch() {
        let fixture = fixture();
        let mut child = launch(&fixture, Some("shopt -s nocasematch; set -E"), true)
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"shopt -oq errexit && echo errexit; shopt -q nocasematch && echo nocase\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"nocase\n", "{output:?}");
    }

    #[test]
    fn a_failed_write_removes_only_the_files_it_created() {
        let fixture = fixture();
        let dir = &fixture.runtime;
        // Another launch preparing the same directory created `b` first.
        fs::write(dir.join("b"), "theirs").unwrap();
        let files = [("a", b"ours".to_vec()), ("b", b"ours".to_vec())];
        let err = write_files(dir, &files).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!dir.join("a").exists());
        assert_eq!(fs::read(dir.join("b")).unwrap(), b"theirs");
    }

    #[test]
    fn the_baseline_is_read_under_any_inherited_umask() {
        let mut fixture = fixture();
        // Without an exported `PATH` before the hook, its baseline is `path0`.
        fixture.env.remove(OsStr::new("PATH"));
        let args = argv(&["/bin/sh", "-c", ":"]);
        let session = launch(&fixture, Some("export PATH=/hook:$PATH FROM_HOOK=1"), true);
        let launcher = session.command(DevShellProgram::Command(&args)).unwrap();
        // Start the launcher's command under the umask, with its environment.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#"umask 0477; exec "$0" "$@""#])
            .arg(launcher.get_program())
            .args(launcher.get_args())
            .env_clear()
            .envs(
                launcher
                    .get_envs()
                    .filter_map(|(name, value)| Some((name, value?))),
            );
        assert!(command.status().unwrap().success());
        let exports = session.recorded_exports().unwrap().unwrap();
        assert_eq!(exports.variables["FROM_HOOK"], "1");
        assert_eq!(exports.path_prepend.as_deref(), Some("/hook"));
    }

    #[test]
    fn an_empty_path_from_the_hook_is_kept_after_the_prefix() {
        let mut fixture = fixture();
        fixture.above = BTreeMap::from([("PATH".into(), "/123".into())]);
        let args = argv(&["/bin/sh", "-c", "printf %s \"$PATH\""]);
        let output = launch(&fixture, Some("PATH="), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"/123:", "{output:?}");
    }

    #[test]
    fn an_inherited_export_of_a_captured_function_is_not_passed_on() {
        let mut fixture = fixture();
        fixture
            .env
            .insert("BASH_FUNC_greet%%".into(), "() {  echo caller\n}".into());
        fixture
            .env
            .insert("BASH_FUNC_other%%".into(), "() {  echo other\n}".into());
        let args = argv(&[
            "/bin/bash",
            "-c",
            "type greet >/dev/null 2>&1 && echo greet; other",
        ]);
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"other\n", "{output:?}");
    }

    #[test]
    fn a_refused_launch_leaves_the_runtime_empty() {
        let mut fixture = fixture();
        fixture.above = BTreeMap::from([("not a name".into(), "x".into())]);
        let args = argv(&["/bin/sh", "-c", "true"]);
        for program in [DevShellProgram::Command(&args), DevShellProgram::Bash] {
            assert!(launch(&fixture, Some(":"), true).command(program).is_err());
            assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);
        }
        assert!(
            launch(&fixture, Some(":"), true)
                .command(DevShellProgram::Command(&[OsString::new()]))
                .is_err()
        );
        assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn a_hooks_traps_and_functions_stay_out_of_its_record() {
        // Traps that print, inherited everywhere, and a `continue` that
        // prints instead of skipping the exported array.
        let recorded = fixture();
        let exports = run_recorded(
            &recorded,
            "trap 'builtin printf JUNK' DEBUG ERR RETURN; set -ET\n\
             continue() { builtin printf JUNK; }\n\
             declare -ax ARR=(a b); export FROM_HOOK=1",
        );
        assert_eq!(exports.variables["FROM_HOOK"], "1");
        assert!(!exports.variables.contains_key("ARR"), "{exports:?}");
        // An interactive session keeps the hook's trap and options.
        let fixture = fixture();
        let launcher = launch(&fixture, Some("trap ': mark' DEBUG; set -ET"), true);
        let mut child = launcher
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"trap -p DEBUG; echo \"$-\"\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout.clone()).unwrap();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("trap -- ': mark' DEBUG"), "{output:?}");
        let flags = lines.next().unwrap();
        assert!(flags.contains('E') && flags.contains('T'), "{output:?}");
        assert!(launcher.recorded_exports().unwrap().is_some());
    }

    #[test]
    fn a_hooks_umask_and_match_survive_recording() {
        // A umask without owner read would leave the record unreadable.
        let fixture = fixture();
        let exports = run_recorded(&fixture, "umask 0477; export FROM_HOOK=1");
        assert_eq!(exports.variables["FROM_HOOK"], "1");
        // Listing the exports never replaces the hook's `BASH_REMATCH`, and
        // the session keeps the hook's umask.
        fresh(&fixture);
        let launcher = launch(&fixture, Some("umask 0477; [[ abc =~ (abc) ]]"), true);
        let mut child = launcher
            .command(DevShellProgram::Bash)
            .map(detached)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo \"${BASH_REMATCH[1]} $(umask)\"\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.stdout, b"abc 0477\n", "{output:?}");
        assert!(launcher.recorded_exports().unwrap().is_some());
    }

    #[test]
    fn a_nul_anywhere_in_the_environment_is_refused_before_writing() {
        let args = argv(&["/bin/sh", "-c", "true"]);
        for name in ["OTHER", "BASH_ENV"] {
            let mut fixture = fixture();
            fixture
                .env
                .insert(name.into(), OsString::from_vec(b"a\0b".to_vec()));
            for (hook, program) in [
                (Some(":"), DevShellProgram::Command(&args)),
                (Some(":"), DevShellProgram::Bash),
                (None, DevShellProgram::Command(&args)),
            ] {
                assert!(launch(&fixture, hook, true).command(program).is_err());
                assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn a_changed_export_too_long_to_launch_with_is_dropped_on_linux() {
        let before = BTreeMap::new();
        let big = "x".repeat(128 * 1024 - 5);
        let exports = diff(&before, vec![("BIG".into(), big.clone().into())]);
        assert_eq!(exports.variables["BIG"], big);
        let exports = diff(&before, vec![("BIG".into(), format!("{big}x").into())]);
        if cfg!(target_os = "linux") {
            assert!(exports.variables.is_empty());
            assert_eq!(exports.dropped, ["BIG"]);
        } else {
            assert!(exports.dropped.is_empty());
        }
    }

    #[test]
    fn heredoc_function_line_does_not_drop_inherited_export() {
        let mut fixture = fixture();
        fixture
            .env
            .insert("BASH_FUNC_greet%%".into(), "() {  echo caller\n}".into());
        fixture
            .env
            .insert("BASH_FUNC_fake%%".into(), "() {  echo inherited\n}".into());
        let functions = "greet () \n{ \n    cat <<'EOF'\nfake () \nEOF\n}\n";
        let args = argv(&[
            "/bin/bash",
            "-c",
            "type greet >/dev/null 2>&1 && echo greet; fake",
        ]);
        let launcher = DevShellLaunch {
            functions,
            ..launch(&fixture, Some(":"), false)
        };
        let output = launcher
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"inherited\n", "{output:?}");
    }

    #[test]
    fn bash_options_in_above_and_bash_env_stay_out_of_the_way() {
        let mut fixture = fixture();
        fixture.env.insert("SHELLOPTS".into(), "errexit".into());
        fixture
            .env
            .insert("BASH_ENV".into(), "/nonexistent-bash-env".into());
        fixture.above = BTreeMap::from([
            ("SHELLOPTS".into(), "errexit".into()),
            ("X".into(), "above".into()),
        ]);
        let args = argv(&["/bin/sh", "-c", r#"printf '%s|%s' "$X" "$BASH_ENV""#]);
        let command = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::Command(&args))
            .unwrap();
        // `BASH_ENV` goes through a private file, never an argument.
        assert!(
            !command
                .get_args()
                .any(|arg| arg.to_string_lossy().contains("bash-env")),
            "{command:?}"
        );
        let mut command = command;
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"above|/nonexistent-bash-env");
    }

    #[test]
    fn a_launcher_file_cut_short_stops_the_session() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", "true"]);
        for (file, keep) in [("above", 0), ("restore", 0), ("argv", 2)] {
            fresh(&fixture);
            let mut fixture_env = fixture.env.clone();
            fixture_env.insert("POSIXLY_CORRECT".into(), "1".into());
            let above = BTreeMap::from([("X".into(), "above".into())]);
            let launcher = DevShellLaunch {
                env: &fixture_env,
                above: &above,
                ..launch(&fixture, Some(":"), false)
            };
            let mut command = launcher.command(DevShellProgram::Command(&args)).unwrap();
            // Drop the end marker, or the last argument.
            let path = fixture.runtime.join(file);
            let mut bytes = fs::read(&path).unwrap();
            bytes.truncate(bytes.len() - 1 - keep);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert_eq!(command.status().unwrap().code(), Some(125), "{file}");
        }
    }

    #[test]
    fn the_reserved_prefix_is_refused() {
        let mut fixture = fixture();
        fixture.env.insert("mise_dev_dir".into(), "x".into());
        let args = argv(&["true"]);
        assert!(
            launch(&fixture, None, false)
                .command(DevShellProgram::Command(&args))
                .is_err()
        );
    }

    #[test]
    fn the_runtime_directory_must_be_private() {
        let fixture = fixture();
        fs::set_permissions(&fixture.runtime, fs::Permissions::from_mode(0o755)).unwrap();
        let args = argv(&["true"]);
        assert!(
            launch(&fixture, None, false)
                .command(DevShellProgram::Command(&args))
                .is_err()
        );
    }

    fn write_script(dir: &Path, name: &str, label: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s|%s|%s' '{label}' \"$1\" \"$PATH\"\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn post_hook_lookup_skips_excluded_dirs_and_preserves_child_path() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let wrapper = root.join("wrapper");
        let shims = root.join("shims");
        let hook_bin = root.join("hook-bin");
        let real = root.join("real");
        write_script(&wrapper, "mytool", "wrapper");
        write_script(&shims, "mytool", "shims");
        write_script(&hook_bin, "mytool", "hook");
        write_script(&real, "mytool", "real");

        let base_path = format!(
            "{}:{}:{}:/usr/bin:/bin",
            wrapper.display(),
            shims.display(),
            real.display()
        );
        fixture.env.insert("PATH".into(), base_path.clone().into());
        let args = argv(&["mytool", "arg1"]);
        let exclude = vec![wrapper.clone(), shims.clone()];

        // Hook leaves PATH alone: skips wrapper and shims, runs real, child keeps full PATH.
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("real|arg1|{base_path}")
        );

        // Hook prepends hook_bin: lookup picks hook_bin after the hook runs.
        fresh(&fixture);
        let hook = format!("export PATH=\"{}:$PATH\"", hook_bin.display());
        let output = launch(&fixture, Some(&hook), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("hook|arg1|{}:{base_path}", hook_bin.display())
        );

        // `above` re-prepends wrapper ahead of hook_bin: wrapper is still skipped.
        fresh(&fixture);
        fixture
            .above
            .insert("PATH".into(), wrapper.clone().into_os_string());
        let output = launch(&fixture, Some(&hook), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "hook|arg1|{}:{}:{base_path}",
                wrapper.display(),
                hook_bin.display()
            )
        );
    }

    #[test]
    fn post_hook_lookup_handles_trailing_slashes_symlinks_and_special_chars() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims with spaces * [1]");
        let shims_link = root.join("shims-link");
        let real = root.join("real dir (2)");
        write_script(&shims, "mytool", "shims");
        std::os::unix::fs::symlink(&shims, &shims_link).unwrap();
        write_script(&real, "mytool", "real");

        let path = format!(
            "{}///:{}/:{}:/usr/bin:/bin",
            shims.display(),
            shims_link.display(),
            real.display()
        );
        fixture.env.insert("PATH".into(), path.clone().into());
        let args = argv(&["mytool", "ok"]);
        // Pass shims with trailing slash; symlink and multiple trailing slashes still match.
        let exclude = vec![PathBuf::from(format!("{}/", shims.display()))];
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("real|ok|{path}")
        );
    }

    #[test]
    fn post_hook_lookup_skips_path_search_for_commands_with_slash() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims");
        let shim_tool = write_script(&shims, "mytool", "shims");
        fixture.env.insert(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", shims.display()).into(),
        );
        let args = vec![shim_tool.into_os_string(), OsString::from("direct")];
        let exclude = vec![shims];
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("shims|direct|")
        );
    }

    #[test]
    fn post_hook_lookup_reports_not_found_and_skips_non_executables_and_dirs() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims");
        let dir_clash = root.join("dir-clash");
        let noexec_dir = root.join("noexec-dir");
        let real = root.join("real");
        write_script(&shims, "mytool", "shims");
        fs::create_dir_all(dir_clash.join("mytool")).unwrap();
        fs::create_dir_all(&noexec_dir).unwrap();
        fs::write(noexec_dir.join("mytool"), "#!/bin/sh\necho noexec\n").unwrap();
        fs::set_permissions(noexec_dir.join("mytool"), fs::Permissions::from_mode(0o644)).unwrap();
        write_script(&real, "mytool", "real");

        let args = argv(&["mytool", "v"]);
        let exclude = vec![shims.clone()];

        // Only in excluded dir -> exit 127 with command not found.
        fixture
            .env
            .insert("PATH".into(), shims.clone().into_os_string());
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("mytool") && stderr.contains("command not found"),
            "{stderr}"
        );

        // Hook unsets PATH -> exit 127, even when `./mytool` exists in cwd.
        fresh(&fixture);
        let output = launch(&fixture, Some("unset PATH"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .current_dir(&real)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127), "{output:?}");

        // Skips directory and non-executable file, finds executable later on PATH.
        fresh(&fixture);
        fixture.env.insert(
            "PATH".into(),
            format!(
                "{}:{}:{}:{}:/usr/bin:/bin",
                shims.display(),
                dir_clash.display(),
                noexec_dir.display(),
                real.display()
            )
            .into(),
        );
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("real|v|")
        );

        // Non-executable file with no later executable -> exit 126 (Permission denied).
        fresh(&fixture);
        fixture.env.insert(
            "PATH".into(),
            format!("{}:{}", shims.display(), noexec_dir.display()).into(),
        );
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(126), "{output:?}");
    }

    #[test]
    fn post_hook_lookup_handles_empty_path_entries_and_hook_interference() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims");
        let cwd_ok = root.join("cwd-ok");
        let real = root.join("real");
        write_script(&shims, "mytool", "shims");
        write_script(&cwd_ok, "mytool", "cwd");
        write_script(&real, "mytool", "real");

        let args = argv(&["mytool", "x"]);
        let exclude = vec![shims.clone()];

        // Empty PATH entry means `.`: when cwd is an excluded dir, it is skipped.
        fixture.env.insert(
            "PATH".into(),
            format!(":{}:/usr/bin:/bin", real.display()).into(),
        );
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .current_dir(&shims)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("real|x|")
        );

        // When cwd is NOT excluded, empty PATH entry resolves `./mytool`.
        fresh(&fixture);
        let output = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .current_dir(&cwd_ok)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("cwd|x|")
        );

        // Hook redefining `continue`/`break` and enabling `nocasematch` cannot break lookup.
        fresh(&fixture);
        fixture.env.insert(
            "PATH".into(),
            format!("{}:{}:/usr/bin:/bin", shims.display(), real.display()).into(),
        );
        let hook = "continue() { echo bad; }; break() { echo bad; }; shopt -s nocasematch";
        let output = launch(&fixture, Some(hook), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("real|x|")
        );

        // Hook making a lookup variable readonly ends the session with 125.
        fresh(&fixture);
        let output = launch(&fixture, Some("readonly mise_dev_exclude="), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(125), "{output:?}");
    }

    #[test]
    fn exclude_dirs_validation_truncation_and_no_hook_path() {
        let mut fixture = fixture();
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims");
        let real = root.join("real");
        write_script(&shims, "mytool", "shims");
        write_script(&real, "mytool", "real");
        let args = argv(&["mytool", "a"]);

        // Empty or NUL excluded dir is refused before writing any files.
        for bad in [
            vec![PathBuf::new()],
            vec![PathBuf::from(OsString::from_vec(b"/tmp/a\0b".to_vec()))],
        ] {
            assert!(
                launch(&fixture, Some(":"), false)
                    .command(DevShellProgram::CommandExcluding {
                        argv: &args,
                        exclude_dirs: &bad,
                    })
                    .is_err()
            );
            assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);
        }

        // Truncated exclude_dirs file exits 125 rather than running unfiltered.
        let exclude = vec![shims.clone()];
        let mut cmd = launch(&fixture, Some(":"), false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap();
        let ex_path = fixture.runtime.join("exclude_dirs");
        let mut bytes = fs::read(&ex_path).unwrap();
        bytes.truncate(bytes.len() - 2);
        fs::set_permissions(&ex_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&ex_path, &bytes).unwrap();
        assert_eq!(cmd.status().unwrap().code(), Some(125));

        // Without a hook, CommandExcluding resolves on PATH skipping excluded dirs.
        fresh(&fixture);
        let path = format!("{}:{}:/usr/bin:/bin", shims.display(), real.display());
        fixture.env.insert("PATH".into(), path.clone().into());
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("real|a|{path}")
        );

        // Without a hook, relative PATH entries and relative exclude_dirs are
        // evaluated in the session's `current_dir`, not the launcher process's cwd.
        fresh(&fixture);
        let session = root.join("session");
        write_script(&session.join("rel-shims"), "mytool", "rel-shims");
        write_script(&session.join("rel-real"), "mytool", "rel-real");
        fixture
            .env
            .insert("PATH".into(), "rel-shims:rel-real:/usr/bin:/bin".into());
        let rel_exclude = vec![PathBuf::from("rel-shims")];
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &rel_exclude,
            })
            .unwrap()
            .current_dir(&session)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "rel-real|a|rel-shims:rel-real:/usr/bin:/bin"
        );

        // Without a hook, a command with `/` still runs directly without writing runtime files.
        fresh(&fixture);
        let direct = vec![real.join("mytool").into_os_string(), OsString::from("dir")];
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::CommandExcluding {
                argv: &direct,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with("real|dir|")
        );
        assert_eq!(fixture.runtime.read_dir().unwrap().count(), 0);

        // Without a hook, missing command when only in excluded dir exits 127.
        fresh(&fixture);
        fixture.env.insert("PATH".into(), shims.into_os_string());
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude,
            })
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127), "{output:?}");
    }

    #[test]
    fn missing_path_uses_default_search_path_without_exporting_path() {
        let mut fixture = fixture();
        fixture.env.remove(OsStr::new("PATH"));
        let root = fixture.runtime.parent().unwrap().to_path_buf();
        let shims = root.join("shims");
        fs::create_dir_all(&shims).unwrap();
        let exclude = vec![shims];
        // `env`, not a shell: `/bin/sh` supplies its own non-exported `PATH`.
        let args = argv(&["env"]);

        // Both with and without a hook, absent PATH still finds `env` on the
        // system default search path while leaving `PATH` unset in the child.
        for hook in [None, Some(":")] {
            fresh(&fixture);
            let output = launch(&fixture, hook, false)
                .command(DevShellProgram::CommandExcluding {
                    argv: &args,
                    exclude_dirs: &exclude,
                })
                .unwrap()
                .output()
                .unwrap();
            assert!(output.status.success(), "{hook:?}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<&str> = stdout.lines().collect();
            assert!(lines.contains(&"KEEP=same"), "{hook:?}: {lines:?}");
            assert!(
                !lines.iter().any(|line| line.starts_with("PATH=")),
                "{hook:?}: {lines:?}"
            );
        }

        // Excluding the system bin dirs makes `env` not found (exit 127).
        fresh(&fixture);
        let exclude_sys = vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")];
        let output = launch(&fixture, None, false)
            .command(DevShellProgram::CommandExcluding {
                argv: &args,
                exclude_dirs: &exclude_sys,
            })
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127), "{output:?}");
    }
}
