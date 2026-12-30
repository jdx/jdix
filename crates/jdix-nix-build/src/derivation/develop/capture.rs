//! The environment a development shell's stdenv setup leaves behind,
//! captured once in the sandbox and kept as data.

use crate::{BuildError, SETUP_FAILED};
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
        concat!(
            list_exports!(@unset),
            list_exports!(@loop),
            list_exports!(@end)
        )
    };
    (pass_as_file) => {
        concat!(
            list_exports!(@unset),
            list_exports!(@read_errors),
            list_exports!(@loop),
            list_exports!(@pass_as_file),
            list_exports!(@end)
        )
    };
    (@unset) => {
        r#"
# Exports of the list's own names are listed first, so that they are
# reported as dropped, using positional parameters rather than a variable
# setup or a hook could have set. `declare -p` describes a nameref itself,
# not the variable it names. A pattern match, not `=~`, which would replace
# a hook's `BASH_REMATCH`: the attributes are the declaration's second word.
builtin set -- mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value mise_dev_read
while (( $# )); do
    builtin set -- "$(builtin declare -p "$1" 2>/dev/null)" "$@"
    builtin set -- "${1#declare -}" "${@:2}"
    if [[ ${1%% *} == *x* ]]; then
        builtin printf 'E%s\0\0' "$2" || builtin exit 125
    fi
    builtin shift 2
done
# Setup or a hook cannot make the list's own variables read-only: the loop
# would then skip variables, or all of them, and report an empty list.
# They are unset here directly: a check in a subshell with its own
# redirection passes when no descriptor is left for it. `unset -n` clears a
# nameref itself rather than the variable it names, and leaves an ordinary
# variable for `unset -v`; Bash before 4.3 has no namerefs.
if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403 )); then
    builtin unset -n mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value mise_dev_read &&
        builtin unset -v mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value mise_dev_read
else
    builtin unset mise_dev_name mise_dev_attrs mise_dev_base mise_dev_value mise_dev_read
fi || {
    builtin printf 'setup made a mise_dev_ variable read-only\n' >&2
    builtin exit 125
}
"#
    };
    (@read_errors) => {
        r#"
mise_dev_read=
"#
    };
    (@loop) => {
        r#"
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
        ! builtin test -R "$mise_dev_name" || builtin continue
        mise_dev_attrs=${!mise_dev_name@a}
    else
        mise_dev_attrs=$(builtin declare -p "$mise_dev_name" 2>/dev/null)
        # The loop just listed this name, so no attributes means the
        # command substitution failed, for example with no descriptor left.
        [[ -n $mise_dev_attrs ]] || builtin exit 125
        mise_dev_attrs=${mise_dev_attrs#declare -}
        mise_dev_attrs=${mise_dev_attrs%% *}
    fi
    [[ $mise_dev_attrs == *x* && $mise_dev_attrs != *[aAn]* ]] || builtin continue
    builtin printf 'E%s\0%s\0' "$mise_dev_name" "${!mise_dev_name}" || builtin exit 125
"#
    };
    (@pass_as_file) => {
        r#"
    if [[ $mise_dev_name == ?*Path && -n ${NIX_BUILD_TOP-} &&
        ${!mise_dev_name} == "$NIX_BUILD_TOP"/.attr-* && -f ${!mise_dev_name} ]]; then
        # Setup's own export of the attribute wins, as in the environment,
        # where an unset name, a nameref or an array never appears.
        mise_dev_base=${mise_dev_name%Path}
        if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )) &&
            builtin test -R "$mise_dev_base"; then
            mise_dev_attrs=n
        elif [[ -z ${!mise_dev_base+set} ]]; then
            mise_dev_attrs=
        elif (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )); then
            mise_dev_attrs=${!mise_dev_base@a}
        else
            mise_dev_attrs=$(builtin declare -p "$mise_dev_base" 2>/dev/null)
            # The name is set, so no attributes means the command
            # substitution failed.
            [[ -n $mise_dev_attrs ]] || builtin exit 125
            mise_dev_attrs=${mise_dev_attrs#declare -}
            mise_dev_attrs=${mise_dev_attrs%% *}
        fi
        [[ $mise_dev_attrs != *x* || $mise_dev_attrs == *[aAn]* ]] || builtin continue
        # A file that cannot be opened or read fails the capture. `read`
        # returns 1 both at the end of a file without a NUL and on a read
        # error, which it reports only on stderr: anything written there
        # fails the capture rather than truncating the value. It returns 0
        # only when it stops at a NUL, which no variable can hold, so the
        # value is reported as dropped rather than cut short.
        # A `passAsFile` read reports a read error only on stderr. From the
        # first such read on, the script prints no messages of its own, so
        # stderr becomes the file each read checks: opened once, and only
        # when a file is read, whatever `noclobber`, the umask or the
        # descriptors setup left; any message from Bash there fails the
        # capture. Only a plain `exec` keeps its redirection: `builtin exec`
        # undoes it afterwards, and after `command exec` Bash 3.2 never
        # returns from `exit`. Setup's own `exec` function would stand in the
        # way, so it is set aside and put back afterwards, and still
        # captured. A read-only one cannot be set aside: then each read
        # redirects its own stderr to the file instead, which needs a free
        # descriptor for every read and fails the capture without one.
        if [[ -z $mise_dev_read ]]; then
            mise_dev_value=
            mise_dev_read=open
            if builtin declare -F exec > /dev/null; then
                mise_dev_value=$(builtin declare -f exec) || builtin exit 125
                [[ -n $mise_dev_value ]] || builtin exit 125
                builtin unset -f exec 2> /dev/null || mise_dev_read=each
            fi
            if [[ $mise_dev_read == open ]]; then
                exec 2>| "$NIX_BUILD_TOP/.mise-dev-read" || builtin exit 125
                if [[ -n $mise_dev_value ]]; then
                    builtin eval "$mise_dev_value" || builtin exit 125
                fi
            else
                builtin true >| "$NIX_BUILD_TOP/.mise-dev-read" || builtin exit 125
            fi
        fi
        mise_dev_value=
        mise_dev_attrs=whole
        if [[ $mise_dev_read == open ]]; then
            { IFS= builtin read -r -d '' mise_dev_value && mise_dev_attrs=nul; builtin true; } \
                < "${!mise_dev_name}" || builtin exit 125
        else
            { IFS= builtin read -r -d '' mise_dev_value && mise_dev_attrs=nul; builtin true; } \
                < "${!mise_dev_name}" 2>> "$NIX_BUILD_TOP/.mise-dev-read" || builtin exit 125
        fi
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
    r#"
# Nothing setup left may write to stderr from here on: traps, tracing and
# verbose mode only describe how setup ran, never what it left behind.
builtin trap - EXIT DEBUG RETURN ERR
# Setup's aliases would replace the script's own commands, such as `exec`,
# from the next command Bash reads on. Only here: a hook's session keeps
# its aliases. Only after the traps are gone: a `DEBUG` trap runs before
# every command and could turn them back on, which Bash 3.2 then applies.
builtin shopt -u expand_aliases
builtin set +euvx
"#,
    list_exports!(pass_as_file),
    r#"
builtin printf 'N' || exit 125
builtin declare -F || exit 125
builtin printf '\0' || exit 125
builtin printf 'F' || exit 125
builtin declare -f || exit 125
builtin printf '\0' || exit 125
exit 0
"#
);

/// Host identity, the sandbox's private directories and setup's own
/// control variables. None of them describes the shell's inputs. jdix-flake
/// keeps its own lists for the script it prints, and a test there compares them.
/// `NIX_ENFORCE_PURITY` is not here: see `NO_PURITY`.
pub const SANDBOX_ONLY: [&str; 23] = [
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
    "NIX_ATTRS_JSON_FILE",
    "NIX_ATTRS_SH_FILE",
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
/// start, so it is dropped. macOS limits only the total.
const ENTRY_LIMIT: Option<usize> = if cfg!(target_os = "linux") {
    Some(128 * 1024)
} else {
    None
};

/// Whether no program could start with `name=value` in its environment.
pub(super) fn too_long(name: &[u8], value: &[u8]) -> bool {
    ENTRY_LIMIT.is_some_and(|limit| name.len() + value.len() + 2 > limit)
}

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
/// `NIX_ENFORCE_PURITY` is only there if the derivation declares it, or if
/// setup leaves another value than `1`, which is stdenv's for builds.
/// Store paths appear as the sandbox saw them: the original store paths
/// from `capture_env` on Linux, and the reused relocated inputs from
/// `capture_env_reused` on Linux and from macOS captures.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DevShellEnv {
    pub variables: BTreeMap<String, String>,
    pub functions: String,
    /// Names of the captured functions as reported by Bash (`declare -F`),
    /// rather than scanned from [Self::functions].
    pub function_names: Vec<String>,
    /// The derivation's `shellHook`. Store paths of the shell's inputs appear as in
    /// [Self::variables]: the original ones from `capture_env` on Linux, and those of the
    /// relocated inputs from the other captures, so that the hook finds them on the host.
    /// Other store paths and all other text are as in the derivation, also a hook in which
    /// a relocated path and the text after it would name another input.
    pub hook: Option<String>,
    /// Variables left out because they name the sandbox's private build
    /// directory or are setup's control variables. Callers may report them.
    /// Flags like `NIX_LDFLAGS` only lose the search paths in that directory
    /// and are not listed.
    pub dropped: Vec<String>,
}

/// Variables split for a consumer that applies them as data only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DataVariables {
    /// What the policy allows.
    pub variables: BTreeMap<String, String>,
    /// Names left out, for the caller to report: code-bearing ones (see
    /// [jdix_core::is_code_bearing]) and any an allowlist omits.
    pub dropped: Vec<String>,
}

impl DataVariables {
    pub(super) fn split(
        variables: &BTreeMap<String, String>,
        policy: jdix_core::EnvPolicy<'_>,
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
    /// hook (see [jdix_core::is_code_bearing]).
    pub fn code_bearing(&self) -> Vec<&str> {
        self.variables
            .keys()
            .map(String::as_str)
            .filter(|name| jdix_core::is_code_bearing(name))
            .collect()
    }

    /// The variables a consumer that applies the shell as data may use:
    /// activation, `mise shell`, `mise env`, or a command that does not run
    /// the hook. Only an explicit, trusted run of the hook applies all of
    /// [Self::variables] and [Self::functions]. Functions are never data.
    pub fn data_variables(&self, policy: jdix_core::EnvPolicy<'_>) -> DataVariables {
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
    /// directory as the shell saw it: a value naming it is dropped. Every
    /// name in `outputs` is dropped regardless of its value, so setup cannot
    /// reassign a declared non-`out` output variable into the host capture.
    pub(super) fn parse<'a>(
        output: Output,
        hook: Option<&str>,
        private: &str,
        outputs: impl IntoIterator<Item = &'a str>,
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
                "{SETUP_FAILED}{}): {}",
                output.status,
                tail.trim_end()
            )));
        }
        let output_names: Vec<&str> = outputs.into_iter().collect();
        let (records, function_names, functions) = split(&output.stdout)?;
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
            let value = without_private_flags(&name, value, private);
            let sandbox_only = SANDBOX_ONLY.contains(&name.as_str())
                || output_names.contains(&name.as_str())
                || name.starts_with(RESERVED)
                || (matches!(name.as_str(), "SSL_CERT_FILE" | "NIX_SSL_CERT_FILE")
                    && value == NO_CERT_FILE)
                || mentions(&value, private);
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
            function_names,
            hook: hook.map(str::to_owned),
            dropped,
        })
    }
}

/// A variable and its value, or no value when no variable could carry it:
/// `passAsFile` contents that hold a NUL, or an entry too long to launch a
/// program with, whatever its encoding.
type Record = (String, Option<String>);

fn split(stdout: &[u8]) -> Result<(Vec<Record>, Vec<String>, String), BuildError> {
    let (raw, rest) = take_exports(stdout)?;
    let tail = rest.strip_prefix(b"N").ok_or_else(malformed)?;
    let sep = tail.iter().position(|&b| b == 0).ok_or_else(malformed)?;
    let names = &tail[..sep];
    let rest = &tail[sep + 1..];
    let tail = rest.strip_prefix(b"F").ok_or_else(malformed)?;
    let functions = tail.strip_suffix(b"\0").ok_or_else(malformed)?;
    if functions.contains(&0) {
        return Err(malformed());
    }
    let records = decode_records(raw)?;
    let function_names = parse_function_names(&text(names)?)?;
    Ok((records, function_names, text(functions)?))
}

fn parse_function_names(output: &str) -> Result<Vec<String>, BuildError> {
    let mut names = Vec::new();
    for line in output.lines() {
        if line.is_empty() {
            continue;
        }
        // Each line is `declare -f<attributes> <name>`.
        let name = line
            .strip_prefix("declare -")
            .and_then(|rest| rest.split_once(' '))
            .map(|(_, name)| name)
            .filter(|name| !name.is_empty())
            .ok_or_else(malformed)?;
        names.push(name.to_owned());
    }
    Ok(names)
}

fn malformed() -> BuildError {
    BuildError::Invalid(MALFORMED.into())
}

const MALFORMED: &str = "malformed development shell capture";
const NOT_UTF8: &str = "non-UTF-8 development shell environment";

/// Whether [output::collect](super::output::collect) or [DevShellEnv::parse] raised
/// `error`, by its message: another variant or field would break callers in 1.x.
pub(crate) fn is_after_setup_started(error: &BuildError) -> bool {
    match error {
        BuildError::Invalid(text) => text.starts_with(SETUP_FAILED) || text == MALFORMED,
        BuildError::Unsupported(text) => {
            text == NOT_UTF8 || *text == super::output::too_much().to_string()
        }
        _ => false,
    }
}

fn text(bytes: &[u8]) -> Result<String, BuildError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| BuildError::Unsupported(NOT_UTF8.into()))
}

fn decode_records(raw: Vec<(&[u8], Option<&[u8]>)>) -> Result<Vec<Record>, BuildError> {
    raw.into_iter()
        .map(|(name, value)| {
            // Checked before decoding, so an entry too long to launch with
            // is dropped whatever its encoding.
            let value = value.filter(|value| !too_long(name, value));
            Ok((text(name)?, value.map(text).transpose()?))
        })
        .collect()
}

/// [raw_records] as bytes, for a listing whose values need not be UTF-8.
pub(super) type RawExport<'a> = (&'a [u8], Option<&'a [u8]>);
pub(super) type RawRecords<'a> = (Vec<RawExport<'a>>, Option<&'a [u8]>);

/// Split a listing into its records and the functions, if any, without
/// decoding them.
pub(super) fn raw_records(stdout: &[u8]) -> Result<RawRecords<'_>, BuildError> {
    let (records, rest) = take_exports(stdout)?;
    match rest.split_first() {
        Some((b'F', tail)) => {
            let functions = tail.strip_suffix(b"\0").ok_or_else(malformed)?;
            if functions.contains(&0) {
                return Err(malformed());
            }
            Ok((records, Some(functions)))
        }
        None => Ok((records, None)),
        _ => Err(malformed()),
    }
}

fn take_exports(stdout: &[u8]) -> Result<(Vec<RawExport<'_>>, &[u8]), BuildError> {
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
            _ => return Ok((records, rest)),
        }
    }
}

/// The value of a variable of compiler or linker flags without the search
/// paths under `private`. stdenv puts the shell's own output, which nothing
/// ever builds, before the paths of the inputs: `-rpath /build/out/lib
/// -L/nix/store/...-zlib/lib`. A value that names `private` in any other way
/// stays as it is, so it is dropped.
fn without_private_flags(name: &str, value: String, private: &str) -> String {
    const VARIABLES: [&str; 3] = ["NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"];
    // Each takes its directory attached or as the next word.
    const FLAGS: [&str; 6] = ["-rpath", "-L", "-I", "-isystem", "-iquote", "-idirafter"];
    // Each hands the next word to another program.
    const TAKES: [&str; 4] = ["-Xlinker", "-Xpreprocessor", "-Xassembler", "-Xclang"];
    if !VARIABLES.iter().any(|prefix| name.starts_with(prefix)) || !mentions(&value, private) {
        return value;
    }
    // Where a word with a quote ends depends on what reads it.
    if value.contains(['"', '\'', '\\']) {
        return value;
    }
    let takes_next = |word: &String| TAKES.contains(&word.as_str());
    let mut kept = Vec::new();
    let mut words = value
        .split([' ', '\t', '\n'])
        .filter(|word| !word.is_empty());
    while let Some(word) = words.next() {
        // Without the word after one of these, it would take the next one.
        let is_argument = kept.last().is_some_and(takes_next);
        if FLAGS.contains(&word) {
            let Some(directory) = words.next() else {
                kept.push(word.to_owned());
                break;
            };
            match without_private_paths(word, directory, private) {
                Some(directory) => kept.extend([word.to_owned(), directory]),
                None if is_argument => return value,
                None => {}
            }
            continue;
        }
        let attached = FLAGS.iter().find_map(|flag| {
            let attached = word.strip_prefix(flag)?;
            let directory = attached.strip_prefix('=');
            // A list can start with an empty path.
            let is_list = *flag == "-rpath" && directory.is_some();
            let directory = directory.unwrap_or(attached);
            (is_list || directory.starts_with('/')).then_some((*flag, directory))
        });
        match attached {
            None => kept.push(word.to_owned()),
            Some((flag, directory)) => {
                let before = &word[..word.len() - directory.len()];
                match without_private_paths(flag, directory, private) {
                    Some(directory) => kept.push(format!("{before}{directory}")),
                    None if is_argument => {
                        // Both go, unless the one before is itself an argument.
                        kept.pop();
                        if kept.last().is_some_and(takes_next) {
                            return value;
                        }
                    }
                    None => {}
                }
            }
        }
    }
    // With nothing left there is nothing to set, so it is dropped.
    if kept.is_empty() {
        return value;
    }
    kept.join(" ")
}

/// The directory that `flag` has, unless it is under `private`. Only `-rpath` takes a
/// list, of which the others stay if one of them isn't empty.
fn without_private_paths(flag: &str, directory: &str, private: &str) -> Option<String> {
    // Not one with another separator, so that what comes after it isn't lost.
    let is_private = |path: &str| {
        path.starts_with('/') && !path.contains([':', ';', ',', '=']) && mentions(path, private)
    };
    if flag != "-rpath" {
        return (!is_private(directory)).then(|| directory.to_owned());
    }
    if !directory.split(':').any(is_private) {
        return Some(directory.to_owned());
    }
    let paths = directory.split(':').filter(|path| !is_private(path));
    let paths = paths.collect::<Vec<_>>().join(":");
    // An empty path can be the current directory. If only such ones are left, the flag
    // goes, so that no program loads a library from there because of it.
    (!paths.trim_matches(':').is_empty()).then_some(paths)
}

/// Whether a value names `private` as a path, alone or in a list. Tokens
/// are split on list and flag separators, quotes around them are ignored,
/// and so is a leading compiler flag such as `-I` before an absolute path.
/// Absolute paths compare both as written and after repeated slashes, `.`
/// and `..` components are resolved, so `//build/lib`, `/./build` and
/// `/x/../build` still name `/build`. They also compare with only repeated
/// slashes and `.` removed, so `/build/../etc` names it too, however it is
/// spelled, as in `/./build/../etc`.
fn mentions(value: &str, private: &str) -> bool {
    let lexical = |path: &str| -> String {
        let mut parts = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part),
            }
        }
        let mut out = String::new();
        for part in parts {
            out.push('/');
            out.push_str(part);
        }
        if out.is_empty() { "/".to_owned() } else { out }
    };
    let without_dots = |path: &str| -> String {
        let parts: Vec<&str> = path
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        format!("/{}", parts.join("/"))
    };
    let under = |path: &str| {
        path.strip_prefix(private)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let unquote = |token: &str| token.trim_matches(['"', '\'']).to_owned();
    value
        .split([':', ';', ',', '=', ' ', '\t', '\n'])
        .map(|token| {
            let token = unquote(token);
            let flag = token
                .strip_prefix('-')
                .map(|rest| unquote(rest.trim_start_matches(|c: char| c.is_ascii_alphabetic())));
            match flag {
                Some(path) if path.starts_with('/') => path,
                _ => token,
            }
        })
        .any(|path| {
            under(&path)
                || (path.starts_with('/')
                    && (under(&lexical(&path)) || under(&without_dots(&path))))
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
    fn an_entry_too_long_to_launch_with_is_dropped_on_linux() {
        const LINUX: usize = 128 * 1024;
        let entry = |value_len: usize, byte: u8| {
            let mut out = b"EBIG\0".to_vec();
            out.resize(out.len() + value_len, byte);
            out.extend_from_slice(b"\0N\0F\0");
            DevShellEnv::parse(output(&out), None, "/build", [])
        };
        // `BIG=` plus the value plus the NUL, at the limit and one past it.
        let env = entry(LINUX - 5, b'x').unwrap();
        assert_eq!(env.variables["BIG"].len(), LINUX - 5);
        let env = entry(LINUX - 4, b'x').unwrap();
        // Too long to launch with is dropped before its bytes are decoded,
        // so it cannot fail the whole capture as non-UTF-8.
        let other = entry(LINUX - 4, 0xff);
        if cfg!(target_os = "linux") {
            assert!(env.variables.is_empty());
            assert_eq!(env.dropped, ["BIG"]);
            assert_eq!(other.unwrap().dropped, ["BIG"]);
        } else {
            // macOS limits only the total size of the environment.
            assert_eq!(env.variables["BIG"].len(), LINUX - 4);
            assert!(matches!(other, Err(BuildError::Unsupported(_))));
        }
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
            Ndeclare -f genphase\n\0\
            Fgenphase () \n{ \n    echo hi\n}\n\0";
        let env = DevShellEnv::parse(output(stdout), Some("echo hook"), "/build", []).unwrap();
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
        assert_eq!(env.function_names, ["genphase"]);
        assert_eq!(env.hook.as_deref(), Some("echo hook"));
        let again = DevShellEnv::parse(output(stdout), Some("echo hook"), "/build", []).unwrap();
        assert_eq!(env.digest(), again.digest());
        let other = DevShellEnv::parse(output(stdout), None, "/build", []).unwrap();
        assert_ne!(env.digest(), other.digest());
    }

    #[test]
    fn flags_lose_only_the_search_paths_of_the_shells_own_output() {
        let env = |name: &str, value: &str| {
            let stdout = format!("E{name}\0{value}\0N\0F\0");
            DevShellEnv::parse(output(stdout.as_bytes()), None, "/build", []).unwrap()
        };
        let zlib = "/nix/store/a-zlib/lib";
        for (value, kept) in [
            // As stdenv writes it, with two spaces.
            (
                format!("-rpath /build/out/lib  -L{zlib} -L{zlib}"),
                format!("-L{zlib} -L{zlib}"),
            ),
            (
                format!("-L/build/out/lib -rpath {zlib} -lz -rpath=/build/dev/lib -L {zlib}"),
                format!("-rpath {zlib} -lz -L {zlib}"),
            ),
            (
                format!("-isystem /build/out/include -I{zlib} -frandom-seed=out"),
                format!("-I{zlib} -frandom-seed=out"),
            ),
            // Only `-rpath` takes a list.
            (
                format!(
                    "-rpath {zlib}:/build/out/lib:/x -rpath=/build/a:{zlib} -rpath /build/a:/build/b"
                ),
                format!("-rpath {zlib}:/x -rpath={zlib}"),
            ),
            (
                "-lz -rpath /build/out: -rpath=:/build/a::/x".to_owned(),
                "-lz -rpath=::/x".to_owned(),
            ),
            (
                "-lz -Xlinker -rpath=/build/a: -Xlinker -L/build/a -Wl,--as-needed".to_owned(),
                "-lz -Wl,--as-needed".to_owned(),
            ),
            // What has no private path stays as it is, also if it is empty.
            (
                "-L/build/a -rpath= -rpath=: -rpath : -rpath=/x: -rpath=/build/a::".to_owned(),
                "-rpath= -rpath=: -rpath : -rpath=/x:".to_owned(),
            ),
            (
                format!("-Xlinker -rpath={zlib}:/build/a -L/build/out/lib"),
                format!("-Xlinker -rpath={zlib}"),
            ),
        ] {
            for name in ["NIX_LDFLAGS", "NIX_LDFLAGS_FOR_BUILD", "NIX_CFLAGS_COMPILE"] {
                let env = env(name, &value);
                assert_eq!(env.variables[name], kept);
                assert!(env.dropped.is_empty(), "{:?}", env.dropped);
            }
            assert_eq!(env("OTHER_FLAGS", &value).dropped, ["OTHER_FLAGS"]);
        }
        // Without a private path, not even a space changes.
        let own = format!(" -L{zlib}  -rpath ");
        assert_eq!(env("NIX_LDFLAGS", &own).variables["NIX_LDFLAGS"], own);
        for value in [
            "-rpath /build/out/lib ",
            "-Lx -T /build/script",
            "-Lx -Wl,-rpath -Wl,/build/out/lib",
            "-Lx --version-script=/build/map",
            "/build/out/lib/crt.o -Lx",
            r#"-Lx -L "/build/my dir""#,
            r"-Lx -L/build/my\ dir",
            "-Lx -L/build/a:/y",
            "-Lx -rpath /y,/build/a",
            "-Xlinker -rpath /build/out/lib -Wl,--as-needed",
            "-Xlinker -Xlinker -L/build/out/lib -Wl,--as-needed",
        ] {
            assert_eq!(
                env("NIX_LDFLAGS", value).dropped,
                ["NIX_LDFLAGS"],
                "{value}"
            );
        }
    }

    #[test]
    fn drops_declared_non_out_outputs_even_when_reassigned() {
        let stdout = b"Edev\0/safe/reassigned/dev\0\
            Ebin\0/usr/local/bin\0\
            Edoc\0/safe/doc\0\
            EKEEP\0value\0\
            N\0\
            F\0";
        let env =
            DevShellEnv::parse(output(stdout), None, "/build", ["out", "dev", "bin"]).unwrap();
        assert_eq!(env.variables.keys().collect::<Vec<_>>(), ["KEEP", "doc"]);
        assert_eq!(env.dropped, ["dev", "bin"]);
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
            "/x/../build/out",
            // Dropped as written even though it resolves elsewhere.
            "/build/../etc",
            "/./build/../etc",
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
            "/nix/../builder",
            "/build-x/../x",
        ] {
            assert!(!mentions(value, "/build"), "{value}");
        }
        for value in [
            "/private/tmp/m/.dabcd/b/work/out",
            "/private/../private/tmp/m/.dabcd/b/work/out",
        ] {
            assert!(mentions(value, "/private/tmp/m/.dabcd"), "{value}");
        }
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
        let env = DevShellEnv::parse(output, None, top_str, []).unwrap();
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
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
        assert_eq!(env.variables["PLAIN"], "1");
        for name in ["bin", "text", "binPath", "textPath"] {
            assert!(env.dropped.contains(&name.to_owned()), "{name}: {env:?}");
            assert!(!env.variables.contains_key(name), "{name}");
        }
    }

    #[test]
    fn pass_as_file_reads_survive_setup_state_and_names_that_are_not_exports() {
        let top = tempfile::tempdir().unwrap();
        let top = top.path();
        let top_str = top.to_str().unwrap();
        for (n, text) in ["one", "two", "three", "four", "five"].iter().enumerate() {
            std::fs::write(top.join(format!(".attr-{n}")), text).unwrap();
        }
        // `noclobber` and a umask without owner write would stop a second
        // reopening of the read-error file. An exported array, a name
        // exported without a value and a nameref never reach the
        // environment, so the file wins over each.
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\" aPath=\"$1/.attr-0\" bPath=\"$1/.attr-1\" \
             arrPath=\"$1/.attr-2\" barePath=\"$1/.attr-3\" refPath=\"$1/.attr-4\"\n\
             set -C\numask 0277\narr=(x y)\nexport arr\ndeclare -x bare\n\
             if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404 )); then\n\
                 export target=t\n    declare -n ref=target\nfi\n{CAPTURE}"
        );
        let output = run_capture(&setup, top_str);
        let env = DevShellEnv::parse(output, None, top_str, []).unwrap();
        assert_eq!(env.variables["a"], "one");
        assert_eq!(env.variables["b"], "two");
        assert_eq!(env.variables["arr"], "three");
        // Bash 3.2 gives `declare -x bare` an empty value, so there it is
        // setup's own export and wins over the file.
        let bare_is_set = std::process::Command::new("/bin/bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "declare -x bare; [[ ${bare+set} ]]",
            ])
            .env_clear()
            .status()
            .unwrap()
            .success();
        assert_eq!(env.variables["bare"], if bare_is_set { "" } else { "four" });
        assert_eq!(env.variables["ref"], "five");
    }

    #[test]
    fn pass_as_file_reads_keep_setups_exec_and_command_functions_and_ignore_traces() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        std::fs::write(top.path().join(".attr-0"), "text").unwrap();
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\n\
             command() {{ builtin command \"$@\"; }}\nexec() {{ builtin exec \"$@\"; }}\n\
             trap 'echo debug >&2' DEBUG\nset -v\n{CAPTURE}"
        );
        let output = run_capture(&setup, top_str);
        let env = DevShellEnv::parse(output, None, top_str, []).unwrap();
        assert_eq!(env.variables["text"], "text");
        assert!(env.functions.contains("command ()"), "{}", env.functions);
        assert!(env.functions.contains("exec ()"), "{}", env.functions);
    }

    #[test]
    fn a_read_only_exec_function_or_an_exec_alias_keeps_reads_checked() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        std::fs::write(top.path().join(".attr-0"), "text").unwrap();
        let read_only = "exec() { builtin exec \"$@\"; }\nreadonly -f exec";
        let alias = "shopt -s expand_aliases\nalias exec=': '\nalias exit=': '";
        // A `DEBUG` trap runs before each command until the traps are
        // cleared, and could turn aliases back on. This `exec` would
        // corrupt the records.
        let trap = "alias exec='builtin printf X;'\nalias exit=': '\n\
                    trap 'builtin shopt -s expand_aliases' DEBUG";
        for prefix in [read_only, alias, trap] {
            let setup =
                format!("export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\n{prefix}\n{CAPTURE}");
            let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
            assert_eq!(env.variables["text"], "text", "{prefix}");
        }
        assert!(
            DevShellEnv::parse(
                run_capture(
                    &format!(
                        "export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\n{read_only}\n{CAPTURE}"
                    ),
                    top_str
                ),
                None,
                top_str,
                []
            )
            .unwrap()
            .functions
            .contains("exec ()")
        );
        // A read error still fails the capture under either.
        #[cfg(target_os = "linux")]
        {
            let link = top.path().join(".attr-1");
            std::os::unix::fs::symlink("/proc/self/mem", &link).unwrap();
            for prefix in [read_only, alias, trap] {
                let setup = format!(
                    "export NIX_BUILD_TOP=\"$1\" memPath=\"$1/.attr-1\"\n{prefix}\n{CAPTURE}"
                );
                assert!(
                    DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).is_err(),
                    "{prefix}"
                );
            }
        }
    }

    #[test]
    fn exports_are_captured_when_no_pass_as_file_read_needs_the_build_directory() {
        // The read-error file is opened only for a `passAsFile` read, so a
        // build directory setup left unwritable costs nothing else.
        let setup = format!("export NIX_BUILD_TOP=/nonexistent-build-top PLAIN=value\n{CAPTURE}");
        let env = DevShellEnv::parse(run_capture(&setup, "/"), None, "/nonexistent-build-top", [])
            .unwrap();
        assert_eq!(env.variables["PLAIN"], "value");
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
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
        assert_eq!(env.variables["PLAIN"], "original");
        assert_eq!(env.variables["text"], "text");
        // Setup's own declarations of the script's names are cleared, not
        // only namerefs: an integer `mise_dev_attrs` would hide every
        // variable's attributes.
        let setup = format!("export X=one\ndeclare -ix mise_dev_attrs=1\n{CAPTURE}");
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
        assert_eq!(env.variables["X"], "one");
        // A nameref is not an exported variable of its own.
        let setup = format!("export X=one\ndeclare -n R=X 2>/dev/null\n{CAPTURE}");
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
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
            let error = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, [])
                .unwrap_err()
                .to_string();
            assert!(error.contains("read-only"), "{prefix}: {error}");
        }
        // A read-only reserved variable when no descriptor is left either.
        let setup = format!("export PLAIN=1\nreadonly mise_dev_name=x\nulimit -n 3\n{CAPTURE}");
        assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).is_err());
        // A passAsFile file that opens but cannot be read.
        #[cfg(target_os = "linux")]
        {
            let link = top.path().join(".attr-1");
            std::os::unix::fs::symlink("/proc/self/mem", &link).unwrap();
            let setup = format!("export NIX_BUILD_TOP=\"$1\" memPath=\"$1/.attr-1\"\n{CAPTURE}");
            assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).is_err());
        }
        // A passAsFile file that cannot be opened: no descriptor is left.
        std::fs::write(top.path().join(".attr-0"), "text").unwrap();
        let setup =
            format!("export NIX_BUILD_TOP=\"$1\" textPath=\"$1/.attr-0\"\nulimit -n 3\n{CAPTURE}");
        assert!(DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).is_err());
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
            function_names: vec!["genericBuild".into()],
            hook: None,
            dropped: vec![],
        };
        assert_eq!(
            env.code_bearing(),
            ["BASH_ENV", "BASH_FUNC_f%%", "LD_PRELOAD", "NODE_OPTIONS"]
        );
        let data = env.data_variables(jdix_core::EnvPolicy::Denylist);
        assert_eq!(
            data.variables.keys().collect::<Vec<_>>(),
            ["GOROOT", "PATH"]
        );
        assert_eq!(data.dropped, env.code_bearing());
        let data = env.data_variables(jdix_core::EnvPolicy::Allowlist(&["PATH", "LD_PRELOAD"]));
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
            b"F\0",
            b"Ndeclare -f a\n\0",
            b"Nnot-a-declare-line\n\0F\0",
            b"Ndeclare -f \n\0F\0",
            b"Ndeclare -f a\n\0Ffunctions",
            b"Ndeclare -f a\n\0Fa\0b\0",
        ] {
            let error = DevShellEnv::parse(output(stdout), None, "/build", []).unwrap_err();
            assert!(error.may_have_started_setup(), "{stdout:?}: {error}");
        }
        let error =
            DevShellEnv::parse(output(b"Ebad\0\xff\0N\0F\0"), None, "/build", []).unwrap_err();
        assert!(matches!(error, BuildError::Unsupported(_)));
        assert!(error.may_have_started_setup());
        let failed = Output {
            status: ExitStatus::from_raw(3 << 8),
            stdout: Vec::new(),
            stderr: b"setup: missing input\n".to_vec(),
        };
        let message = DevShellEnv::parse(failed, None, "/build", [])
            .unwrap_err()
            .to_string();
        assert!(message.contains("setup: missing input"), "{message}");
    }

    #[test]
    fn structured_array_and_associative_array_declarations_do_not_break_capture() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        let attrs_sh = top.path().join(".attrs.sh");
        std::fs::write(
            &attrs_sh,
            "declare -a arr=('a b' '' $'c\\nd' )\n\
             declare -a empty_arr=()\n\
             declare -A outputs=(['out']='/build/out' )\n\
             declare -A assoc=(['@']='at' ['k']='v' )\n\
             declare -A empty_assoc=()\n\
             declare -Ax exported_assoc=(['k']='exported' )\n\
             declare -ax exported_arr=('x' 'y' )\n",
        )
        .unwrap();
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\" NIX_ATTRS_SH_FILE=\"$1/.attrs.sh\" \
             NIX_ATTRS_JSON_FILE=\"$1/.attrs.json\" KEPT=value\n\
             . \"$NIX_ATTRS_SH_FILE\"\n\
             declare -a uninit_arr\n\
             if (( BASH_VERSINFO[0] >= 4 )); then declare -A uninit_assoc; fi\n\
             {CAPTURE}"
        );
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, ["out"]).unwrap();
        assert_eq!(
            env.variables,
            BTreeMap::from([("KEPT".into(), "value".into())])
        );
        assert!(env.dropped.contains(&"NIX_ATTRS_SH_FILE".to_owned()));
        assert!(env.dropped.contains(&"NIX_ATTRS_JSON_FILE".to_owned()));
    }

    #[test]
    fn capture_reports_function_names_from_bash_not_heredoc_text() {
        let top = tempfile::tempdir().unwrap();
        let top_str = top.path().to_str().unwrap();
        let setup = format!(
            "export NIX_BUILD_TOP=\"$1\"\n\
             real_fn() {{\n\
                 cat <<'EOF'\n\
fake () \n\
function also_fake () \n\
EOF\n\
             }}\n\
             {CAPTURE}"
        );
        let env = DevShellEnv::parse(run_capture(&setup, top_str), None, top_str, []).unwrap();
        assert_eq!(env.function_names, ["real_fn"]);
        assert!(env.functions.contains("fake () "), "{}", env.functions);
    }

    #[test]
    fn parse_function_names_handles_attributes_and_reserved_words() {
        assert_eq!(
            parse_function_names("declare -f if\ndeclare -fx do\ndeclare -ftx greet\n").unwrap(),
            ["if", "do", "greet"]
        );
        assert!(parse_function_names("").unwrap().is_empty());
    }
}
