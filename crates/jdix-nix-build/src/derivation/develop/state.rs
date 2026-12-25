//! What a shell's setup leaves in Bash, handed from the sandbox that ran it to
//! the one that runs the hook and the command.
//!
//! Setup and the command don't share a sandbox, so that setup only gets pipes
//! while the command gets the caller's streams. The first shell prints its
//! state as Bash code, with the builtins that are made for it, and the second
//! one, which is the same Bash, runs that code.

use crate::BuildError;

/// Runs before setup. It says that `/build` is there and waits until jdix has
/// opened that. What it reads after that is compared in [RECORD].
pub(super) const BEFORE: &str = r#"
printf '%s\n' ready || exit 125
while read -r; do :; done
exec < /dev/null
readonly mise_dev_before="$(shopt -p; ulimit -Sa; echo hard; ulimit -Ha)"
"#;

/// Runs after setup returned, in the same top-level shell, and prints the
/// state. Setup can leave traps and options behind that would disturb this, so
/// it saves them first and prints them last.
pub(super) const RECORD: &str = r#"
# All of this depends on `builtin`. In POSIX mode a function can't replace
# `export`, which fails if there is no function of the name.
if (POSIXLY_CORRECT=1; \export -f builtin) 2> /dev/null ||
    [[ $BASHOPTS == *expand_aliases* && -n ${BASH_ALIASES[builtin]-} ]]; then
    unset -v mise_dev_state
    : "${mise_dev_state:?setup replaces the Bash command builtin, which a development shell needs}"
fi
{
    mise_dev_flags=$-
    builtin set +euxvfTE
    mise_dev_traps=$(builtin trap -p)
    builtin trap - DEBUG RETURN ERR EXIT
    mise_dev_posix=${SHELLOPTS//*posix*/posix}
    builtin set +o posix
    mise_dev_options=$(builtin set +o)
    mise_dev_shopts=$(builtin shopt -p)
    mise_dev_limits=$(builtin ulimit -Sa; builtin echo hard; builtin ulimit -Ha)
    builtin shopt -u nocasematch failglob
    builtin shopt -s nullglob dotglob
    mise_dev_files=(/build/*)
    builtin shopt -u nullglob
    # stdenv writes this one for every shell.
    mise_dev_count=${#mise_dev_files[@]}
    [[ ! -f /build/env-vars ]] || mise_dev_count=$((mise_dev_count - 1))
} >&2
builtin printf 'unset -v mise_dev_state\n' || builtin exit 125
# `compgen` is missing from Bash built without programmable completion, as
# stdenv's is. Every variable name starts with a letter or an underscore.
mise_dev_names=("${!a@}" "${!b@}" "${!c@}" "${!d@}" "${!e@}" "${!f@}" "${!g@}" "${!h@}" \
    "${!i@}" "${!j@}" "${!k@}" "${!l@}" "${!m@}" "${!n@}" "${!o@}" "${!p@}" "${!q@}" \
    "${!r@}" "${!s@}" "${!t@}" "${!u@}" "${!v@}" "${!w@}" "${!x@}" "${!y@}" "${!z@}" \
    "${!A@}" "${!B@}" "${!C@}" "${!D@}" "${!E@}" "${!F@}" "${!G@}" "${!H@}" "${!I@}" \
    "${!J@}" "${!K@}" "${!L@}" "${!M@}" "${!N@}" "${!O@}" "${!P@}" "${!Q@}" "${!R@}" \
    "${!S@}" "${!T@}" "${!U@}" "${!V@}" "${!W@}" "${!X@}" "${!Y@}" "${!Z@}" "${!_@}")
# Those skip what is declared without a value. A line of this list is only a
# candidate, as a value can hold a newline.
while IFS= builtin read -r mise_dev_name; do
    [[ $mise_dev_name == "declare -"* ]] || builtin continue
    mise_dev_name=${mise_dev_name#declare -* }
    mise_dev_name=${mise_dev_name%%=*}
    [[ $mise_dev_name =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || builtin continue
    mise_dev_names[${#mise_dev_names[@]}]=$mise_dev_name
done <<< "$(builtin declare -p)"
mise_dev_seen=:
for mise_dev_name in "${mise_dev_names[@]}"; do
    [[ $mise_dev_seen != *":$mise_dev_name:"* ]] || builtin continue
    mise_dev_seen+=$mise_dev_name:
    case $mise_dev_name in
    mise_dev_flags | mise_dev_traps | mise_dev_files | mise_dev_count | mise_dev_posix | mise_dev_options | mise_dev_shopts | mise_dev_limits | \
    mise_dev_limit | mise_dev_kind | mise_dev_names | mise_dev_name | mise_dev_seen | mise_dev_line | mise_dev_before | \
    mise_dev_home | mise_dev_dir | mise_dev_root | mise_dev_argv | mise_setup_status | \
    BASH | BASH_ALIASES | BASH_ARGC | BASH_ARGV | BASH_ARGV0 | BASH_CMDS | BASH_COMMAND | \
    BASH_EXECUTION_STRING | BASH_LINENO | BASH_MONOSECONDS | BASH_REMATCH | BASH_SOURCE | \
    BASH_SUBSHELL | BASH_TRAPSIG | BASH_VERSINFO | BASH_VERSION | BASHOPTS | BASHPID | \
    DIRSTACK | EPOCHREALTIME | EPOCHSECONDS | EUID | FUNCNAME | GROUPS | HISTCMD | LINENO | \
    PIPESTATUS | PPID | RANDOM | SECONDS | SHELLOPTS | SRANDOM | UID | _)
        builtin continue ;;
    esac
    builtin declare -p "$mise_dev_name" 2> /dev/null
done
builtin umask -p
builtin printf '%s\n' "$mise_dev_options"
# Functions can only be read again with the patterns that they use, and without
# aliases. From here on they can replace what isn't called as a builtin.
builtin printf 'shopt -s extglob\n'
mise_dev_names=()
mise_dev_kind=
while IFS= builtin read -r mise_dev_line; do
    case $mise_dev_line in
    '') ;;
    *' declare') mise_dev_kind=$mise_dev_line ;;
    *) mise_dev_names[${#mise_dev_names[@]}]=${mise_dev_line##* } ;;
    esac
done <<< "$(builtin declare -F)"
[[ ${#mise_dev_names[@]} == 0 ]] || builtin declare -f -- "${mise_dev_names[@]}"
# Bash also prints the attributes of a function, with a `declare` that a
# function of this name would get. So that one comes last and without them.
if [[ -n $mise_dev_kind ]]; then
    mise_dev_line=$(builtin declare -f declare)
    [[ $mise_dev_line != *$'\n'"$mise_dev_kind" ]] || mise_dev_line=${mise_dev_line%$'\n'*}
    builtin printf '%s\n' "$mise_dev_line"
fi
while IFS= builtin read -r mise_dev_line; do
    [[ $mise_dev_line == "declare -f "* ]] || builtin printf 'builtin %s\n' "$mise_dev_line"
done <<< "$(builtin declare -F)"
# Such as `open files  (-n) 1024`. The soft limits come first, as in `before`.
if [[ $mise_dev_before != *$'\n'"$mise_dev_limits" ]]; then
    mise_dev_kind=S
    mise_dev_limit='-([A-Za-z])\)[[:blank:]]+([^[:blank:]]+)$'
    while IFS= builtin read -r mise_dev_line; do
        if [[ $mise_dev_line == hard ]]; then
            mise_dev_kind=H
        elif [[ $mise_dev_line =~ $mise_dev_limit ]] &&
            (builtin ulimit "-$mise_dev_kind${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}") 2> /dev/null; then
            builtin printf 'builtin ulimit -%s%s %s\n' "$mise_dev_kind" "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
        fi
    done <<< "$mise_dev_limits"
fi
# An unchanged option may be one that nothing can set.
while IFS= builtin read -r mise_dev_line; do
    [[ $'\n'$mise_dev_before$'\n' == *$'\n'"$mise_dev_line"$'\n'* ]] ||
        builtin printf 'builtin %s\n' "$mise_dev_line"
done <<< "$mise_dev_shopts"
[[ $'\n'$mise_dev_shopts$'\n' == *$'\n''shopt -s extglob'$'\n'* ]] ||
    builtin printf 'builtin shopt -u extglob\n'
# These have a quoted text that can take several lines, but only the first one
# is a command. Each quote in the text shows as four characters.
mise_dev_quote="'\\''"
mise_dev_inside=
while IFS= builtin read -r mise_dev_line; do
    if [[ -n $mise_dev_inside || -z $mise_dev_line ]]; then
        builtin printf '%s\n' "$mise_dev_line"
    else
        builtin printf 'builtin %s\n' "$mise_dev_line"
        # A text that is only a quote shows as a backslash and that.
        [[ ${mise_dev_line%%\'*} != *\\ ]] || builtin continue
    fi
    mise_dev_line=${mise_dev_line//"$mise_dev_quote"/}
    while [[ $mise_dev_line == *\'* ]]; do
        mise_dev_line=${mise_dev_line#*\'}
        [[ -n $mise_dev_inside ]] && mise_dev_inside= || mise_dev_inside=1
    done
done <<< "$(builtin alias -p)"$'\n'"$mise_dev_traps"
[[ $mise_dev_posix != posix ]] || builtin printf 'builtin set -o posix\n'
for mise_dev_line in T E f v x u e; do
    [[ $mise_dev_flags != *$mise_dev_line* ]] || builtin printf 'builtin set -%s\n' "$mise_dev_line"
done
builtin printf '# %s\nmise_dev_state=done\n' "$mise_dev_count" || builtin exit 125
builtin exit 0
"#;

/// Runs in the second shell instead of setup. Only what the first one had is
/// left of the environment that both start with.
pub(super) const RESTORE: &str = r#"
{
    IFS= builtin read -r -d '' mise_dev_state && IFS= builtin read -r -d '' mise_dev_state
} < /mise-shell-hook || exit 125
while IFS= builtin read -r -d '' mise_dev_name; do
    mise_dev_name=${mise_dev_name%%=*}
    case $mise_dev_name in
    '' | [0-9]* | *[!A-Za-z0-9_]*) ;;
    *) unset -v "$mise_dev_name" 2> /dev/null || : ;;
    esac
done < /proc/self/environ
# Bash makes these itself, and setup can have removed them.
unset -v mise_dev_name HOSTNAME HOSTTYPE IFS MACHTYPE OLDPWD OPTERR OPTIND OSTYPE PATH PS4 PWD \
    SHELL SHLVL TERM
set +e
builtin eval -- "$mise_dev_state"
[[ ${mise_dev_state-} == done ]] || builtin exit 125
builtin unset -v mise_dev_state
"#;

/// The state in the output of [RECORD], if that is complete, and how many
/// entries `/build` had besides stdenv's `env-vars`.
pub(super) fn parse(output: &[u8]) -> Result<(&[u8], usize), BuildError> {
    let files = output
        .strip_suffix(b"\nmise_dev_state=done\n")
        .filter(|_| output.starts_with(b"unset -v mise_dev_state\n") && !output.contains(&0))
        .and_then(|rest| rest.rsplit(|byte| *byte == b'\n').next())
        .and_then(|line| std::str::from_utf8(line.strip_prefix(b"# ")?).ok())
        .and_then(|count| count.parse().ok());
    files.map(|files| (output, files)).ok_or_else(incomplete)
}

/// The error for a first shell that didn't do what its script says.
pub(super) fn incomplete() -> BuildError {
    BuildError::Invalid(
        "the setup of the development shell left no complete record of its environment".into(),
    )
}
