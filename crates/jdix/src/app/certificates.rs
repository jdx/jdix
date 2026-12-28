//! Where the programs of nixpkgs find certificate authorities on macOS.
//!
//! OpenSSL from nixpkgs reads `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`, and then
//! [ELSEWHERE]. A Mac without Nix has none of these files, so Git, curl, Python
//! and others refuse every server. macOS has [SYSTEM], which is what they get.
//! `SSL_CERT_FILE` stays unset: programs written in Go stop using the keychain
//! with it.
//!
//! A shell script decides where it is loaded, so its text holds for any machine.
use super::devenv::Captured;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

const NAME: &str = "NIX_SSL_CERT_FILE";
/// With one of these, the user or the project chose certificates. OpenSSL would
/// use [NAME] before the first and in addition to the second.
const CHOSEN_BY: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

/// The file that macOS shows as `/etc/ssl/cert.pem`. People write it that way, so
/// this spelling tells jdix's own value from theirs, also in a jdix that runs
/// inside a shell of another.
const SYSTEM: &str = "/private/etc/ssl/cert.pem";
/// What nixpkgs' OpenSSL finds by itself. The second is of Nix's default profile.
const ELSEWHERE: [&str; 2] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt",
];

#[derive(Debug, PartialEq)]
enum Change {
    Set,
    Remove,
}

/// What to do about [NAME] in the complete environment `get` of a program.
fn decide(get: impl Fn(&str) -> Option<OsString>, needed: impl Fn() -> bool) -> Option<Change> {
    let current = get(NAME);
    if current.as_ref().is_some_and(|value| value != SYSTEM) {
        return None;
    }
    if !CHOSEN_BY.iter().any(|name| get(name).is_some()) && needed() {
        return Some(Change::Set);
    }
    current.map(|_| Change::Remove)
}

/// Whether only macOS has a file with certificates.
fn needed() -> bool {
    Path::new(SYSTEM).exists() && !ELSEWHERE.iter().any(|path| Path::new(path).exists())
}

/// For a `command` that inherits this process's environment.
pub fn inherit(command: &mut Command) {
    if !cfg!(target_os = "macos") {
        return;
    }
    match decide(|name| std::env::var_os(name), needed) {
        Some(Change::Set) => command.env(NAME, SYSTEM),
        Some(Change::Remove) => command.env_remove(NAME),
        None => command,
    };
}

/// For a program that gets exactly `env`.
pub fn complete(env: &mut BTreeMap<OsString, OsString>) {
    if !cfg!(target_os = "macos") {
        return;
    }
    match decide(|name| env.get(OsStr::new(name)).cloned(), needed) {
        Some(Change::Set) => env.insert(NAME.into(), SYSTEM.into()),
        Some(Change::Remove) => env.remove(OsStr::new(NAME)),
        None => None,
    };
}

/// The Bash script of a dev shell, with the lines that decide before it. If it
/// runs the shell's `hook`, lines after it take jdix's file back if the hook chose
/// another. Without one, nothing may follow the script: it defines the shell's
/// functions, and one of them could have the name of any command.
pub fn bash(captured: &Captured, cwd: &Path, hook: bool) -> String {
    let script = captured.script_with(cwd, hook);
    if !cfg!(target_os = "macos") {
        return script;
    }
    let exported = captured.exported(cwd);
    if exported
        .iter()
        .any(|(name, _)| CHOSEN_BY.contains(&&**name))
    {
        return around(&take_back("[[ 1 ]]", SYSTEM), &script, hook, SYSTEM);
    }
    around(&first(SYSTEM, &ELSEWHERE), &script, hook, SYSTEM)
}

/// The lines before a script that doesn't choose certificates itself.
fn first(system: &str, elsewhere: &[&str]) -> String {
    format!(
        "if [[ ${{{NAME}-{system}}} == {system} ]]; then\nif {}; then\n{}\
         elif [[ -n ${{{NAME}+x}} ]]; then\n{}fi\nfi\n",
        unchosen(system, elsewhere),
        special(
            &format!("export {NAME}={system}"),
            &format!("${{{NAME}-}} == {system}")
        ),
        remove(),
    )
}

/// The lines that remove jdix's file if `condition` holds.
fn take_back(condition: &str, system: &str) -> String {
    format!(
        "if {condition} && [[ ${{{NAME}-}} == {system} ]]; then\n{}fi\n",
        remove()
    )
}

fn around(before: &str, script: &str, hook: bool, system: &str) -> String {
    if !hook {
        return format!("{before}{script}");
    }
    let newline = if script.ends_with('\n') { "" } else { "\n" };
    // The hook can also have removed the variable, so this never sets it. The
    // status is that of the hook, as without these lines, and the `&&` keeps
    // `set -e` from ending a shell that the hook didn't end.
    format!(
        "{before}{script}{newline}nix_saved_status=$?\n\
         {}(POSIXLY_CORRECT=1; \\exit \"$nix_saved_status\") && [[ 1 ]]\n",
        take_back(&format!("[[ -n {} ]]", chosen()), system)
    )
}

fn remove() -> String {
    special(&format!("unset {NAME}"), &format!("-z ${{{NAME}+x}}"))
}

/// Bash code that runs `command`, one of the special builtins, whatever functions
/// and aliases there are. If a function named `builtin` took the first attempt, `done` is
/// false. POSIX mode finds special builtins before functions, but leaving it changes
/// options of the shell, so it comes second.
fn special(command: &str, done: &str) -> String {
    format!(
        "if [[ -o posix ]]; then\n\\{command}\nelse\n\\builtin {command} || [[ 1 ]]\n\
         if ! [[ {done} ]]; then\nPOSIXLY_CORRECT=1\n\\{command}\n\\unset POSIXLY_CORRECT\nfi\nfi\n"
    )
}

/// The lines for zsh, after everything else. No function of the shell is there.
pub fn zsh() -> String {
    if cfg!(target_os = "macos") {
        zsh_with(SYSTEM, &ELSEWHERE)
    } else {
        String::new()
    }
}

fn zsh_with(system: &str, elsewhere: &[&str]) -> String {
    // Both are reserved words, so no function of the caller replaces them, as one
    // could with `unset`. No program gets the variable after the second.
    format!(
        "if [[ ${{{NAME}-{system}}} == {system} ]]; then\n\
         if {}; then export {NAME}={system}\n\
         elif [[ -n ${{{NAME}+x}} ]]; then typeset -g +x {NAME}; fi\nfi\n",
        unchosen(system, elsewhere)
    )
}

/// Not empty if one of [CHOSEN_BY] is set, also to nothing.
fn chosen() -> String {
    CHOSEN_BY.map(|name| format!("${{{name}+x}}")).concat()
}

/// The condition of [Change::Set] for Bash and zsh.
fn unchosen(system: &str, elsewhere: &[&str]) -> String {
    let none: String = elsewhere.iter().map(|p| format!(" && ! -e {p}")).collect();
    format!("[[ -z {} && -e {system}{none} ]]", chosen())
}

/// The lines for fish, after everything else. fish allows no function named like
/// one of the commands in them.
pub fn fish() -> String {
    if cfg!(target_os = "macos") {
        fish_with(SYSTEM, &ELSEWHERE)
    } else {
        String::new()
    }
}

fn fish_with(system: &str, elsewhere: &[&str]) -> String {
    let unchosen = CHOSEN_BY.map(|name| format!("not set -q {name}; and "));
    let none: String = elsewhere
        .iter()
        .map(|path| format!("; and not test -e {path}"))
        .collect();
    // Only a global one can be jdix's. A universal one is the user's for good.
    format!(
        "if not set -q {NAME}; or test \"${NAME}\" = {system}\n\
         if {}test -e {system}{none}\nset -gx {NAME} {system}\n\
         else if set -qg {NAME}\nset -eg {NAME}\nend\nend\n",
        unchosen.concat()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "SSL_CERT_FILE";
    const DIR: &str = "SSL_CERT_DIR";

    /// The caller's variables, whether there is a file, and [NAME] afterwards.
    /// `@` is the file of macOS.
    type Case = (
        &'static [(&'static str, &'static str)],
        bool,
        Option<&'static str>,
    );
    const CASES: [Case; 11] = [
        (&[], true, Some("@")),
        (&[], false, None),
        (&[(NAME, "/own.pem")], true, Some("/own.pem")),
        (&[(NAME, "")], true, Some("")),
        (&[(FILE, "/own.pem")], true, None),
        (&[(FILE, "")], true, None),
        (&[(DIR, "/own")], true, None),
        // From a jdix around this one.
        (&[(NAME, "@")], true, Some("@")),
        (&[(NAME, "@"), (FILE, "/own.pem")], true, None),
        (&[(NAME, "@")], false, None),
        (
            &[(NAME, "/etc/ssl/cert.pem"), (FILE, "/own.pem")],
            true,
            Some("/etc/ssl/cert.pem"),
        ),
    ];

    #[test]
    fn a_program_gets_the_file_unless_someone_chose() {
        for (caller, needed, expected) in CASES {
            let env: BTreeMap<_, _> = caller
                .iter()
                .map(|(name, value)| (*name, value.replace('@', SYSTEM)))
                .collect();
            let after = match decide(|name| env.get(name).map(OsString::from), || needed) {
                Some(Change::Set) => Some(SYSTEM.to_owned()),
                Some(Change::Remove) => {
                    assert!(env.contains_key(NAME), "{caller:?}");
                    None
                }
                None => env.get(NAME).cloned(),
            };
            let expected = expected.map(|value| value.replace('@', SYSTEM));
            assert_eq!(after, expected, "{caller:?} {needed}");
        }
    }

    /// Each does nothing, and says so with its status.
    const FUNCTIONS: &str = ": () { return 9; }\nbuiltin () { return 9; }\n\
        export () { return 9; }\nunset () { return 9; }\nexit () { return 9; }\n";

    /// Run `text` in `shell` as a caller with `env`, and return what a program
    /// gets then. None without that shell.
    fn load(shell: &str, text: &str, env: &[(&str, String)]) -> Option<String> {
        let print = "\n/bin/sh -c 'echo \"${NIX_SSL_CERT_FILE-none}\"'\n";
        let mut command = Command::new(shell);
        match shell {
            "bash" => command.args(["--noprofile", "--norc"]),
            "zsh" => command.arg("-f"),
            _ => command.arg("--no-config"),
        };
        command.arg("-c").arg(format!("{text}{print}"));
        for name in [NAME, FILE, DIR] {
            command.env_remove(name);
        }
        let home = tempfile::tempdir().unwrap();
        command.env("HOME", home.path());
        command.envs(env.iter().map(|(name, value)| (name, value)));
        let out = match command.output() {
            Ok(out) => out,
            Err(err) if shell != "bash" && err.kind() == std::io::ErrorKind::NotFound => {
                return None;
            }
            Err(err) => panic!("{shell}: {err}"),
        };
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{shell}: {text}");
        assert!(out.status.success(), "{shell}: {text}");
        let text = String::from_utf8(out.stdout).unwrap();
        Some(text.trim_end().to_owned())
    }

    #[test]
    fn a_printed_shell_decides_where_it_is_loaded() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let (system, other) = (path("cert.pem"), path("other.crt"));
        std::fs::write(&system, "").unwrap();
        for (caller, needed, expected) in CASES {
            // The file is missing, or nixpkgs' programs have one of their own.
            let files = match needed {
                true => vec![(&system, &other)],
                false => vec![(&other, &other), (&system, &system)],
            };
            for (from, elsewhere) in files {
                let env: Vec<_> = caller
                    .iter()
                    .map(|(name, value)| (*name, value.replace('@', from)))
                    .collect();
                let expected = expected.unwrap_or("none").replace('@', from);
                let elsewhere = [elsewhere.as_str(), "/nonexistent/ca.crt"];
                for (shell, text) in [
                    (
                        "bash",
                        around(&first(from, &elsewhere), "set -eu", true, from),
                    ),
                    (
                        "bash",
                        around(&first(from, &elsewhere), "set -eu", false, from),
                    ),
                    (
                        "bash",
                        format!(
                            "{FUNCTIONS}{}",
                            around(&first(from, &elsewhere), "", false, from)
                        ),
                    ),
                    (
                        "bash",
                        format!(
                            "set -o posix\n{}",
                            around(&first(from, &elsewhere), "", true, from)
                        ),
                    ),
                    ("zsh", format!("set -eu\n{}", zsh_with(from, &elsewhere))),
                    ("zsh", format!("{FUNCTIONS}{}", zsh_with(from, &elsewhere))),
                    ("fish", fish_with(from, &elsewhere)),
                ] {
                    if let Some(got) = load(shell, &text, &env) {
                        assert_eq!(got, expected, "{shell} {caller:?} {needed}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_hook_gets_the_file_and_has_the_last_word() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("cert.pem").display().to_string();
        std::fs::write(&system, "").unwrap();
        let after = |hook: &str| {
            let text = around(
                &first(&system, &["/nonexistent/ca.crt"]),
                hook,
                true,
                &system,
            );
            load("bash", &text, &[]).unwrap()
        };
        assert_eq!(after("export() { false; }; unset() { false; }"), system);
        assert_eq!(after("[[ -f $NIX_SSL_CERT_FILE ]] || exit 1"), system);
        assert_eq!(after("export NIX_SSL_CERT_FILE=/own.pem"), "/own.pem");
        assert_eq!(after("export NIX_SSL_CERT_FILE="), "");
        assert_eq!(after("unset NIX_SSL_CERT_FILE"), "none");
        assert_eq!(after("export SSL_CERT_FILE=/own.pem"), "none");
        assert_eq!(after("export SSL_CERT_DIR=/own"), "none");
        let both = "export SSL_CERT_FILE=/a.pem NIX_SSL_CERT_FILE=/b.pem";
        assert_eq!(after(both), "/b.pem");
        assert_eq!(after("(exit 3)\n"), system);
        let status = |hook: &str| {
            let text = around(&first(&system, &[]), hook, true, &system) + "echo $?";
            let out = Command::new("bash").arg("-c").arg(text).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(status("(exit 3)\n"), "3\n");
        assert_eq!(status("true"), "0\n");
        let ends = "set -e; [[ -f /nonexistent ]] && true";
        assert_eq!(status(ends), "1\n");
    }

    #[test]
    fn no_function_or_alias_of_a_hook_changes_the_result() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("cert.pem").display().to_string();
        std::fs::write(&system, "").unwrap();
        let aliases = [":", "builtin", "export", "unset", "exit"]
            .map(|name| format!("alias {name}='echo ALIAS'\n"))
            .concat();
        let aliases = format!("shopt -s expand_aliases\n{aliases}");
        for names in [FUNCTIONS, &aliases] {
            for (choice, expected) in [("", system.as_str()), ("SSL_CERT_FILE=/own.pem\n", "none")]
            {
                let hook =
                    format!("{choice}{names}(\\return 3 2>/dev/null; /bin/sh -c 'exit 3')\n");
                let print = "/bin/sh -c 'echo \"$1 ${NIX_SSL_CERT_FILE-none}\"' sh \"$?\"\n\
                     [[ -o posix || -n ${POSIXLY_CORRECT+x} ]] && echo posix";
                let text = around(&first(&system, &[]), &hook, true, &system) + print;
                let mut command = Command::new("bash");
                command.args(["--noprofile", "--norc", "-c", &text]);
                for name in [NAME, FILE, DIR, "POSIXLY_CORRECT"] {
                    command.env_remove(name);
                }
                let out = command.output().unwrap();
                let said = String::from_utf8_lossy(&out.stdout);
                assert_eq!(said, format!("3 {expected}\n"), "{text}\n{out:?}");
            }
        }
    }

    /// The script itself exports it only later.
    #[test]
    fn a_script_that_chooses_gets_no_file() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let system = "/system.pem";
        let before = take_back("[[ 1 ]]", system);
        for (caller, expected) in [
            (None, "none"),
            (Some(system), "none"),
            (Some("/own"), "/own"),
        ] {
            let env: Vec<_> = caller.iter().map(|v| (NAME, (*v).to_owned())).collect();
            for hook in [true, false] {
                let text = around(&before, "export SSL_CERT_DIR=/project", hook, system);
                let text = format!("{FUNCTIONS}{text}");
                assert_eq!(load("bash", &text, &env).unwrap(), expected, "{hook}");
            }
        }
    }

    /// Then the shell's functions exist, and nobody agreed to run them.
    #[test]
    fn nothing_follows_a_script_without_a_hook() {
        let script = "exit () { false; }\n";
        assert!(
            around(&first(SYSTEM, &ELSEWHERE), script, false, SYSTEM)
                .ends_with(&format!("fi\n{script}"))
        );
    }
}
