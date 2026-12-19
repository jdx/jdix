//! The environment a development shell's stdenv setup leaves behind,
//! captured once in the sandbox and kept as data.

use crate::BuildError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::process::Output;

/// List every exported scalar variable on stdout as `E<name>\0<value>\0`
/// records, using only Bash builtins. Bash values cannot contain NUL. Names
/// start with a letter or underscore, so these 53 prefixes enumerate them
/// all without `eval`. Names starting with [RESERVED] are the scripts' own
/// and are dropped when parsed.
///
/// With `pass_as_file`, for setup in the sandbox only: a `passAsFile`
/// attribute `name` reaches setup as `namePath`, a file in the private build
/// directory. The list also has the file's contents as `name`, unless setup
/// exported that name itself, and `namePath` is dropped like every other
/// private path. A hook on the host never gets this: its record holds only
/// what it exported.
macro_rules! list_exports {
    () => {
        concat!(list_exports!(@start), list_exports!(@end))
    };
    (pass_as_file) => {
        concat!(
            list_exports!(@start),
            list_exports!(@pass_as_file),
            list_exports!(@end)
        )
    };
    (@start) => {
        r#"
# Exports of the list's own names are listed first, so that they are
# reported as dropped, using positional parameters rather than a variable
# setup or a hook could have set. `declare -p` describes a nameref itself,
# not the variable it names.
builtin set -- mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value
while (( $# )); do
    if [[ $(builtin declare -p "$1" 2>/dev/null) =~ ^declare\ -[a-zA-Z]*x ]]; then
        builtin printf 'E%s\0\0' "$1" || builtin exit 125
    fi
    builtin shift
done
# Setup or a hook cannot make the list's own variables read-only: the loop
# would then skip variables, or all of them, and report an empty list.
# They are unset here directly: a check in a subshell with its own
# redirection passes when no descriptor is left for it. `unset -n` clears a
# nameref itself rather than the variable it names, and leaves an ordinary
# variable for `unset -v`; Bash before 4.3 has no namerefs.
if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403 )); then
    builtin unset -n mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value &&
        builtin unset -v mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value
else
    builtin unset mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value
fi || {
    builtin printf 'setup made a mise_dev_ variable read-only\n' >&2
    builtin exit 125
}
for mise_dev_name in \
    "${!A@}" "${!B@}" "${!C@}" "${!D@}" "${!E@}" "${!F@}" "${!G@}" "${!H@}" \
    "${!I@}" "${!J@}" "${!K@}" "${!L@}" "${!M@}" "${!N@}" "${!O@}" "${!P@}" \
    "${!Q@}" "${!R@}" "${!S@}" "${!T@}" "${!U@}" "${!V@}" "${!W@}" "${!X@}" \
    "${!Y@}" "${!Z@}" "${!a@}" "${!b@}" "${!c@}" "${!d@}" "${!e@}" "${!f@}" \
    "${!g@}" "${!h@}" "${!i@}" "${!j@}" "${!k@}" "${!l@}" "${!m@}" "${!n@}" \
    "${!o@}" "${!p@}" "${!q@}" "${!r@}" "${!s@}" "${!t@}" "${!u@}" "${!v@}" \
    "${!w@}" "${!x@}" "${!y@}" "${!z@}" "${!_@}"; do
    # Bash 4.4 reports attributes directly. Older Bash, such as macOS's
    # /bin/bash, needs one declare per variable.
    # A nameref is not in the environment, only what it names, and
    # `${!name@a}` reports the attributes of the variable it names. `test`,
    # not `[[`, because Bash 3.2 rejects `-R` while parsing.
    if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )); then
        ! builtin test -R "$mise_dev_name" || continue
        mise_dev_attrs=${!mise_dev_name@a}
    else
        mise_dev_attrs=$(builtin declare -p "$mise_dev_name" 2>/dev/null)
        # The loop just listed this name, so no attributes means the
        # command substitution failed, for example with no descriptor left.
        [[ -n $mise_dev_attrs ]] || builtin exit 125
        mise_dev_attrs=${mise_dev_attrs#declare -}
        mise_dev_attrs=${mise_dev_attrs%% *}
    fi
    [[ $mise_dev_attrs == *x* && $mise_dev_attrs != *[aAn]* ]] || continue
    builtin printf 'E%s\0%s\0' "$mise_dev_name" "${!mise_dev_name}" || builtin exit 125
"#
    };
    (@pass_as_file) => {
        r#"
    if [[ $mise_dev_name == ?*Path && -n ${NIX_BUILD_TOP-} &&
        ${!mise_dev_name} == "$NIX_BUILD_TOP"/.attr-* && -f ${!mise_dev_name} ]]; then
        # Setup's own export of the attribute wins; an unexported shell
        # variable of that name does not reach the environment.
        mise_dev_base=${mise_dev_name%Path}
        if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )); then
            mise_dev_attrs=${!mise_dev_base@a}
        else
            mise_dev_attrs=$(builtin declare -p "$mise_dev_base" 2>/dev/null)
            mise_dev_attrs=${mise_dev_attrs#declare -}
            mise_dev_attrs=${mise_dev_attrs%% *}
        fi
        [[ $mise_dev_attrs != *x* ]] || continue
        # A file that cannot be opened or read fails the capture. `read`
        # returns 1 both at the end of a file without a NUL and on a read
        # error, which it reports only on stderr: anything written there
        # fails the capture rather than truncating the value. It returns 0
        # only when it stops at a NUL, which no variable can hold, so the
        # value is reported as dropped rather than cut short.
        mise_dev_value=
        mise_dev_attrs=whole
        { IFS= builtin read -r -d '' mise_dev_value && mise_dev_attrs=nul; builtin true; } \
            < "${!mise_dev_name}" 2> "$NIX_BUILD_TOP/.mise-dev-read" || builtin exit 125
        [[ ! -s $NIX_BUILD_TOP/.mise-dev-read ]] || builtin exit 125
        if [[ $mise_dev_attrs == nul ]]; then
            builtin printf 'D%s\0' "$mise_dev_base" || builtin exit 125
        else
            builtin printf 'E%s\0%s\0' "$mise_dev_base" "$mise_dev_value" || builtin exit 125
        fi
    fi
"#
    };
    (@end) => {
        r#"
done
builtin unset mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value
"#
    };
}
pub(super) use list_exports;

/// Run after setup instead of a command: list the exported variables, then
/// the shell functions after an `F`, NUL-terminated.
pub(super) const CAPTURE: &str = concat!(
    "\ntrap - EXIT\nset +eux\n",
    list_exports!(pass_as_file),
    r#"
builtin printf 'F' || exit 125
builtin declare -f || exit 125
builtin printf '\0' || exit 125
exit 0
"#
);

/// Host identity, the sandbox's private directories and setup's own
/// control variables. None of them describes the shell's inputs.
pub(super) const SANDBOX_ONLY: [&str; 21] = [
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "TZ",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TEMPDIR",
    "NIX_BUILD_TOP",
    "NIX_LOG_FD",
    "IN_NIX_SHELL",
    "shellHook",
    "_",
    // The shell's own outputs only exist in the sandbox's build directory.
    "out",
    "outputs",
    "builder",
];

/// The prefix of the capture and launcher scripts' own variables. A captured
/// variable with this prefix may hold the script's value, so it is dropped.
pub(super) const RESERVED: &str = "mise_dev_";

/// Linux refuses to start a program when one environment entry,
/// `name=value` and its terminating NUL, is longer than this
/// (`MAX_ARG_STRLEN`). Setup's shell can hold such a variable, typically a
/// large `passAsFile` attribute, but no command launched with it could
/// start, so it is dropped.
const ENTRY_LIMIT: usize = 128 * 1024;

/// stdenv points TLS at a file that does not exist, so a pure build cannot
/// reach the network by accident. That must not leak into a host shell.
const NO_CERT_FILE: &str = "/no-cert-file.crt";

/// The environment that stdenv setup produced for a development shell, as
/// data. It never contains code that runs by itself: [Self::functions] is
/// Bash source to load only into an interactive Bash on request, and
/// [Self::hook] is the derivation's `shellHook`, to run only when asked.
///
/// Variables are the exported scalar variables after setup, minus host
/// identity, the sandbox's private directories and the shell's own outputs.
/// Store paths appear as the sandbox saw them: the original store paths on
/// Linux, the reused relocated inputs on macOS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DevShellEnv {
    pub variables: BTreeMap<String, String>,
    pub functions: String,
    pub hook: Option<String>,
    /// Variables left out because they name the sandbox's private build
    /// directory or are setup's control variables. Callers may report them.
    pub dropped: Vec<String>,
}

/// Variables split for a consumer that applies them as data only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DataVariables {
    /// What the policy allows.
    pub variables: BTreeMap<String, String>,
    /// Names left out, for the caller to report: code-bearing ones (see
    /// [mise_pkg_core::is_code_bearing]) and any an allowlist omits.
    pub dropped: Vec<String>,
}

impl DataVariables {
    pub(super) fn split(
        variables: &BTreeMap<String, String>,
        policy: mise_pkg_core::EnvPolicy<'_>,
    ) -> Self {
        let mut data = Self::default();
        for (name, value) in variables {
            if policy.allows(name) {
                data.variables.insert(name.clone(), value.clone());
            } else {
                data.dropped.push(name.clone());
            }
        }
        data
    }
}

impl DevShellEnv {
    /// The names among [Self::variables] that carry code: applying them
    /// makes the host run code the shell chose without running the shell's
    /// hook (see [mise_pkg_core::is_code_bearing]).
    pub fn code_bearing(&self) -> Vec<&str> {
        self.variables
            .keys()
            .map(String::as_str)
            .filter(|name| mise_pkg_core::is_code_bearing(name))
            .collect()
    }

    /// The variables a consumer that applies the shell as data may use:
    /// activation, `mise shell`, `mise env`, or a command that does not run
    /// the hook. Only an explicit, trusted run of the hook applies all of
    /// [Self::variables] and [Self::functions]. Functions are never data.
    pub fn data_variables(&self, policy: mise_pkg_core::EnvPolicy<'_>) -> DataVariables {
        DataVariables::split(&self.variables, policy)
    }

    /// Identify this capture, for cache keys and change detection.
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"mise-pkg-dev-shell-env-v1\0");
        // serde_json writes the maps in their sorted order.
        hasher.update(serde_json::to_vec(self).expect("serializable capture"));
        hasher.finalize().into()
    }

    /// Parse the output of [CAPTURE]. `private` is the sandbox's build
    /// directory as the shell saw it: a value naming it is dropped.
    pub(super) fn parse(
        output: Output,
        hook: Option<&str>,
        private: &str,
    ) -> Result<Self, BuildError> {
        if !output.status.success() {
            // Setup's output is the user's own project; keep only its end.
            let tail = String::from_utf8_lossy(&output.stderr);
            let tail = tail
                .char_indices()
                .rev()
                .nth(4095)
                .map_or(&*tail, |(at, _)| &tail[at..]);
            return Err(BuildError::Invalid(format!(
                "development shell setup failed ({}): {}",
                output.status,
                tail.trim_end()
            )));
        }
        let (records, functions) = split(&output.stdout)?;
        let mut variables = BTreeMap::new();
        let mut dropped = Vec::new();
        for (name, value) in records {
            // A file's contents that no variable can hold.
            let Some(value) = value else {
                if !dropped.contains(&name) {
                    dropped.push(name);
                }
                continue;
            };
            let sandbox_only = SANDBOX_ONLY.contains(&name.as_str())
                || name.starts_with(RESERVED)
                || (matches!(name.as_str(), "SSL_CERT_FILE" | "NIX_SSL_CERT_FILE")
                    && value == NO_CERT_FILE)
                || mentions(&value, private)
                || name.len() + value.len() + 2 > ENTRY_LIMIT;
            if sandbox_only {
                if !dropped.contains(&name) {
                    dropped.push(name);
                }
            } else {
                variables.insert(name, value);
            }
        }
        Ok(Self {
            variables,
            functions,
            hook: hook.map(str::to_owned),
            dropped,
        })
    }
}

/// A variable and its value, or no value for `passAsFile` contents that
/// hold a NUL.
type Record = (String, Option<String>);

fn split(stdout: &[u8]) -> Result<(Vec<Record>, String), BuildError> {
    match records(stdout)? {
        (records, Some(functions)) => Ok((records, functions)),
        (_, None) => Err(malformed()),
    }
}

fn malformed() -> BuildError {
    BuildError::Invalid("malformed development shell capture".into())
}

fn text(bytes: &[u8]) -> Result<String, BuildError> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| BuildError::Unsupported("non-UTF-8 development shell environment".into()))
}

/// Exported variables in order, and the functions if the stream has them.
/// A variable has no value when its `passAsFile` contents hold a NUL.
pub(super) type Records = (Vec<Record>, Option<String>);

/// Parse `E` and `D` records up to the end, or up to an `F` and its
/// NUL-terminated functions.
pub(super) fn records(stdout: &[u8]) -> Result<Records, BuildError> {
    let (raw, functions) = raw_records(stdout)?;
    let records = raw
        .into_iter()
        .map(|(name, value)| Ok((text(name)?, value.map(text).transpose()?)))
        .collect::<Result<_, BuildError>>()?;
    Ok((records, functions.map(text).transpose()?))
}

/// [records] as bytes, for a listing whose values need not be UTF-8.
pub(super) type RawRecords<'a> = (Vec<(&'a [u8], Option<&'a [u8]>)>, Option<&'a [u8]>);

/// Split a listing into its records and the functions, if any, without
/// decoding them.
pub(super) fn raw_records(stdout: &[u8]) -> Result<RawRecords<'_>, BuildError> {
    let mut records = Vec::new();
    let mut rest = stdout;
    loop {
        match rest.split_first() {
            Some((b'E', tail)) => {
                let mut fields = tail.splitn(3, |&b| b == 0);
                let name = fields.next().ok_or_else(malformed)?;
                let value = fields.next().ok_or_else(malformed)?;
                rest = fields.next().ok_or_else(malformed)?;
                records.push((name, Some(value)));
            }
            Some((b'D', tail)) => {
                let mut fields = tail.splitn(2, |&b| b == 0);
                let name = fields.next().ok_or_else(malformed)?;
                rest = fields.next().ok_or_else(malformed)?;
                records.push((name, None));
            }
            Some((b'F', tail)) => {
                let functions = tail.strip_suffix(b"\0").ok_or_else(malformed)?;
                if functions.contains(&0) {
                    return Err(malformed());
                }
                return Ok((records, Some(functions)));
            }
            None => return Ok((records, None)),
            _ => return Err(malformed()),
        }
    }
}

/// Whether a value names `private` as a path, alone or in a list. Tokens
/// are split on list and flag separators, quotes around them are ignored,
/// and so is a leading compiler flag such as `-I` before an absolute path.
/// Absolute paths compare after repeated slashes and `.` components are
/// removed, so `//build/lib` and `/./build` still name `/build`.
fn mentions(value: &str, private: &str) -> bool {
    let lexical = |path: String| -> String {
        if !path.starts_with('/') {
            return path;
        }
        let mut out = String::new();
        for part in path
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
        {
            out.push('/');
            out.push_str(part);
        }
        if out.is_empty() { "/".to_owned() } else { out }
    };
    let unquote = |token: &str| token.trim_matches(['"', '\'']).to_owned();
    value
        .split([':', ';', ',', '=', ' ', '\t', '\n'])
        .map(|token| {
            let token = unquote(token);
            let flag = token
                .strip_prefix('-')
                .map(|rest| unquote(rest.trim_start_matches(|c: char| c.is_ascii_alphabetic())));
            lexical(match flag {
                Some(path) if path.starts_with('/') => path,
                _ => token,
            })
        })
        .any(|token| {
            token
                .strip_prefix(private)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn output(stdout: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(0),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn an_entry_too_long_to_launch_with_is_dropped() {
        let entry = |value_len: usize| {
            let mut out = b"EBIG\0".to_vec();
            out.resize(out.len() + value_len, b'x');
            out.extend_from_slice(b"\0F\0");
            DevShellEnv::parse(output(&out), None, "/build").unwrap()
        };
        // `BIG=` plus the value plus the NUL, at the limit and one past it.
        let env = entry(ENTRY_LIMIT - 5);
        assert_eq!(env.variables["BIG"].len(), ENTRY_LIMIT - 5);
        let env = entry(ENTRY_LIMIT - 4);
        assert!(env.variables.is_empty());
        assert_eq!(env.dropped, ["BIG"]);
    }

    #[test]
    fn parses_variables_and_functions_and_drops_sandbox_values() {
        let stdout = b"EPATH\0/nix/store/a-tool/bin:/nix/store/b/bin\0\
            EHOME\0/build\0\
            Eout\0/build/out\0\
            ESSL_CERT_FILE\0/no-cert-file.crt\0\
            ENIX_SSL_CERT_FILE\0/etc/ssl/certs/ca.pem\0\
            ENIX_CFLAGS_COMPILE\0 -isystem /nix/store/c/include\0\
            ELEAK\0-I/build/include\0\
            EMULTI\0line one\nline two=x\0\
            EEMPTY\0\0\
            Fgenphase () \n{ \n    echo hi\n}\n\0";
        let env = DevShellEnv::parse(output(stdout), Some("echo hook"), "/build").unwrap();
        assert_eq!(
            env.variables.keys().collect::<Vec<_>>(),
            [
                "EMPTY",
                "MULTI",
                "NIX_CFLAGS_COMPILE",
                "NIX_SSL_CERT_FILE",
                "PATH"
            ]
        );
        assert_eq!(env.variables["MULTI"], "line one\nline two=x");
        assert_eq!(env.variables["EMPTY"], "");
        assert_eq!(env.dropped, ["HOME", "out", "SSL_CERT_FILE", "LEAK"]);
        assert!(env.functions.starts_with("genphase ()"));
        assert_eq!(env.hook.as_deref(), Some("echo hook"));
        let again = DevShellEnv::parse(output(stdout), Some("echo hook"), "/build").unwrap();
        assert_eq!(env.digest(), again.digest());
        let other = DevShellEnv::parse(output(stdout), None, "/build").unwrap();
        assert_ne!(env.digest(), other.digest());
    }

    #[test]
    fn mentions_only_whole_paths_under_the_private_directory() {
        for value in [
            "/build",
            "/build/out",
            "/a:/build/x",
            "-L/build/lib",
            "-isystem /build/include",
            "--prefix=/build/out",
            "--prefix=\"/build/out\"",
            "'/build/x' -I'/build/include'",
            "//build/lib",
            "/./build/out",
            "-I//build//include",
        ] {
            assert!(mentions(value, "/build"), "{value}");
        }
        for value in [
            "/nix/store/x-foo/build/bin",
            "/builder",
            "/build-x",
            "relative/build",
            "-I/nix/store/x/build",
            "--prefix=\"/builder\"",
            "'/build-x'",
        ] {
            assert!(!mentions(value, "/build"), "{value}");
        }
        assert!(mentions(
            "/private/tmp/m/.dabcd/b/work/out",
            "/private/tmp/m/.dabcd"
        ));
    }

    #[test]
    fn the_script_lists_pass_as_file_contents_and_drops_its_own_names() {
        // The build directory is passed as data, never as script text.
        let top = tempfile::tempdir().unwrap();
        let top = top.path();
        let top_str = top.to_str().unwrap();
        std::fs::write(top.join(".attr-0"), "a b\nc\n").unwrap();
        std::fs::write(top.join(".attr-1"), "unused").unwrap();
        std::fs::write(top.join(".attr-2"), "from file").unwrap();
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\" \
             keptPath=\"$1/.attr-1\" kept=own mise_dev_name=theirs \
             mise_dev_attrs=theirs PLAIN=1 localPath=\"$1/.attr-2\"\n\
             local=unexported\n{CAPTURE}"
        );
        let output = run_capture(&setup, top_str);
        let env = DevShellEnv::parse(output, None, top_str).unwrap();
        assert_eq!(env.variables["text"], "a b\nc\n");
        assert_eq!(env.variables["kept"], "own");
        assert_eq!(env.variables["PLAIN"], "1");
        assert_eq!(env.variables["local"], "from file");
        for name in ["textPath", "keptPath", "mise_dev_name", "mise_dev_attrs"] {
            assert!(env.dropped.contains(&name.to_owned()), "{name}");
            assert!(!env.variables.contains_key(name), "{name}");
        }
        // Contents with a NUL, even ones setup rewrote, are dropped rather
        // than cut at the NUL.
        std::fs::write(top.join(".attr-3"), b"before\0after").unwrap();
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\" binPath=\"$1/.attr-3\" textPath=\"$1/.attr-0\"\n\
             printf 'x\\0' >> \"$textPath\"\nexport PLAIN=1\n{CAPTURE}"
        );
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).unwrap();
        assert_eq!(env.variables["PLAIN"], "1");
        for name in ["bin", "text", "binPath", "textPath"] {
            assert!(env.dropped.contains(&name.to_owned()), "{name}: {env:?}");
            assert!(!env.variables.contains_key(name), "{name}");
        }
    }

    fn run_capture(setup: &str, top: &str) -> std::process::Output {
        std::process::Command::new("/bin/bash")
            .args(["--noprofile", "--norc", "-c", setup, "bash", top])
            .env_clear()
            .output()
            .unwrap()
    }

    #[test]
    fn a_reserved_nameref_and_tracing_leave_the_capture_intact() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        std::fs::write(top.path().join(".attr-0"), "text").unwrap();
        // Clearing the script's names never unsets what a nameref names
        // (Bash 4.3 has namerefs), and setup's traces are not read errors.
        let setup = format!(
            "export PLAIN=original NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\n\
             if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403)); then \
             declare -nx mise_dev_value=PLAIN; fi\nset -x\n{CAPTURE}"
        );
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).unwrap();
        assert_eq!(env.variables["PLAIN"], "original");
        assert_eq!(env.variables["text"], "text");
        // Setup's own declarations of the script's names are cleared, not
        // only namerefs: an integer `mise_dev_attrs` would hide every
        // variable's attributes.
        let setup = format!("export X=one\ndeclare -ix mise_dev_attrs=1\n{CAPTURE}");
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).unwrap();
        assert_eq!(env.variables["X"], "one");
        // A nameref is not an exported variable of its own.
        let setup = format!("export X=one\ndeclare -n R=X 2>/dev/null\n{CAPTURE}");
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).unwrap();
        assert_eq!(env.variables["X"], "one");
        assert!(!env.variables.contains_key("R"), "{env:?}");
    }

    #[test]
    fn a_read_only_reserved_variable_or_an_unreadable_file_fails_the_capture() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        for prefix in [
            "readonly mise_dev_name=theirs",
            "export mise_dev_attrs=theirs; readonly mise_dev_attrs",
            "declare -rx mise_dev_value=theirs",
        ] {
            let setup = format!("export PLAIN=1\n{prefix}\n{CAPTURE}");
            let error = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str)
                .unwrap_err()
                .to_string();
            assert!(error.contains("read-only"), "{prefix}: {error}");
        }
        // A read-only reserved variable when no descriptor is left either.
        let setup = format!("export PLAIN=1\nreadonly mise_dev_name=x\nulimit -n 3\n{CAPTURE}");
        assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).is_err());
        // A passAsFile file that opens but cannot be read.
        #[cfg(target_os = "linux")]
        {
            let link = top.path().join(".attr-1");
            std::os::unix::fs::symlink("/proc/self/mem", &link).unwrap();
            let setup = format!("export NIX_BUILD_TOP=\"$1\" memPath=\"$1/.attr-1\"\n{CAPTURE}");
            assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).is_err());
        }
        // A passAsFile file that cannot be opened: no descriptor is left.
        std::fs::write(top.path().join(".attr-0"), "text").unwrap();
        let setup =
            format!("export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\nulimit -n 3\n{CAPTURE}");
        assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str).is_err());
    }

    #[test]
    fn data_consumers_drop_code_bearing_variables() {
        let env = DevShellEnv {
            variables: [
                ("PATH", "/s/bin"),
                ("GOROOT", "/s/go"),
                ("BASH_ENV", "/s/evil.sh"),
                ("LD_PRELOAD", "/s/lib.so"),
                ("NODE_OPTIONS", "--require /s/x.js"),
                ("BASH_FUNC_f%%", "() { :; }"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
            functions: "genericBuild () { :; }".into(),
            hook: None,
            dropped: vec![],
        };
        assert_eq!(
            env.code_bearing(),
            ["BASH_ENV", "BASH_FUNC_f%%", "LD_PRELOAD", "NODE_OPTIONS"]
        );
        let data = env.data_variables(mise_pkg_core::EnvPolicy::Denylist);
        assert_eq!(
            data.variables.keys().collect::<Vec<_>>(),
            ["GOROOT", "PATH"]
        );
        assert_eq!(data.dropped, env.code_bearing());
        let data = env.data_variables(mise_pkg_core::EnvPolicy::Allowlist(&["PATH", "LD_PRELOAD"]));
        assert_eq!(data.variables.keys().collect::<Vec<_>>(), ["PATH"]);
        assert_eq!(data.dropped.len(), 5);
        // Trusted consumers still have everything.
        assert_eq!(env.variables.len(), 6);
    }

    #[test]
    fn rejects_malformed_or_failed_captures() {
        for stdout in [
            &b""[..],
            b"Ename\0value",
            b"Ename\0value\0",
            b"X\0",
            b"Ffunctions",
            b"Fa\0b\0",
        ] {
            assert!(
                DevShellEnv::parse(output(stdout), None, "/build").is_err(),
                "{stdout:?}"
            );
        }
        assert!(matches!(
            DevShellEnv::parse(output(b"Ebad\0\xff\0F\0"), None, "/build"),
            Err(BuildError::Unsupported(_))
        ));
        let failed = Output {
            status: ExitStatus::from_raw(3 << 8),
            stdout: Vec::new(),
            stderr: b"setup: missing input\n".to_vec(),
        };
        let message = DevShellEnv::parse(failed, None, "/build")
            .unwrap_err()
            .to_string();
        assert!(message.contains("setup: missing input"), "{message}");
    }
}
