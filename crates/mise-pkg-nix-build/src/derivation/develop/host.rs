//! Start a development session on the host, outside any sandbox, from a
//! captured environment: a command, the user's shell, or an interactive
//! Bash with stdenv's functions. The shell hook runs only when asked.

use super::capture::{SANDBOX_ONLY, list_exports, records};
use crate::BuildError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

/// Run the hook, optionally record what it exported, then replace Bash with
/// the command. `$1` is the hook file and `$2` the record file or empty.
/// Like `nix develop`, a hook may end the session, even with status 0, and
/// an ordinary false command does not abort unless the hook opts in.
const HOOK_THEN_EXEC: &str = concat!(
    r#"
readonly mise_dev_hook_file="$1" mise_dev_record="$2"
shift 2
readonly -a mise_dev_argv=("$@")
set --
IFS= builtin read -r -d '' shellHook < "$mise_dev_hook_file"
export shellHook
builtin eval -- "$shellHook"
if [[ -n $mise_dev_record ]]; then
    {
"#,
    list_exports!(),
    r#"
    } > "$mise_dev_record" || exit 125
fi
exec -- "${mise_dev_argv[@]}"
"#
);

/// The start of an interactive Bash rcfile. The hook and record files sit
/// next to it, so no path is written into shell source.
const RC_HOOK: &str = r#"
mise_dev_dir=${BASH_SOURCE[0]%/*}
IFS= builtin read -r -d '' shellHook < "$mise_dev_dir/hook"
export shellHook
builtin eval -- "$shellHook"
"#;

const RC_RECORD: &str = concat!(
    r#"
{
"#,
    list_exports!(),
    r#"
} > "$mise_dev_dir/exports"
"#
);

const RC_END: &str = r#"
unset mise_dev_dir
"#;

/// What to start after the environment and optional hook.
pub enum DevShellProgram<'a> {
    /// An executable and its arguments, such as the user's `$SHELL` or one
    /// command. Without a hook it is started directly, without Bash.
    Command(&'a [OsString]),
    /// An interactive Bash whose rcfile loads stdenv's functions (the
    /// captured [super::DevShellEnv::functions]) and then runs the hook.
    /// The user's own `~/.bashrc` is not read, as with `nix develop`.
    Bash { functions: &'a str },
}

/// A development session on the host, with no sandbox: it gets the
/// caller's terminal, network, files and credentials. The caller trusts the
/// hook and the captured functions as code, composes the complete
/// environment, and sets the working directory on the returned command.
pub struct DevShellLaunch<'a> {
    /// The complete environment of the session. Nothing else is inherited.
    pub env: &'a BTreeMap<OsString, OsString>,
    /// The Bash that runs the hook and, for [DevShellProgram::Bash], the
    /// session.
    pub bash: &'a Path,
    /// The shell hook to run first, or `None` to skip it.
    pub hook: Option<&'a str>,
    /// Record what the hook exported, for [Self::recorded_exports].
    pub record: bool,
    /// An empty, private (0700), user-owned directory for the launcher's
    /// files. Keep it until the session exits, then remove it.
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
    /// Variables the hook changed in ways that cannot be replayed: it
    /// removed them, or changed `PATH` other than by prepending.
    pub dropped: Vec<String>,
}

impl HookExports {
    /// The names among [Self::variables] that carry code (see
    /// [mise_pkg_core::is_code_bearing]).
    pub fn code_bearing(&self) -> Vec<&str> {
        self.variables
            .keys()
            .map(String::as_str)
            .filter(|name| mise_pkg_core::is_code_bearing(name))
            .collect()
    }

    /// What a later consumer may replay as data. A recorded hook export
    /// that carries code is applied only by running the hook again,
    /// explicitly, never from the record.
    pub fn data_variables(&self, policy: mise_pkg_core::EnvPolicy<'_>) -> super::DataVariables {
        super::DataVariables::split(&self.variables, policy)
    }
}

impl DevShellLaunch<'_> {
    /// Build the command. Files it needs are written to [Self::runtime].
    pub fn command(&self, program: DevShellProgram<'_>) -> Result<Command, BuildError> {
        check_runtime(self.runtime)?;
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
            (DevShellProgram::Command(argv), Some(hook)) => {
                if argv.first().is_none_or(|program| program.is_empty()) {
                    return Err(BuildError::Invalid("expected a development command".into()));
                }
                let hook_file = self.runtime.join("hook");
                write_private(&hook_file, hook.as_bytes())?;
                let record = if self.record {
                    self.runtime.join("exports").into_os_string()
                } else {
                    OsString::new()
                };
                let mut command = Command::new(self.bash);
                command
                    .args([
                        "--noprofile",
                        "--norc",
                        "-c",
                        HOOK_THEN_EXEC,
                        "mise-develop",
                    ])
                    .arg(hook_file)
                    .arg(record)
                    .args(*argv);
                command
            }
            (DevShellProgram::Bash { functions }, hook) => {
                let mut rc = String::new();
                rc.push_str(functions);
                if let Some(hook) = hook {
                    write_private(&self.runtime.join("hook"), hook.as_bytes())?;
                    rc.push_str(RC_HOOK);
                    if self.record {
                        rc.push_str(RC_RECORD);
                    }
                    rc.push_str(RC_END);
                }
                let rcfile = self.runtime.join("rc");
                write_private(&rcfile, rc.as_bytes())?;
                let mut command = Command::new(self.bash);
                command.arg("--rcfile").arg(rcfile).arg("-i");
                command
            }
        };
        command.env_clear().envs(self.env);
        Ok(command)
    }

    /// After a session with [Self::record] has run its hook, read what the
    /// hook exported compared to [Self::env]. Returns `None` if the hook
    /// never finished, for example because it ended the session.
    pub fn recorded_exports(&self) -> Result<Option<HookExports>, BuildError> {
        let bytes = match fs::read(self.runtime.join("exports")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let (after, functions) = records(&bytes)?;
        if functions.is_some() {
            return Err(BuildError::Invalid("malformed shell hook record".into()));
        }
        Ok(Some(diff(self.env, after)))
    }
}

fn diff(before: &BTreeMap<OsString, OsString>, after: Vec<(String, String)>) -> HookExports {
    let mut exports = HookExports::default();
    let after: BTreeMap<_, _> = after.into_iter().collect();
    let old = |name: &str| before.get(OsStr::new(name)).and_then(|v| v.to_str());
    for (name, value) in &after {
        if SANDBOX_ONLY.contains(&name.as_str()) || old(name) == Some(value.as_str()) {
            continue;
        }
        if name == "PATH" {
            let prefix = match old("PATH") {
                Some("") | None => Some(value.as_str()),
                Some(previous) => value
                    .strip_suffix(previous)
                    .and_then(|prefix| prefix.strip_suffix(':')),
            };
            match prefix {
                Some(prefix) if !prefix.is_empty() => {
                    exports.path_prepend = Some(prefix.to_owned());
                }
                _ => exports.dropped.push(name.clone()),
            }
            continue;
        }
        exports.variables.insert(name.clone(), value.clone());
    }
    for name in before.keys() {
        if let Some(name) = name.to_str()
            && !after.contains_key(name)
            && !SANDBOX_ONLY.contains(&name)
        {
            exports.dropped.push(name.to_owned());
        }
    }
    exports
}

fn check_runtime(dir: &Path) -> Result<(), BuildError> {
    use std::os::unix::fs::MetadataExt;
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir()
        || meta.permissions().mode() & 0o777 != 0o700
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(BuildError::Invalid(format!(
            "expected a private launcher directory: {}",
            dir.display()
        )));
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(0o400))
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
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("run");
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
        }
    }

    fn launch<'a>(fixture: &'a Fixture, hook: Option<&'a str>, record: bool) -> DevShellLaunch<'a> {
        DevShellLaunch {
            env: &fixture.env,
            bash: Path::new("/bin/bash"),
            hook,
            record,
            runtime: &fixture.runtime,
        }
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
        let data = exports.data_variables(mise_pkg_core::EnvPolicy::Denylist);
        assert_eq!(
            data.variables,
            BTreeMap::from([("FROM_HOOK".to_owned(), "a b\nc".to_owned())])
        );
        assert_eq!(data.dropped, ["PROMPT_COMMAND"]);
        assert_eq!(exports.path_prepend.as_deref(), Some("/hook/bin"));
        assert_eq!(exports.dropped, ["GONE"]);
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
    fn a_path_change_other_than_a_prepend_is_not_replayed() {
        let fixture = fixture();
        let args = argv(&["/bin/sh", "-c", ":"]);
        let session = launch(&fixture, Some("export PATH=/only"), true);
        session
            .command(DevShellProgram::Command(&args))
            .unwrap()
            .status()
            .unwrap();
        let exports = session.recorded_exports().unwrap().unwrap();
        assert_eq!(exports.path_prepend, None);
        assert!(exports.dropped.contains(&"PATH".to_owned()));
    }

    #[test]
    fn interactive_bash_loads_functions_then_runs_the_hook() {
        let fixture = fixture();
        let session = launch(&fixture, Some("export FROM_HOOK=1; greet hook"), true);
        let mut child = session
            .command(DevShellProgram::Bash {
                functions: "greet () \n{ \n    echo \"hello $1\"\n}\n",
            })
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
}
