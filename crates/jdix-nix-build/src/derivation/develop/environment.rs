//! The Bash environment a development shell's setup leaves behind, captured
//! as typed records for use outside the sandbox, like `nix print-dev-env`.

use super::reuse::environment_value;
use crate::derivation::store::store_name;
use crate::{BuildError, BuildError::Invalid};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Runs after setup returned, in the same top-level shell. Bash builtins
/// only, a fixed text with no interpolated values. Each record is a tag,
/// a name and a payload, NUL-terminated, on stdout. Bash values cannot hold
/// NUL, so no escaping is needed. A header and an end marker make a
/// truncated or interleaved stream fail to parse. Values never pass
/// through `declare -p`, whose quoting is not a stable format.
///
/// Setup can leave traps and options behind. Clear the ones that could run
/// code while capturing. This changes no recorded variable except
/// `SHELLOPTS`, which is not recorded. [KEEP_STDOUT] keeps the record stream
/// apart from anything setup or its traps print until then.
pub(super) const CAPTURE: &str = r#"
trap - EXIT DEBUG RETURN ERR
set +eux +o pipefail +o functrace +o errtrace
exec 1>&"$mise_capture_fd" {mise_capture_fd}>&- || exit 125
printf 'mise-dev-env-v1\0' || exit 125
# `compgen` is missing from Bash built without programmable completion, as
# stdenv's is. Every variable name starts with a letter or an underscore.
mise_capture_names=("${!a@}" "${!b@}" "${!c@}" "${!d@}" "${!e@}" "${!f@}" "${!g@}" "${!h@}" \
    "${!i@}" "${!j@}" "${!k@}" "${!l@}" "${!m@}" "${!n@}" "${!o@}" "${!p@}" "${!q@}" \
    "${!r@}" "${!s@}" "${!t@}" "${!u@}" "${!v@}" "${!w@}" "${!x@}" "${!y@}" "${!z@}" \
    "${!A@}" "${!B@}" "${!C@}" "${!D@}" "${!E@}" "${!F@}" "${!G@}" "${!H@}" "${!I@}" \
    "${!J@}" "${!K@}" "${!L@}" "${!M@}" "${!N@}" "${!O@}" "${!P@}" "${!Q@}" "${!R@}" \
    "${!S@}" "${!T@}" "${!U@}" "${!V@}" "${!W@}" "${!X@}" "${!Y@}" "${!Z@}" "${!_@}")
# Those expansions skip arrays declared without elements. `declare -a` and
# `declare -A` list them, but a value can hold a newline, so their lines
# are only candidates: each must name an array that exists.
mise_capture_list=$(declare -a; declare -A) || exit 125
mapfile -t mise_capture_lines <<< "$mise_capture_list" || exit 125
for mise_capture_name in "${mise_capture_lines[@]}"; do
    [[ $mise_capture_name == "declare -"[aA]* ]] || continue
    mise_capture_name=${mise_capture_name#declare -* }
    mise_capture_name=${mise_capture_name%%=*}
    [[ $mise_capture_name =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
    mise_capture_attrs=$(declare -p -- "$mise_capture_name" 2> /dev/null) || continue
    mise_capture_names+=("$mise_capture_name")
done
declare -A mise_capture_seen=()
for mise_capture_name in "${mise_capture_names[@]}"; do
    [[ -n ${mise_capture_seen[$mise_capture_name]+set} ]] && continue
    mise_capture_seen[$mise_capture_name]=1
    case $mise_capture_name in
    mise_capture_fd | mise_capture_list | mise_capture_names | mise_capture_name | mise_capture_ref | \
    mise_capture_lines | mise_capture_seen | \
    mise_capture_attrs | mise_capture_key | mise_capture_body | \
    mise_dev_home | mise_dev_dir | mise_dev_root | mise_dev_argv | mise_setup_status | \
    BASH_ALIASES | BASH_ARGC | BASH_ARGV | BASH_ARGV0 | BASH_CMDS | BASH_COMMAND | \
    BASH_EXECUTION_STRING | BASH_LINENO | BASH_LOADABLES_PATH | BASH_MONOSECONDS | BASH_REMATCH | BASH_SOURCE | \
    BASH_SUBSHELL | BASH_TRAPSIG | BASH_VERSINFO | BASH_VERSION | BASHOPTS | BASHPID | \
    COMP_WORDBREAKS | DIRSTACK | EPOCHREALTIME | EPOCHSECONDS | EUID | FUNCNAME | GROUPS | \
    HISTCMD | PIPESTATUS | PPID | RANDOM | SECONDS | SHELLOPTS | SRANDOM | UID | _)
        continue ;;
    esac
    # A name reference would be recorded as a copy of its target.
    [[ -R $mise_capture_name ]] && continue
    unset -n mise_capture_ref
    declare -n mise_capture_ref=$mise_capture_name || exit 125
    mise_capture_attrs=${mise_capture_ref@a}
    case $mise_capture_attrs in
    *A*)
        printf 'A\0%s\0%s\0' "$mise_capture_name" "${#mise_capture_ref[@]}" || exit 125
        for mise_capture_key in "${!mise_capture_ref[@]}"; do
            printf '%s\0%s\0' "$mise_capture_key" "${mise_capture_ref[$mise_capture_key]}" ||
                exit 125
        done ;;
    *a*)
        printf 'a\0%s\0%s\0' "$mise_capture_name" "${#mise_capture_ref[@]}" || exit 125
        if (( ${#mise_capture_ref[@]} )); then
            printf '%s\0' "${mise_capture_ref[@]}" || exit 125
        fi ;;
    # As upstream, which leaves integer variables out (stdenv's hook guards
    # such as `declare -ig noBrokenSymlinksHookInstalled=1`).
    *i*)
        ;;
    *x*)
        printf 'x\0%s\0%s\0' "$mise_capture_name" "$mise_capture_ref" || exit 125 ;;
    *)
        printf 'v\0%s\0%s\0' "$mise_capture_name" "$mise_capture_ref" || exit 125 ;;
    esac
done
mise_capture_list=$(declare -F) || exit 125
mapfile -t mise_capture_names <<< "$mise_capture_list" || exit 125
for mise_capture_name in "${mise_capture_names[@]}"; do
    [[ -n $mise_capture_name ]] || continue
    # Each line is `declare -f<attributes> <name>`.
    mise_capture_name=${mise_capture_name#declare -* }
    # A name with a newline splits into pieces that are not functions.
    declare -F -- "$mise_capture_name" > /dev/null || exit 125
    mise_capture_body=$(declare -f -- "$mise_capture_name") || exit 125
    printf 'f\0%s\0%s\0' "$mise_capture_name" "$mise_capture_body" || exit 125
done
printf 'end\0' || exit 125
exit 0
"#;

/// Runs before setup. Send setup's stdout and everything until [CAPTURE] has
/// cleared the traps to stderr, keeping the original stdout on a high
/// descriptor that Bash allocates. Capturing needs Bash 4.4 or later for
/// `${name@a}`; stdenv's Bash is newer, but macOS's `/bin/bash` is 3.2.
pub(super) const KEEP_STDOUT: &str = r#"
if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
    echo "capturing a development environment requires Bash 4.4 or later" >&2
    exit 125
fi
exec {mise_capture_fd}>&1 1>&2 || exit 125
"#;

/// One shell variable as setup left it, in the types of `nix print-dev-env --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ShellVariable {
    /// An exported scalar.
    Exported(String),
    /// A scalar that is not exported.
    Var(String),
    /// An indexed array's values in index order. Indices of a sparse array
    /// are not kept.
    Array(Vec<String>),
    /// An associative array.
    Associative(BTreeMap<String, String>),
}

/// The output of the development shell itself, which is never built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DevShellOutput {
    /// The logical `/nix/store/<hash>-<name>` path of the output.
    pub store_path: String,
    /// The path that stood in for it during setup, and so in every captured
    /// value: `/build/out` on Linux. It never exists after capture.
    pub path: String,
}

/// The variables and functions that stdenv setup defined for a development
/// shell, before its shell hook. Linux captures it with
/// `DevShellPlan::environment_trusted`, macOS with
/// `DevShellPlan::environment_reused_trusted`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DevEnvironment {
    /// Every set variable by name, except the capture's own and Bash's
    /// dynamic or read-only internals: `BASHPID`, `RANDOM`, `SRANDOM`,
    /// `SECONDS`, `EPOCHSECONDS`, `EPOCHREALTIME`, `BASHOPTS`, `SHELLOPTS`,
    /// `EUID`, `UID`, `PPID`, `GROUPS`, `FUNCNAME`, `PIPESTATUS`, `DIRSTACK`,
    /// `HISTCMD`, `COMP_WORDBREAKS`, `_` and Bash's own `BASH_*` variables
    /// such as `BASH_VERSION` and `BASH_SOURCE` (`BASH` itself is kept).
    /// Name references are left out. Values are as setup saw them in the
    /// sandbox, so `HOME`, `PWD`, `TMPDIR`, `NIX_BUILD_TOP` and the like
    /// name sandbox paths. Ordinary `passAsFile` values are paths below the
    /// sandbox's build directory, which no longer exists.
    pub variables: BTreeMap<String, ShellVariable>,
    /// Each function's definition as `declare -f` prints it, without its
    /// first line (`<name> () `): the body starts at the following line.
    pub functions: BTreeMap<String, String>,
    /// The shell's outputs by name. A development shell has only `out`.
    pub outputs: BTreeMap<String, DevShellOutput>,
}

impl DevEnvironment {
    /// Rewrite every complete store reference to an object of `report`
    /// in variable values and function bodies to its relocated path, for
    /// use outside the sandbox. Pass the report of
    /// [crate::DevShellPlan::relocate_inputs] once that relocation is in
    /// place. Store paths outside the report stay as they are, as relocation
    /// leaves text that names no object: those are plain text to Nix too.
    /// Text directly after a reference stays text. Array keys and the
    /// shell's own output are unchanged. Refuses a value whose relocated
    /// spelling would name another relocated object, and paths that are not
    /// UTF-8. On error the environment is left partly rewritten: discard it.
    pub fn relocate(&mut self, report: &jdix_relocate::Report) -> Result<(), BuildError> {
        let objects = report.objects.iter();
        self.rename(objects.map(|object| (&object.source, &*object.path)))
    }

    /// As [Self::relocate], for inputs of which some are in `shared`, and the
    /// others in `report`, from [crate::DevShellPlan::relocate_inputs_beside].
    pub fn relocate_beside(
        &mut self,
        report: &jdix_relocate::Report,
        shared: &jdix_relocate::SharedObjects,
    ) -> Result<(), BuildError> {
        let own = (report.objects.iter()).map(|object| (&object.source, &*object.path));
        self.rename(own.chain(shared.objects()))
    }

    fn rename<'a>(
        &mut self,
        objects: impl Iterator<Item = (&'a jdix_relocate::StoreObject, &'a Path)>,
    ) -> Result<(), BuildError> {
        let mut names = BTreeMap::new();
        for (source, path) in objects {
            let path = path
                .to_str()
                .ok_or_else(|| Invalid("non-UTF-8 relocation prefix".into()))?;
            names.insert(store_name(&source.store_path)?, path);
        }
        let rewrite = |value: &mut String| -> Result<(), BuildError> {
            *value = environment_value(value, &names)?;
            Ok(())
        };
        for variable in self.variables.values_mut() {
            match variable {
                ShellVariable::Exported(value) | ShellVariable::Var(value) => rewrite(value)?,
                ShellVariable::Array(values) => values.iter_mut().try_for_each(rewrite)?,
                ShellVariable::Associative(map) => map.values_mut().try_for_each(rewrite)?,
            }
        }
        self.functions.values_mut().try_for_each(rewrite)?;
        if let Some(ShellVariable::Exported(hook) | ShellVariable::Var(hook)) =
            self.variables.get_mut("shellHook")
            && let Some(adapted) = jdix_relocate::adapted_fhs_start(hook, &|path| {
                names.values().any(|object| *object == path)
            })
        {
            *hook = adapted;
        }
        Ok(())
    }
}

const HEADER: &[u8] = b"mise-dev-env-v1";
const END: &[u8] = b"end";

/// Parse the records [CAPTURE] writes. Anything else fails, including a
/// missing end marker, trailing data, duplicates and non-UTF-8 text.
pub(super) fn parse(bytes: &[u8]) -> Result<DevEnvironment, BuildError> {
    let invalid = |what: &str| Invalid(format!("development environment capture: {what}"));
    let mut fields = Fields(bytes);
    if fields.next() != Some(HEADER) {
        return Err(invalid("missing header"));
    }
    let mut environment = DevEnvironment::default();
    loop {
        let tag = fields.next().ok_or_else(|| invalid("truncated"))?;
        if tag == END {
            break;
        }
        let name = fields.text("name")?;
        let variable = match tag {
            b"x" => ShellVariable::Exported(fields.text(&name)?),
            b"v" => ShellVariable::Var(fields.text(&name)?),
            b"a" => {
                let count = fields.count()?;
                let mut values = Vec::new();
                for _ in 0..count {
                    values.push(fields.text(&name)?);
                }
                ShellVariable::Array(values)
            }
            b"A" => {
                let count = fields.count()?;
                let mut map = BTreeMap::new();
                for _ in 0..count {
                    let key = fields.text(&name)?;
                    if map.insert(key, fields.text(&name)?).is_some() {
                        return Err(invalid(&format!("duplicate key in {name}")));
                    }
                }
                ShellVariable::Associative(map)
            }
            b"f" => {
                let definition = fields.text(&name)?;
                // Bash 5.2 starts a reserved word's definition with `function`.
                let body = definition
                    .strip_prefix(&format!("{name} () \n"))
                    .or_else(|| definition.strip_prefix(&format!("function {name} () \n")))
                    .filter(|_| is_function_name(&name))
                    .ok_or_else(|| invalid(&format!("unexpected definition of {name}")))?;
                if environment
                    .functions
                    .insert(name.clone(), body.to_owned())
                    .is_some()
                {
                    return Err(invalid(&format!("duplicate function {name}")));
                }
                continue;
            }
            _ => return Err(invalid("unknown record")),
        };
        if !is_variable_name(&name) {
            return Err(invalid("bad variable name"));
        }
        if environment
            .variables
            .insert(name.clone(), variable)
            .is_some()
        {
            return Err(invalid(&format!("duplicate variable {name}")));
        }
    }
    if !fields.0.is_empty() {
        return Err(invalid("trailing data"));
    }
    Ok(environment)
}

fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

/// Bash defines no function whose name it would read as more than one
/// word, so a name with a metacharacter, quote or expansion is refused.
fn is_function_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "|&;()<>'\"`$\\".contains(c))
}

/// NUL-terminated fields. An unterminated rest is not a field.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn next(&mut self) -> Option<&'a [u8]> {
        let end = self.0.iter().position(|&b| b == 0)?;
        let (field, rest) = self.0.split_at(end);
        self.0 = &rest[1..];
        Some(field)
    }

    /// Bash prints counts in canonical decimal.
    fn count(&mut self) -> Result<usize, BuildError> {
        let text = self.text("count")?;
        text.parse::<usize>()
            .ok()
            .filter(|count| count.to_string() == text)
            .ok_or_else(|| Invalid("development environment capture: bad count".into()))
    }

    fn text(&mut self, what: &str) -> Result<String, BuildError> {
        let field = self.next().ok_or_else(|| {
            Invalid(format!(
                "development environment capture: truncated at {what}"
            ))
        })?;
        String::from_utf8(field.to_vec()).map_err(|_| {
            Invalid(format!(
                "development environment capture: {what} is not UTF-8"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(fields: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for field in fields {
            bytes.extend_from_slice(field);
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn parses_typed_records() {
        let bytes = records(&[
            HEADER,
            b"x",
            b"PATH",
            b"/nix/store/x/bin",
            b"v",
            b"quoted",
            b"it's \"$(x)\"\nnext",
            b"v",
            b"empty",
            b"",
            b"a",
            b"list",
            b"3",
            b"a b",
            b"",
            b"c\nd",
            b"a",
            b"none",
            b"0",
            b"A",
            b"map",
            b"2",
            b"@",
            b"at",
            b"",
            b"empty key",
            b"f",
            b"greet",
            b"greet () \n{ \n    echo hi\n}",
            b"f",
            b"odd-name",
            b"odd-name () \n{ \n    :\n}",
            b"f",
            b"then",
            b"function then () \n{ \n    :\n}",
            END,
        ]);
        let environment = parse(&bytes).unwrap();
        let expected = BTreeMap::from([
            (
                "PATH".to_owned(),
                ShellVariable::Exported("/nix/store/x/bin".into()),
            ),
            (
                "quoted".into(),
                ShellVariable::Var("it's \"$(x)\"\nnext".into()),
            ),
            ("empty".into(), ShellVariable::Var("".into())),
            (
                "list".into(),
                ShellVariable::Array(vec!["a b".into(), "".into(), "c\nd".into()]),
            ),
            ("none".into(), ShellVariable::Array(vec![])),
            (
                "map".into(),
                ShellVariable::Associative(BTreeMap::from([
                    ("@".into(), "at".into()),
                    ("".into(), "empty key".into()),
                ])),
            ),
        ]);
        assert_eq!(environment.variables, expected);
        assert_eq!(
            environment.functions,
            BTreeMap::from([
                ("greet".into(), "{ \n    echo hi\n}".into()),
                ("odd-name".into(), "{ \n    :\n}".into()),
                ("then".into(), "{ \n    :\n}".into()),
            ])
        );
        assert!(environment.outputs.is_empty());
    }

    #[test]
    fn rejects_malformed_streams() {
        let ok: &[&[u8]] = &[HEADER, b"v", b"a", b"1", END];
        assert!(parse(&records(ok)).is_ok());
        let cases: &[(&str, Vec<u8>)] = &[
            ("empty", vec![]),
            ("no header", records(&[b"v", b"a", b"1", END])),
            ("no end", records(&[HEADER, b"v", b"a", b"1"])),
            ("unterminated", {
                let mut bytes = records(ok);
                bytes.pop();
                bytes
            }),
            ("trailing", {
                let mut bytes = records(ok);
                bytes.extend_from_slice(b"x");
                bytes
            }),
            ("after end", records(&[HEADER, END, b"v", b"a", b"1", END])),
            ("unknown tag", records(&[HEADER, b"q", b"a", b"1", END])),
            (
                "duplicate",
                records(&[HEADER, b"v", b"a", b"1", b"x", b"a", b"2", END]),
            ),
            ("bad name", records(&[HEADER, b"v", b"a-b", b"1", END])),
            ("empty name", records(&[HEADER, b"v", b"", b"1", END])),
            ("digit name", records(&[HEADER, b"v", b"1a", b"1", END])),
            (
                "short array",
                records(&[HEADER, b"a", b"l", b"2", b"x", END]),
            ),
            ("signed count", records(&[HEADER, b"a", b"l", b"+0", END])),
            (
                "padded count",
                records(&[HEADER, b"a", b"l", b"01", b"x", END]),
            ),
            (
                "duplicate key",
                records(&[HEADER, b"A", b"m", b"2", b"k", b"1", b"k", b"2", END]),
            ),
            ("not UTF-8", records(&[HEADER, b"v", b"a", b"\xff", END])),
            (
                "foreign definition",
                records(&[HEADER, b"f", b"g", b"h () \n{ \n    :\n}", END]),
            ),
            (
                "two words",
                records(&[HEADER, b"f", b"g;h", b"g;h () \n{ \n    :\n}", END]),
            ),
            (
                "duplicate function",
                records(&[
                    HEADER,
                    b"f",
                    b"g",
                    b"g () \n{ :; }",
                    b"f",
                    b"g",
                    b"g () \n{ :; }",
                    END,
                ]),
            ),
        ];
        for (case, bytes) in cases {
            assert!(
                matches!(parse(bytes), Err(BuildError::Invalid(_))),
                "{case}"
            );
        }
    }

    #[test]
    fn relocation_rewrites_values_and_bodies_but_not_keys_or_other_paths() {
        let tool = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        let other = "/nix/store/cccccccccccccccccccccccccccccccc-other";
        let mut environment = DevEnvironment {
            variables: BTreeMap::from([
                (
                    "PATH".into(),
                    ShellVariable::Exported(format!("{tool}/bin:{other}/bin")),
                ),
                ("plain".into(), ShellVariable::Var(format!("{tool}."))),
                ("list".into(), ShellVariable::Array(vec![tool.into()])),
                (
                    "map".into(),
                    ShellVariable::Associative(BTreeMap::from([(tool.into(), tool.into())])),
                ),
            ]),
            functions: BTreeMap::from([("f".into(), format!("{{ \n    {tool}/bin/x\n}}"))]),
            outputs: BTreeMap::from([(
                "out".into(),
                DevShellOutput {
                    store_path: "/nix/store/dddddddddddddddddddddddddddddddd-dev".into(),
                    path: "/build/out".into(),
                },
            )]),
        };
        let report = jdix_relocate::Report {
            objects: vec![jdix_relocate::RelocatedObject {
                source: jdix_relocate::StoreObject {
                    store_path: tool.into(),
                    nar_hash: String::new(),
                },
                path: "/home/u/.p/t".into(),
                tree_sha256: [0; 32],
            }],
            ..Default::default()
        };
        let original = environment.clone();
        environment.relocate(&report).unwrap();
        let variables = &environment.variables;
        assert_eq!(
            variables["PATH"],
            ShellVariable::Exported(format!("/home/u/.p/t/bin:{other}/bin"))
        );
        assert_eq!(
            variables["plain"],
            ShellVariable::Var("/home/u/.p/t.".into())
        );
        assert_eq!(
            variables["list"],
            ShellVariable::Array(vec!["/home/u/.p/t".into()])
        );
        assert_eq!(
            variables["map"],
            ShellVariable::Associative(BTreeMap::from([(tool.into(), "/home/u/.p/t".into())]))
        );
        assert_eq!(environment.functions["f"], "{ \n    /home/u/.p/t/bin/x\n}");
        assert_eq!(environment.outputs, original.outputs);
    }

    /// Run the real setup and capture fragments in the host's own Bash,
    /// outside any sandbox, with a synthetic setup file. The sandboxed
    /// path is covered by the ignored integration tests.
    #[cfg(target_os = "linux")]
    #[test]
    fn host_bash_captures_what_setup_defined() {
        use std::process::Command;

        let bash = std::path::Path::new("/bin/bash");
        if !bash.exists() {
            eprintln!("skipped: no /bin/bash");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::write(
            home.join("setup"),
            r#"
# stdenv's Bash has no programmable completion builtins.
enable -n compgen complete compopt
export EXPORTED='it'\''s "$(exit 7)" $HOME `x`'
plain=$'two\nlines\ttab \\ é'
declare -i number=41+1
declare -ix exported_number=7
declare -a list=('a b' '' $'c\nd' '$(exit 8)')
declare -a sparse=([3]=three [9]=nine)
declare -a none=()
declare -A nomap=()
declare -a tricky=($'x\ndeclare -a fake=(1)' $'y\ndeclare -a sparse=()')
declare -A map=([@]=at ['*']=star [']']=bracket [$'new\nline']='$x' [' ']=space)
declare -n reference=plain
greet() { local who="$1"; printf '%s\n' "hi \"$who\" \$PATH"$'\n'; }
odd-name() { :; }
function then { :; }
shopt -s extglob
globbed() { case $1 in +(a)) : ;; esac; }
export -f greet
trap 'echo debug-trap-output' DEBUG
trap 'echo exit-trap-output' EXIT
set -x
set -u
"#,
        )
        .unwrap();
        use super::super::{ENTER, LEAVE, RUN_SETUP};
        let script = [KEEP_STDOUT, ENTER, RUN_SETUP, LEAVE, CAPTURE].concat();
        let output = Command::new(bash)
            .env_clear()
            .env("stdenv", &home)
            .env("NIX_BUILD_TOP", &home)
            .env("shellHook", "echo hook-ran")
            .args(["--noprofile", "--norc", "-c", &script, "mise-develop"])
            .arg(&home)
            .arg("/workspace")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let environment = parse(&output.stdout).unwrap();
        let variables = &environment.variables;
        let text = |value: &str| value.to_owned();
        assert_eq!(
            variables["EXPORTED"],
            ShellVariable::Exported(text(r#"it's "$(exit 7)" $HOME `x`"#))
        );
        assert_eq!(
            variables["plain"],
            ShellVariable::Var(text("two\nlines\ttab \\ é"))
        );
        // Integer variables are left out, as upstream.
        assert!(!variables.contains_key("number"));
        assert!(!variables.contains_key("exported_number"));
        assert_eq!(
            variables["list"],
            ShellVariable::Array(vec![text("a b"), text(""), text("c\nd"), text("$(exit 8)")])
        );
        assert_eq!(
            variables["sparse"],
            ShellVariable::Array(vec![text("three"), text("nine")])
        );
        assert_eq!(variables["none"], ShellVariable::Array(vec![]));
        assert_eq!(
            variables["nomap"],
            ShellVariable::Associative(Default::default())
        );
        // Text in a value that looks like a declaration names nothing.
        assert!(!variables.contains_key("fake"));
        assert_eq!(
            variables["map"],
            ShellVariable::Associative(BTreeMap::from([
                (text("@"), text("at")),
                (text("*"), text("star")),
                (text("]"), text("bracket")),
                (text("new\nline"), text("$x")),
                (text(" "), text("space")),
            ]))
        );
        // Setup ran in the shell's working directory with HOME set.
        assert_eq!(
            variables["HOME"],
            ShellVariable::Exported(home.to_str().unwrap().into())
        );
        // The hook is data: setup's environment had it, nothing ran it.
        assert_eq!(
            variables["shellHook"],
            ShellVariable::Exported(text("echo hook-ran"))
        );
        // Traps setup left print to stderr until capture clears them.
        let found = |stream: &[u8], text: &[u8]| stream.windows(text.len()).any(|w| w == text);
        assert!(found(&output.stderr, b"debug-trap-output\n"));
        for printed in [
            &b"hook-ran\n"[..],
            b"debug-trap-output",
            b"exit-trap-output",
        ] {
            assert!(!found(&output.stdout, printed), "{output:?}");
        }
        assert!(!found(&output.stderr, b"hook-ran\n"));
        assert!(!found(&output.stderr, b"exit-trap-output"));
        for kept in ["BASH", "IFS", "PS4", "OPTERR", "OSTYPE", "MACHTYPE", "PATH"] {
            assert!(variables.contains_key(kept), "{kept}");
        }
        for dropped in [
            "RANDOM",
            "SECONDS",
            "BASHPID",
            "BASH_VERSION",
            "BASH_SOURCE",
            "BASH_LOADABLES_PATH",
            "mise_capture_fd",
            "FUNCNAME",
            "PIPESTATUS",
            "SHELLOPTS",
            "UID",
            "PPID",
            "_",
            "reference",
            "mise_dev_dir",
            "mise_dev_argv",
            "mise_setup_status",
            "mise_capture_name",
            "mise_capture_ref",
        ] {
            assert!(!variables.contains_key(dropped), "{dropped}");
        }
        assert_eq!(
            environment.functions["greet"],
            "{ \n    local who=\"$1\";\n    printf '%s\\n' \"hi \\\"$who\\\" \\$PATH\"'\n'\n}"
        );
        assert_eq!(environment.functions["odd-name"], "{ \n    :\n}");
        assert_eq!(environment.functions["then"], "{ \n    :\n}");
        assert!(environment.functions["globbed"].contains("+(a))"));
        assert_eq!(environment.functions.len(), 4);
    }
}
